"""Exercise the actual CLI, lossless mode and optional Kompress on loopback.

Python 3.10+; no live provider or account. Optional neural checks require the
pinned files and a trusted worker build described in adapters/kompress-native.
All sockets are literal IPv4 loopback, all child environments are isolated.
"""

import argparse
import base64
import contextlib
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time

HOST = "127.0.0.1"
LISTENER = "local-test"
HANDSHAKE = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
TAIL = [{"role": "user", "content": "recent"} for _ in range(4)]
WORKER_KEYS = "BIN BIN_SHA256 RUNTIME TOKENIZER MODEL".split()


def read_frame(stream, masked):
    opcode, flag = stream.read(2)
    assert opcode == 0x81 and bool(flag & 128) == masked
    n = flag & 127
    if n == 126:
        n = int.from_bytes(stream.read(2), "big")
    assert 127 != (flag & 127) and 0 < n < 65536
    mask = stream.read(4) if masked else bytes(4)
    raw = stream.read(n)
    assert len(raw) == n
    return bytes(b ^ mask[i % 4] for i, b in enumerate(raw))


def send_frame(sock, data, masked):
    assert 126 <= len(data) < 65536
    mask = os.urandom(4) if masked else b""
    wire = bytes(b ^ mask[i % 4] for i, b in enumerate(data)) if mask else data
    sock.sendall(bytes([0x81, 0xfe if masked else 0x7e]) + len(data).to_bytes(2, "big") + mask + wire)


class Echo(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def check(self):
        self.connection.settimeout(35)
        assert "x-headroom-token" not in self.headers
        assert self.headers["Authorization"] == "Bearer provider-test"

    def do_POST(self):
        self.check()
        assert self.path in ("/v1/responses", "/v1/chat/completions", "/v1/messages")
        n = int(self.headers["Content-Length"])
        assert 0 < n < 65536
        data = self.rfile.read(n)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.check()
        assert self.path == "/v1/responses" and self.headers["Upgrade"].lower() == "websocket"
        accept = hashlib.sha1((self.headers["Sec-WebSocket-Key"] + HANDSHAKE).encode()).digest()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(accept).decode("ascii"))
        self.end_headers()
        send_frame(self.connection, read_frame(self.rfile, True), False)
        self.close_connection = True


def post(port, path, payload, headers=None, status=200):
    with contextlib.closing(http.client.HTTPConnection(HOST, port, timeout=35)) as conn:
        fields = {"X-Headroom-Token": LISTENER, "Authorization": "Bearer provider-test",
                  "Content-Type": "application/json", **(headers or {})}
        raw = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        conn.request("POST", path, raw, fields)
        reply = conn.getresponse()
        assert reply.status == status, (path, reply.status)
        return reply.read()


def websocket(port, payload):
    with socket.create_connection((HOST, port), timeout=35) as conn, conn.makefile("rb") as fp:
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        conn.sendall((f"GET /v1/responses HTTP/1.1\r\nHost: {HOST}:{port}\r\n"
                      "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                      f"Sec-WebSocket-Key: {key}\r\nX-Headroom-Token: {LISTENER}\r\n"
                      "Authorization: Bearer provider-test\r\n\r\n").encode())
        assert fp.readline(2048).startswith(b"HTTP/1.1 101 ")
        headers = http.client.parse_headers(fp)
        accept = hashlib.sha1((key + HANDSHAKE).encode()).digest()
        assert headers["Sec-WebSocket-Accept"] == base64.b64encode(accept).decode()
        send_frame(conn, payload, True)
        return read_frame(fp, False)


