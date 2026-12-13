"""Loopback-only CLI comparisons for listener tokens and diagnostic hints."""
import argparse
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import threading
import time
from types import SimpleNamespace

BASE = runpy.run_path(str(Path(__file__).with_name("compat_046.py")))
HOST = BASE["HOST"]
CLI = "fixed-listener-fixture"
ENV = "ambient-listener-fixture"
CONTROL = "X-Headroom-Proxy-Token"
PROVIDER = "Bearer provider-fixture"
HINTS = {"x-headroom-mode": "passthrough", "x-headroom-bypass": "true",
         "x-headroom-no-store": "1"}
STRIP = "--strip-internal-headers"


def check_redacted(data):
    assert all(value.encode() not in data for value in (CLI, ENV, PROVIDER, "private-fixture"))


@contextmanager
def launch(command, env_token, cli_token, env_strip, cli_strip, peer_factory=BASE["peer"], flags=()):
    with peer_factory() as peer, tempfile.TemporaryDirectory() as home:
        with socket.socket() as probe:
            probe.bind((HOST, 0))
            port = probe.getsockname()[1]
        args = [*command, "--listen", f"{HOST}:{port}",
                "--upstream", f"http://{HOST}:{peer.server_port}/fixed",
                "--graceful-shutdown-timeout", "1s", "--enable-bedrock-native", "false",
                "--enable-vertex-native", "false", "--log-level", "info", *flags]
        env = BASE["environment"](home)
        if env_token:
            env["HEADROOM_PROXY_TOKEN"] = env_token
        if cli_token:
            args += ["--proxy-token", cli_token]
        if env_strip:
            env["HEADROOM_PROXY_STRIP_INTERNAL_HEADERS"] = env_strip
        if cli_strip:
            args += [STRIP, cli_strip]
        with tempfile.TemporaryFile() as log, subprocess.Popen(
                args, cwd=home, env=env, stdout=log, stderr=log) as child:
            try:
                for _ in range(400):
                    if child.poll() is not None:
                        raise RuntimeError("listener did not start")
                    try:
                        if BASE["request"](port, "/healthz", headers={})[0] == 200:
                            break
                    except ConnectionRefusedError:
                        pass
                    time.sleep(.025)
                else:
                    raise TimeoutError("startup failed")
                assert not peer.observed
                yield port, peer
            finally:
                if child.poll() is None:
                    child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                    raise
            log.seek(0)
            check_redacted(log.read())


def outbound(peer, port, path, headers):
    before = len(peer.observed)
    method, body = ("GET", None) if path.startswith("/echo") else ("POST", BASE["BODY"])
    status, _, wire = BASE["request"](port, path, method, body, headers)
    assert status == 200 and len(peer.observed) == before + 1
    assert wire == BASE["EVENTS"].get(path, b"fixed\x00reply")
    verb, uri, sent, raw = peer.observed[-1]
    assert (verb, uri, raw) == (method, "/fixed" + path, body or b"")
    assert CONTROL not in sent and "x-headroom-token" not in sent
    return sent


def hints(fields):
    return {k.lower(): v for k, v in fields.items() if k.lower().startswith("x-headroom-")}


def transcript(command, config):
    env, cli, env_mode, cli_mode = config
    key = cli or env
    expected = HINTS if (cli_mode or env_mode) == "disabled" else {}
    rows = []
    with launch(command, *config) as (port, peer):
        for path in ("/api/hello", "/p/local/api/hello"):
            for method in ("GET", "HEAD"):
                code, _, data = BASE["request"](port, path, method, headers={})
                assert (code, data) == (200, b"") and not peer.observed
                rows.append((path, method, code))
        for auth, control, forwarded in [(PROVIDER, True, PROVIDER), ("Bearer " + key, False, None),
                                         ("Bearer " + key, True, None)]:
            headers = {**HINTS, "Authorization": auth, "X-Marker": "check",
                       "Content-Type": "application/json"}
            if control:
                headers[CONTROL] = key
            for path in ("/echo", "/v1/messages", "/v1/chat/completions", "/v1/responses"):
                sent = outbound(peer, port, path, headers)
                assert sent.get("Authorization") == forwarded and sent["X-Marker"] == "check"
                assert hints(sent) == expected
                rows.append((path, hints(sent), forwarded is not None))
        nominated = {CONTROL: key, "Connection": "X-Headroom-Mode", **HINTS}
        sent = outbound(peer, port, "/echo", nominated)
        assert hints(sent) == {k: v for k, v in expected.items() if k != "x-headroom-mode"}
        rows.append(("connection", hints(sent)))
    return rows


