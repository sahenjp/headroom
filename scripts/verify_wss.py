"""Check a local CLI against ephemeral WSS and fixed HTTPS peers.

Requires Python 3.10+ and OpenSSL. No live provider or installed certificates:
the test uses an isolated home, ephemeral keys and literal loopback sockets.
"""

import argparse
import base64
import hashlib
import http.client
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import time


def listen():
    server = socket.socket()
    server.settimeout(4)
    server.bind(("127.0.0.1", 0))
    server.listen()
    return server


def connect(port, proxy):
    for _ in range(100):
        if proxy.poll() is not None:
            raise RuntimeError("local proxy exited early")
        try:
            return socket.create_connection(("127.0.0.1", port), timeout=4)
        except ConnectionRefusedError:
            time.sleep(0.02)
    raise TimeoutError("local proxy was not ready")


def headers(sock):
    buf = b""
    while b"\r\n\r\n" not in buf:
        data = sock.recv(4096)
        if not data or len(buf) > 16384:
            raise ValueError("unexpected handshake")
        buf += data
    lines = buf.partition(b"\r\n\r\n")[0].decode("ascii").split("\r\n")
    fields = {k.lower(): v.strip() for k, v in (s.split(":", 1) for s in lines[1:])}
    return lines[0], fields


def handshake(server, ctx, allowed):
    raw, _ = server.accept()
    with raw:
        raw.settimeout(4)
        try:
            peer = ctx.wrap_socket(raw, server_side=True)
        except ssl.SSLError:
            if allowed:
                raise
            return
        with peer:
            assert allowed, "untrusted certificate or incorrect hostname accepted"
            assert peer.selected_alpn_protocol() == "http/1.1"
            path, fields = headers(peer)
            assert path == "GET /base/events?value=%2F HTTP/1.1"
            assert fields["authorization"] == "Bearer provider-test"
            assert "x-headroom-token" not in fields
            uid = fields["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            digest = base64.b64encode(hashlib.sha1(uid.encode("ascii")).digest())
            peer.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + digest + b"\r\n\r\n")


def probe(binary, home, ctx, bundle, allowed):
    with listen() as reservation:
        port = reservation.getsockname()[1]
    with listen() as server:
        env = {
            "HOME": str(home),
            "HEADROOM_PROXY_UPSTREAM": f"wss://127.0.0.1:{server.getsockname()[1]}/base",
            "HEADROOM_PROXY_TOKEN": "listener-test",
            "OPENAI_TARGET_API_URL": "http://127.0.0.1:1",
            "ANTHROPIC_TARGET_API_URL": "http://127.0.0.1:1",
        }
        if bundle is not None:
            env["HEADROOM_CA_BUNDLE"] = str(bundle)
        command = [binary, "proxy", "--stateless", "--host", "127.0.0.1", "--port", str(port)]
        with subprocess.Popen(command, cwd=home, env=env, stderr=subprocess.DEVNULL) as proxy:
            try:
                with connect(port, proxy) as client:
                    client.sendall(b"GET /events?value=%2F HTTP/1.1\r\nHost: localhost\r\n"
                                   b"Upgrade: websocket\r\nConnection: Upgrade\r\n"
                                   b"Sec-WebSocket-Version: 13\r\n"
                                   b"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
                                   b"Authorization: Bearer provider-test\r\n"
                                   b"X-Headroom-Token: listener-test\r\n\r\n")
                    handshake(server, ctx, allowed)
                    status, _ = headers(client)
                    assert status.split()[1] == ("101" if allowed else "502"), status
            finally:
                proxy.terminate()
                proxy.wait(timeout=5)


def fixed_http(binary, home, ctx, bundle, allowed):
    with listen() as reservation:
        port = reservation.getsockname()[1]
    with listen() as server:
        upstream = f"127.0.0.1:{server.getsockname()[1]}"
        env = {"HOME": str(home), "HEADROOM_PROXY_TOKEN": "listener-test",
               "HEADROOM_PROXY_UPSTREAM": f"https://{upstream}/base"}
        if bundle:
            env["HEADROOM_CA_BUNDLE"] = str(bundle)
        args = [binary, "native-proxy", "--listen", f"127.0.0.1:{port}"]
        with subprocess.Popen(args, cwd=home, env=env, stderr=subprocess.DEVNULL) as proxy:
            try:
                with connect(port, proxy) as client:
                    client.sendall((f"GET /event?q=%2F HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
                                    "X-Headroom-Proxy-Token: listener-test\r\n"
                                    "Authorization: Bearer provider-test\r\n\r\n").encode("ascii"))
                    raw, _ = server.accept()
                    with raw:
                        raw.settimeout(4)
                        try:
                            peer = ctx.wrap_socket(raw, server_side=True)
                        except ssl.SSLError:
                            assert not allowed, "trusted fixed origin rejected"
                        else:
                            with peer:
                                assert allowed, "incorrect HTTPS identity accepted"
                                path, fields = headers(peer)
                                assert path == "GET /base/event?q=%2F HTTP/1.1"
                                assert fields["authorization"] == "Bearer provider-test"
                                assert fields["host"] == upstream
                                assert "x-headroom-proxy-token" not in fields
                                peer.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nyes")
                    reply = http.client.HTTPResponse(client)
                    reply.begin()
                    assert reply.status == (200 if allowed else 502)
                    if allowed:
                        assert reply.read() == b"yes"
                    reply.close()
            finally:
                proxy.terminate()
                proxy.wait(timeout=5)


def main():
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        env = {"HOME": tmp, "PATH": os.defpath, "OPENSSL_CONF": os.devnull}

        def openssl(*args):
            subprocess.run(["openssl", *args], check=True, env=env, cwd=home,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        gen = ("req", "-new", "-newkey", "rsa:2048", "-nodes")
        openssl(*gen, "-x509", "-days", "1", "-subj", "/CN=Loopback Test CA",
                "-addext", "basicConstraints=critical,CA:TRUE", "-out", "ca.pem",
                "-keyout", "ca.key")
        openssl(*gen, "-subj", "/CN=Mock", "-out", "server.csr", "-keyout", "server.key")
        for address in ["127.0.0.1", "127.0.0.2"]:
            (home / "ext.cnf").write_text(f"subjectAltName=IP:{address}\n")
            openssl("x509", "-req", "-days", "1", "-in", "server.csr", "-CA", "ca.pem",
                    "-CAkey", "ca.key", "-CAcreateserial", "-extfile", "ext.cnf",
                    "-out", "server.pem")
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.set_alpn_protocols(["http/1.1"])
            ctx.load_cert_chain(home / "server.pem", home / "server.key")
            if address == "127.0.0.1":
                probe(binary, home, ctx, None, False)
                fixed_http(binary, home, ctx, None, False)
            probe(binary, home, ctx, home / "ca.pem", address == "127.0.0.1")
            fixed_http(binary, home, ctx, home / "ca.pem", address == "127.0.0.1")
    print("3/3 WSS and 3/3 fixed HTTPS handshakes: unknown root rejected, trusted root accepted, bad name rejected")


if __name__ == "__main__":
    main()