@contextlib.contextmanager
def proxy(binary, upstream, settings, *flags):
    with tempfile.TemporaryDirectory() as home:
        with socket.socket() as reservation:
            reservation.bind((HOST, 0))
            port = reservation.getsockname()[1]
        env = {"HOME": home, "HEADROOM_PROXY_TOKEN": LISTENER,
               "OPENAI_TARGET_API_URL": upstream, "ANTHROPIC_TARGET_API_URL": upstream, **settings}
        command = [binary, "proxy", "--host", HOST, "--port", str(port), "--mode", "token", *flags]
        with subprocess.Popen(command, env=env, cwd=home, stderr=subprocess.DEVNULL) as child:
            try:
                for _ in range(200):
                    if child.poll() is not None:
                        raise RuntimeError("proxy exited at startup")
                    try:
                        with socket.create_connection((HOST, port), timeout=1):
                            break
                    except ConnectionRefusedError:
                        time.sleep(0.02)
                else:
                    raise TimeoutError("proxy did not start")
                yield port, Path(home) / ".headroom" / "ccr_store.db"
            finally:
                child.terminate()
                child.wait(timeout=10)


def responses(text):
    return {"input": [
        {"type": "function_call", "name": "lookup", "call_id": "c1", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "c1", "output": text},
        *TAIL,
    ]}


def lossless(binary, upstream):
    row = "Process is still waiting for the shared build lock."
    text = (row + "\n") * 72
    expected = row + "\n... (repeated 72 times)\n"
    chat = {"messages": [{"role": "tool", "tool_call_id": "t", "content": text}, *TAIL]}
    data = responses(text)
    data["input"].insert(0, {"type": "web_search_call", "id": "keep-me"})
    for env, flags in [({}, ["--lossless"]), ({"HEADROOM_LOSSLESS": "1"}, []),
                       ({"HEADROOM_LOSSLESS": "1", "HEADROOM_LOSSLESS_COMPACTION": "off"}, [])]:
        target = text if len(env) == 2 else expected
        with proxy(binary, upstream, env, *flags) as (port, db):
            for path in ("/v1/compress", "/v1/chat/completions"):
                output = json.loads(post(port, path, chat))
                assert output["messages"][0]["content"] == target
                assert output["messages"][1:] == TAIL
            for path in ("/v1/responses", "/p/fixture/v1/responses"):
                result = json.loads(post(port, path, data))
                assert result["input"][2]["output"] == target
                result["input"][2]["output"] = text
                assert result == data
            frame = {"type": "response.create", "response": data}
            result = json.loads(websocket(port, json.dumps(frame).encode()))
            assert result["response"]["input"][2]["output"] == target
            result["response"]["input"][2]["output"] = text
            assert result == frame
            assert not db.exists()
    print("lossless: 3 configurations x 5 HTTP/WS paths, no CCR database")


def local_status(port, path="/stats", *, authorized=True):
    with contextlib.closing(http.client.HTTPConnection(HOST, port, timeout=3)) as conn:
        headers = {"X-Headroom-Token": LISTENER} if authorized else {}
        conn.request("GET", path, headers=headers)
        reply = conn.getresponse()
        assert reply.status == (200 if authorized else 401), (path, reply.status)
        return json.loads(reply.read())


def preflight_result(port, target):
    # This does not extend the worker budget; a single missing/wrong result
    # is a failed run even if the service correctly passes requests through.
    deadline = time.monotonic() + 23
    while time.monotonic() < deadline:
        status = local_status(port)["kompress_native_preflight"]
        if status == target:
            assert local_status(port, "/v1/retrieve/stats")["entries"] == 0
            return
        assert status == "pending", ("preflight", status)
        time.sleep(.1)
    raise TimeoutError("local preflight did not finish")


def preflight_guards(binary, upstream, settings):
    switch = "HEADROOM_KOMPRESS_NATIVE_PREFLIGHT"
    enabled = {**settings, switch: "1"}
    for env, flags in [({switch: "1"}, []), (settings, []),
                       (enabled, ["--stateless"]), (enabled, ["--lossless"])]:
        with proxy(binary, upstream, env, *flags) as (port, _):
            assert "kompress_native_preflight" not in local_status(port)
    # A bad pin must neither launch the model nor fall back to TextCrusher.
    denied = {**enabled, "HEADROOM_KOMPRESS_NATIVE_BIN_SHA256": "0" * 64}
    content = "Do not drop the original text when worker verification fails. " * 100
    payload = {"messages": [{"role": "tool", "tool_call_id": "t", "content": content}, *TAIL]}
    with proxy(binary, upstream, denied) as (port, _):
        local_status(port, authorized=False)
        preflight_result(port, "failed")
        for _ in range(2):
            result = json.loads(post(port, "/v1/compress", payload))
            assert result["messages"] == payload["messages"] and not result["transforms"]
        preflight_result(port, "failed")
    print("preflight: explicit flags, stateful mode, auth and bad-pin passthrough verified")