def protected(command):
    guards = 0
    with launch(command, ENV, CLI, "enabled", "disabled") as (port, peer):
        for headers, status in [
            ({}, 401), ({CONTROL: ENV}, 401), ({"Authorization": "Bearer " + ENV}, 401),
            ({CONTROL: "wrong", "Authorization": "Bearer " + CLI}, 401),
            ({CONTROL: CLI, "x-headroom-token": CLI}, 401),
            ({CONTROL: CLI, "x-headroom-base-url": "https://example.invalid"}, 400),
            ({CONTROL: CLI, "x-headroom-bedrock": "messages"}, 400),
            ({CONTROL: CLI, "Origin": "https://outside.invalid"}, 403),
            ({CONTROL: CLI, "Host": "outside.invalid"}, 403),
        ]:
            assert BASE["request"](port, "/echo", headers=headers)[0] == status
            assert not peer.observed
            guards += 1
        for name in ["x-headroom-user-id", "x-headroom-session-id", "x-headroom-project",
                     "x-headroom-unknown", "x-headroom-bypass", "x-headroom-mode", "x-headroom-no-store"]:
            sent = outbound(peer, port, "/echo", {CONTROL: CLI, name: "private-fixture"})
            assert not hints(sent)
            guards += 1
        for extra in [{"Cookie": "fixture"}, {"Content-Digest": "fixture"}, {"X-Amz-Date": "fixture"},
                      {"Origin": "http://127.0.0.1"}, {"X-Goog-Api-Key": "fixture"}]:
            sent = outbound(peer, port, "/echo", {CONTROL: CLI, **HINTS, **extra})
            assert not hints(sent)
            guards += 1
        assert not hints(outbound(peer, port, "/echo?local=1", {CONTROL: CLI, **HINTS}))
        assert "authorization" not in outbound(peer, port, "/echo",
                                                {CONTROL: CLI, "Authorization": "Bearer " + ENV})
        alias = outbound(peer, port, "/echo", {"x-headroom-token": CLI, "Authorization": PROVIDER})
        assert alias["Authorization"] == PROVIDER
        guards += 3
    return guards