def neural(binary, upstream, settings, fixtures):
    raw = (fixtures / "a2be78d0ec4ca47e.json").read_bytes()
    assert hashlib.sha256(raw).hexdigest() == "617b892ad8dce33a71ac83624bd13285f6d7a2f1edf2979900ea9e92bb1d9cb2"
    fixture = json.loads(raw)
    text = fixture["input"]
    short = fixture["output"]["compressed"]
    key = hashlib.sha256(text.encode()).hexdigest()[:24]
    marked = short + f"\n[1080 words compressed to 901 (from 1 source line). Original content preserved. Retrieve more: hash={key}]"
    data = responses(text)
    body = json.dumps(data, indent=1).encode()
    frame = b'{"type":"response.create","noise":1.2300e+00, "response": ' + body + b"}"
    chat = {"messages": [{"role": "tool", "tool_call_id": "t", "content": text}, *TAIL]}
    messages = {"messages": [{"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "t", "content": text}]}, *TAIL]}
    for wire in ["0", "1"]:
        env = {**settings, "HEADROOM_RESPONSES_NATIVE_WIRE": wire, "HEADROOM_KOMPRESS_RESPONSES": "1"}
        with proxy(binary, upstream, env) as (port, db):
            if env.get("HEADROOM_KOMPRESS_NATIVE_PREFLIGHT") == "1":
                preflight_result(port, "passed")
            unknown = json.dumps({"input": data["input"][1:]}).encode()
            assert post(port, "/v1/responses", unknown) == unknown
            assert post(port, "/v1/responses", body, {"X-Headroom-Bypass": "true"}) == body
            assert post(port, "/v1/responses", body, {"Content-Digest": "test"}) == body
            assert websocket(port, unknown) == unknown
            for uncertain in (
                body.replace(b'"lookup"', b'" "'),
                body.replace(b'"lookup"', b'"Read"'),
                body.replace(b'"function_call_output"', b'"local_shell_call_output"'),
            ):
                assert post(port, "/v1/responses", uncertain) == uncertain
                assert websocket(port, uncertain) == uncertain
            for request, actual in [
                (body, post(port, "/v1/responses", body)),
                (frame, websocket(port, frame)),
            ]:
                parsed = json.loads(actual)
                result = parsed.get("response", parsed)["input"][1]["output"]
                assert result == marked, (wire, "http" if request is body else "ws",
                                          "unchanged" if result == text else "mismatch")
                if wire == "1":
                    assert actual == request.replace(json.dumps(text).encode(), json.dumps(marked).encode())
            if wire == "0":
                for path in ("/v1/compress", "/v1/chat/completions"):
                    assert json.loads(post(port, path, chat))["messages"][0]["content"] == marked
                output = json.loads(post(port, "/v1/messages", messages))
                assert output["messages"][0]["content"][0]["content"] == marked
            recovered = json.loads(post(port, "/v1/retrieve", key.encode()))
            assert recovered["found"] and recovered["original_content"] == text
            with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as store:
                row, = store.execute("SELECT entry_json FROM ccr_entries WHERE hash=?", (key,)).fetchone()
                assert json.loads(row)["compression_strategy"] == "kompress_compressor"
    print("Kompress: 3 message paths + HTTP/WS Responses x 2 profiles, exact model text and SQLite recovery")


def stored_diff(binary, upstream):
    """Never return a no-store MD5 hint from a storage-backed operation."""
    raw = ("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,61 +1,61 @@\n"
           + " original contents preserved through retrieval\n" * 60 + "-before\n+after\n")
    key = hashlib.sha256(raw.encode()).hexdigest()[:24]
    hint = hashlib.md5(raw.encode(), usedforsecurity=False).hexdigest()[:24]
    assert hint != key
    body = {"mode": "default", "messages": [
        {"role": "assistant", "tool_calls": [{"type": "function", "id": "x",
         "function": {"name": "branch_view", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "x", "content": raw}, *TAIL,
    ]}
    for options in [(), ("--stateless",)]:
        with proxy(binary, upstream, {}, *options) as (port, db):
            result = json.loads(post(port, "/v1/compress", body))
            sent = result["messages"][1]["content"]
            if options:
                assert sent == raw and not db.exists()
            else:
                assert key in sent and hint not in sent and sent != raw
                assert json.loads(post(port, "/v1/retrieve", key.encode()))["original_content"] == raw
                assert json.loads(post(port, "/v1/retrieve", hint.encode(), status=404))["status"] == "miss"
                with contextlib.closing(http.client.HTTPConnection(HOST, port, timeout=10)) as conn:
                    conn.request("GET", "/v1/retrieve/" + key, headers={"X-Headroom-Token": LISTENER})
                    reply = conn.getresponse()
                    assert reply.status == 200 and json.loads(reply.read())["original_content"] == raw
    calls = [("headroom_compress", {"content": raw}), ("headroom_retrieve", {"hash": key}),
             ("headroom_retrieve", {"hash": hint})]
    stdin = "".join(json.dumps({"jsonrpc": "2.0", "method": "tools/call", "id": seq,
                                "params": {"name": name, "arguments": args}}) + "\n"
                    for seq, (name, args) in enumerate(calls, 1))
    with tempfile.TemporaryDirectory() as home:
        run = subprocess.run([binary, "mcp", "serve", "--proxy-url", ""], env={"HOME": home},
                             cwd=home, input=stdin, capture_output=True, text=True, timeout=30, check=True)
        replies = [json.loads(line) for line in run.stdout.splitlines()]
        assert [reply["id"] for reply in replies] == [1, 2, 3]
        saved, hit, miss = [json.loads(r["result"]["content"][0]["text"]) for r in replies]
        assert saved["transforms"] == ["diff_compressor"] and saved["hash"] == key
        assert key in saved["compressed"] and hint not in saved["compressed"]
        assert hit["source"] == "local" and hit["original_content"] == raw
        assert miss["outcome"] == "miss"
    print("diff: stateless unchanged; HTTP GET/POST and MCP stdio resolve only the stored SHA-256 key")


def main():
    if not __debug__:
        raise RuntimeError("verification requires assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--fixtures", type=Path, help="add opt-in neural checks using the pinned Kompress fixture directory")
    parser.add_argument("--preflight", action="store_true",
                        help="also opt in to the local worker readiness handshake; requires --fixtures")
    args = parser.parse_args()
    if args.preflight and not args.fixtures:
        parser.error("--preflight requires --fixtures")
    binary = args.binary.resolve(strict=True)
    with ThreadingHTTPServer((HOST, 0), Echo) as server:
        task = threading.Thread(target=server.serve_forever, daemon=True)
        task.start()
        upstream = f"http://{HOST}:{server.server_port}"
        try:
            lossless(binary, upstream)
            stored_diff(binary, upstream)
            if args.fixtures:
                env = {"HEADROOM_KOMPRESS_NATIVE": "1"}
                for key in WORKER_KEYS:
                    name = "HEADROOM_KOMPRESS_NATIVE_" + key
                    env[name] = os.environ[name]
                if args.preflight:
                    preflight_guards(binary, upstream, env)
                    env["HEADROOM_KOMPRESS_NATIVE_PREFLIGHT"] = "1"
                neural(binary, upstream, env, args.fixtures)
        finally:
            server.shutdown()
            task.join(timeout=5)


if __name__ == "__main__":
    main()