class FailedPeer(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def serve(self):
        self.connection.settimeout(8)
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = bytearray()
            while True:
                size = int(self.rfile.readline(128).split(b";")[0], 16)
                assert 0 <= size <= len(b"fixture") - len(chunks)
                chunks.extend(self.rfile.read(size))
                assert self.rfile.read(2) == b"\r\n"
                if size == 0:
                    break
            body = bytes(chunks)
        else:
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.observed.append((self.command, self.path, body, hints(self.headers)))
        if self.path == "/fixed/stall":
            # Wait for the client-visible timeout, not a precise wall clock.
            # A missing timeout yields 200 rather than a false success.
            if self.server.release.wait(timeout=6):
                return
        if self.path == "/fixed/drop":
            self.close_connection = True
            self.connection.shutdown(socket.SHUT_RDWR)
            return
        via = self.path == "/fixed/relay"
        body = b"origin reply" if via else b"ok"
        self.send_response(502 if via else 200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = serve


@contextmanager
def failed_peer():
    with ThreadingHTTPServer((HOST, 0), FailedPeer) as peer:
        peer.observed = []
        peer.release = threading.Event()
        thread = threading.Thread(target=peer.serve_forever, args=(.05,), daemon=True)
        thread.start()
        try:
            yield peer
        finally:
            peer.release.set()
            peer.shutdown()
            thread.join(timeout=3)


@contextmanager
def unavailable():
    # Reserve an unused local endpoint without racing another listener.
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        yield SimpleNamespace(server_port=sock.getsockname()[1], observed=[])


def failures(command):
    paths = ["/control", "/stall", "/drop", "/relay", "/again"]
    flags = ["--upstream-timeout", "1s", "--upstream-connect-timeout", "500ms"]

    def call(port, path):
        method, payload = ("POST", b"fixture") if path == "/drop" else ("GET", None)
        code, headers, data = BASE["request"](port, path, method, payload, {CONTROL: CLI})
        return (code, headers.get("Content-Type"), data)

    with launch(command, None, CLI, None, None, failed_peer, flags) as (port, peer):
        replies = []
        for path in paths:
            replies.append(call(port, path))
            if path == "/stall":
                peer.release.set()
        assert peer.observed == [
            ("POST" if p == "/drop" else "GET", "/fixed" + p,
             b"fixture" if p == "/drop" else b"", {}) for p in paths
        ]
    with launch(command, None, CLI, None, None, unavailable, flags) as (port, peer):
        replies.append(call(port, "/refused"))
    return replies


def startup(command):
    # Each must fail before any connection is attempted.
    local = f"http://{HOST}:9"
    diag = [STRIP, "disabled", "--proxy-token", CLI]
    with tempfile.TemporaryDirectory() as home:
        env = BASE["environment"](home)
        for prefix in ([], ["--proxy-token", CLI]):
            out = subprocess.run([*command, *prefix, "--help"], env={**env, "HEADROOM_PROXY_TOKEN": ENV},
                                 cwd=home, capture_output=True, timeout=10)
            assert out.returncode == 0 and b"--proxy-token" in out.stdout and STRIP.encode() in out.stdout
            check_redacted(out.stdout + out.stderr)
        rejects = [
            (local, [STRIP, "unknown"], 2), (local, [STRIP, "disabled"], 1),
            (local, ["--proxy-token", ""], 1), (local, ["--proxy-token", "private-fixture value"], 1),
            (local, ["--proxy-token", "x" * 4097], 1),
            (local, ["--proxy-token", "passthrough", STRIP, "disabled"], 1),
            (local, ["--proxy-token", "q" * 15, STRIP, "disabled"], 1),
            (local, ["--proxy-token", CLI, "--proxy-token", ENV], 2),
            ("https://example.invalid", diag, 1), ("http://localhost:9", diag, 1),
            ("http://127.1:9", diag, 1), ("http://2130706433:9", diag, 1),
            (local, [*diag, "--no-rewrite-host"], 1),
            (local, [*diag, "--vertex-caller-project", "fixture-123", "--vertex-region",
                     "us-central1", "--vertex-loopback-fixture"], 1),
            (local, ["--proxy-token", CLI, "--compression", "--compression-mode",
                     "tool-text-046", "--tool-text-archive", str(Path(home) / "private")], 1),
        ]
        for url, flags, status in rejects:
            out = subprocess.run([*command, "--listen", f"{HOST}:0", "--upstream", url, *flags],
                                 env=env, cwd=home, capture_output=True, timeout=10)
            assert out.returncode == status
            check_redacted(out.stdout + out.stderr)
        assert not (Path(home) / "private").exists()
        # Ambient fallback cannot enable a diagnostic peer with a weak secret.
        out = subprocess.run([*command, "--listen", f"{HOST}:0", "--upstream", local, STRIP, "disabled"],
                             env={**env, "HEADROOM_PROXY_TOKEN": "true"},
                             cwd=home, capture_output=True, timeout=10)
        assert out.returncode == 1
        check_redacted(out.stdout + out.stderr)
        # Fixture table mode may not replace its protected environment listener.
        out = subprocess.run([*command, "--listen", f"{HOST}:0", "--upstream", local,
                              "--proxy-token", CLI, "--vertex-caller-project", "fixture-123",
                              "--vertex-region", "us-central1", "--vertex-loopback-fixture",
                              "--compression", "--compression-mode", "tables-046"],
                             env={**env, "HEADROOM_PROXY_TOKEN": ENV},
                             cwd=home, capture_output=True, timeout=10)
        assert out.returncode == 1
        check_redacted(out.stdout + out.stderr)
    return len(rejects) + 2


def main():
    if not __debug__:
        raise RuntimeError("verification needs assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("candidate", "native-proxy", "upstream"):
        parser.add_argument("--" + key, type=Path, required=True)
    parser.add_argument("--standalone", action="store_true")
    a = parser.parse_args()
    BASE["source_check"](a.upstream.resolve(strict=True))
    candidate = [a.candidate.resolve(strict=True)] + ([] if a.standalone else ["native-proxy"])
    stock = [a.native_proxy.resolve(strict=True)]
    configs = [(ENV, None, None, None), (None, CLI, None, "disabled"),
               (ENV, CLI, "disabled", "enabled"), (ENV, CLI, "enabled", "disabled"),
               (ENV, None, "disabled", None)]
    for config in configs:
        expected = transcript(stock, config)
        actual = transcript(candidate, config)
        assert expected == actual and len(expected) == 17
    transport = failures(stock)
    assert transport == [
        (200, "application/octet-stream", b"ok"),
        (504, "text/plain; charset=utf-8", b"upstream timeout"),
        (502, "text/plain; charset=utf-8", b"upstream request failed"),
        (502, "application/octet-stream", b"origin reply"),
        (200, "application/octet-stream", b"ok"),
        (502, "text/plain; charset=utf-8", b"upstream connection failed"),
    ]
    assert transport == failures(candidate)
    # Upstream exempts loopback. The port deliberately requires the configured token.
    with launch(stock, ENV, CLI, None, None) as (port, peer):
        assert not hints(outbound(peer, port, "/echo", {}))
    print(json.dumps({"profiles": len(configs), "wire_pairs": 13 * len(configs),
                      "local_probes": 4 * len(configs), "stricter_loopback": True,
                      "transport_pairs": len(transport), "guards": protected(candidate),
                      "startup": startup(candidate)}))


if __name__ == "__main__":
    main()
