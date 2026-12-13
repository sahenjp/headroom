"""Loopback-only Vertex Anthropic contract comparison against af9f752.

Use the stock headroom-proxy binary for pre-ADC rejection checks and raw
pass-through. vertex_oracle_046.rs linked to the upstream library exercises
the accepted native routes with an explicit test token, never real ADC.
All three executables must be trusted, locally built binaries. This does
not check ADC, live credentials, real provider calls, or live-zone output.
"""
import argparse
from contextlib import closing, contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import threading
import time
from uuid import UUID

BASE = runpy.run_path(str(Path(__file__).with_name("compat_046.py")))
HOST, CONTROL = BASE["HOST"], BASE["CONTROL"]
check, request = BASE["check"], BASE["request"]
PROJECT, REGION = "test-project-12345", "us-central1"
MODEL = "claude-3-5-sonnet@20240620"
PREFIX = f"/v1beta1/projects/{PROJECT}/locations/{REGION}/publishers/anthropic/models/"
RAW = PREFIX + MODEL + ":rawPredict"
STREAM = PREFIX + MODEL + ":streamRawPredict"
TOKEN = "Bearer fixture-only.vertex-046"
HEADERS = {**CONTROL, "Content-Type": "application/json", "Authorization": TOKEN,
           "X-Request-Id": "request-046", "X-Headroom-Session-Id": "private-fixture"}
BODY = (b'{  "anthropic_version": "vertex-2023-10-16", "max_tokens":128, '
        b'"messages":[{"role":"user","content":"fixture \\u2603"}]}')
RICH = (b'{"anthropic_version":"vertex-2023-10-16","max_tokens":3000,'
        b'"messages":[{"role":"assistant","content":['
        b'{"type":"thinking","thinking":"fixture","signature":"opaque"},'
        b'{"type":"redacted_thinking","data":"unchanged"}]},'
        b'{"role":"user","content":"next"}],"temperature":1.00}')
RESPONSE = b'{"type":"message","usage":{"input_tokens":5,"output_tokens":2}}'
SSE = BASE["MESSAGES"].replace(b"\r", b"\n")


class Capture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.connection.settimeout(4)
        limit = getattr(self.server, "body_limit", 8192)
        n = int(self.headers.get("Content-Length", 0))
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            payload = bytearray()
            while True:
                length = int(self.rfile.readline(64).split(b";")[0], 16)
                check(0 <= length <= limit - len(payload), "bad fixture chunk size")
                payload.extend(self.rfile.read(length))
                check(self.rfile.read(2) == b"\r\n", "bad fixture delimiter")
                if length == 0:
                    break
        else:
            check(0 < n <= limit, "invalid mock body length")
            payload = self.rfile.read(n)
        self.server.fields = tuple(tuple(self.headers.get_all(name, [])) for name in (
            "Accept", "Cache-Control", "Pragma", "X-Request-Id"))
        self.server.private_metadata = any(name in self.headers for name in (
            "Last-Event-ID", "Cookie", "X-Private-Metadata"))
        self.server.seen.append((
            self.path, payload, self.headers.get_all("Authorization") == [TOKEN],
            self.headers.get("Content-Type"), self.headers.get("X-Request-Id"),
            not any(name.lower().startswith("x-headroom-") for name in self.headers),
        ))
        sse = ":streamRawPredict" in self.path
        status = self.server.reply
        data = (self.server.sse if sse else RESPONSE) if status == 200 else b'{"error":"fixture"}'
        mime = "text/event-stream; charset=utf-8" if sse and status == 200 else "application/json"
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("X-Request-Id", "upstream-must-not-override")
        if status == 307:
            self.send_header("Location", "/never-follow")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            for offset in range(0, len(data), 7):
                self.wfile.write(data[offset:offset + 7])
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            if status != 307:
                raise


@contextmanager
def launch(exe, profile, server, *, tables=False, wide=False):
    if tables:
        check(profile in ("oracle", "candidate"), "bad tables profile")
        wide = True
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    if profile == "oracle":
        args = [exe, str(port), str(server.server_port)]
        if tables:
            args.append("live_zone")
    else:
        args = [exe]
        if profile in ("stock", "transparent"):
            # The pinned handler rejects a non-Google host BEFORE resolving
            # any token. Do not enable the non-Google override on a real CLI.
            args += ["--enable-bedrock-native", "false", "--enable-vertex-native",
                     "true" if profile == "stock" else "false"]
        else:
            args += ["native-proxy", "--vertex-caller-project", PROJECT,
                     "--vertex-region", REGION, "--vertex-loopback-fixture"]
            if tables:
                args.extend(["--compression", "--compression-mode", "tables-046"])
        args += ["--listen", f"{HOST}:{port}", "--upstream", f"http://{HOST}:{server.server_port}",
                 "--stats", "true", "--max-body-bytes", "256KiB" if wide else "8KiB",
                 "--compression-max-body-bytes", "192KiB" if wide else "4KiB",
                 "--graceful-shutdown-timeout", "1s"]
    with tempfile.TemporaryDirectory() as home, tempfile.TemporaryFile() as output:
        env = BASE["environment"](home)
        env["HEADROOM_PROXY_TOKEN"] = "listener-example"
        with subprocess.Popen(args, cwd=home, env=env, stdout=output, stderr=output) as proc:
            try:
                for _ in range(240):
                    check(proc.poll() is None, "early listener exit: " + profile)
                    try:
                        with socket.create_connection((HOST, port), timeout=0.2):
                            break
                    except OSError:
                        time.sleep(0.025)
                else:
                    raise TimeoutError("listener failed to start: " + profile)
                yield port
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=6)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                        raise
        if profile == "candidate":
            output.seek(0)
            recorded = output.read() + b"".join(
                p.read_bytes() for p in Path(home).rglob("*.json") if p.is_file())
            for private in (b"listener-example", b"fixture-only.", b"private-fixture",
                            PROJECT.encode(), b"request-046", b"opaque", b"table-private-046"):
                check(private not in recorded, "private value in candidate logs or ledger")


def denials(port, server):
    facts = []
    for path, data, code in (
        (RAW, b"not json", 400), (RAW, b"[]", 400), (RAW, b'{"messages":[]}', 400),
        (RAW, b'{"anthropic_version":"v","model":null}', 400),
        (RAW, BODY + b" " * (4097 - len(BODY)), 413),
        (PREFIX + MODEL, BODY, 404), (PREFIX + MODEL + ":unknown", BODY, 404),
    ):
        server.seen.clear()
        status, _, wire = request(port, path, "POST", data, HEADERS)
        check(not server.seen and status == code, f"unexpected admission: {status} vs {code}")
        facts.append((code, wire))
    return facts


def accepted(port, server, oracle=False):
    facts = []
    headers = dict(HEADERS)
    if oracle:
        # Prove upstream replaces the caller, as distinct from this port.
        headers["Authorization"] = "Bearer ignored.synthetic"
    for path, data, code, frames in (
        (RAW, BODY, 200, None), (RAW, RICH, 200, None),
        (RAW, BODY + b" " * (4096 - len(BODY)), 200, None),
        (STREAM, BODY[:-1] + b', "stream":true}', 200, SSE),
        (STREAM + "?alt=sse", RICH, 200, SSE.replace(b"\n", b"\r\n")),
        (STREAM, BODY, 429, None),
        # The pinned native tee ignores bare-CR and unterminated events,
        # but preserves their exact bytes for the client.
        (STREAM, BODY, 200, BASE["MESSAGES"]),
        (STREAM, BODY, 200, SSE.split(b"\n\n")[0]),
        (STREAM, BODY, 200, b'event: error\ndata: {"type":"error"}\n\n'),
    ):
        server.reply = code
        server.sse = frames
        server.seen.clear()
        status, reply, wire = request(port, path, "POST", data, headers)
        check(server.seen == [(path, data, True, "application/json", "request-046", True)],
              "wrong Vertex path/body/bearer or header separation")
        expected = (frames if path.startswith(STREAM) else RESPONSE) if code == 200 else b'{"error":"fixture"}'
        check(status == code and wire == expected, "wrong response bytes/status")
        check(reply.get("X-Request-Id") == "request-046", "wrong request ID")
        facts.append((status, reply.get("Content-Type"), wire))
    return facts


def header_cases(port, server, *, oracle=False, guards=False):
    """Exercise real HTTP/1 repeated fields; never serialize IDs into the result."""
    caller = ("X-Request-Id", "request-046")
    event = ("Accept", "text/event-stream")
    cache = ("Cache-Control", "no-cache")
    pragma = ("Pragma", "no-cache")
    cases = [
        (RAW, []),
        (STREAM, []),
        (STREAM, [event, cache, pragma]),
        (STREAM, [event, ("Accept", "application/json;q=0.7"),
                  ("Cache-Control", "no-store, no-cache")]),
        (STREAM, [caller, event, ("Accept", "application/json")]),
        (STREAM, [caller, ("Connection", "pragma, cache-control"), pragma, cache]),
        (STREAM + "?alt=sse", [("Accept", "text/event-stream, application/json;q=0.2"),
                               ("Accept", "*/*;q=0.01"), cache,
                               ("Cache-Control", "max-age=0"), pragma, pragma]),
    ]
    if guards:
        # These are deliberately stricter than the upstream's general relay.
        cases = [
            (STREAM, [caller, ("X-Request-Id", "second"), ("Cookie", "private"),
                      ("X-Private-Metadata", "private"), ("Last-Event-ID", "private")]),
            (STREAM, [caller, ("Connection", "X-Request-Id, Accept"), event]),
            (STREAM, [("X-Request-Id", "not safe"), event, ("Accept", "application/custom"),
                      cache, ("Cache-Control", "no-store, private"), ("Pragma", "unexpected")]),
            (STREAM, [event] * 5 + [cache] * 5 + [pragma] * 5),
            (RAW, [event, ("Accept", "application/json"), pragma, cache]),
        ]
    facts = []
    generated = set()
    server.reply, server.sse = 200, SSE
    for path, fields in cases:
        server.seen.clear()
        with closing(HTTPConnection(HOST, port, timeout=8)) as conn:
            conn.putrequest("POST", path, skip_accept_encoding=True)
            for name, value in HEADERS.items():
                if name != "X-Request-Id":
                    if oracle and name == "Authorization":
                        value = "Bearer ignored.synthetic"
                    conn.putheader(name, value)
            for name, value in fields:
                conn.putheader(name, value)
            conn.putheader("Content-Length", str(len(BODY)))
            conn.endheaders(BODY)
            response = conn.getresponse()
            check(response.status == 200 and response.read() == (RESPONSE if path == RAW else SSE),
                  "wrong Vertex header fixture status or body")
            accept, control, legacy, ids = server.fields
            check(len(ids) == 1 and response.headers.get_all("X-Request-Id") == list(ids),
                  "missing or inconsistent Vertex request ID")
            check(server.seen == [(path, BODY, True, "application/json", ids[0], True)],
                  "wrong Vertex header fixture path, body or credentials")
            supplied = caller in fields and not guards
            if supplied:
                check(ids[0] == caller[1], "caller ID was not honored")
            else:
                uid = UUID(ids[0])
                check(uid.version == 4 and str(uid) == ids[0] and uid not in generated,
                      "expected a fresh canonical UUIDv4")
                generated.add(uid)
            if guards:
                check((accept, control, legacy) == (("*/*",), (), ()) and not server.private_metadata,
                      "unsupported metadata forwarded")
            facts.append((accept, control, legacy, supplied))
    return facts


def totals(port):
    # Upstream finishes its usage tee asynchronously.
    for _ in range(120):
        status, _, wire = request(port, "/stats")
        check(status == 200, "stats unavailable")
        providers = json.loads(wire)["session_by_provider"]
        current = providers.get("vertex", {})
        if current.get("requests", 0) >= 16:
            check(list(providers) == ["vertex"], "misclassified provider")
            summary = tuple(current[k] for k in (
                "requests", "failed", "input_tokens", "output_tokens", "cache_write_tokens"))
            check(summary == (16, 9, 33, 14, 8), "wrong aggregate usage")
            return summary
        time.sleep(0.025)
    raise TimeoutError("missing Vertex observations")


def protected(port, server):
    server.seen.clear()
    cases = [
        (RAW.replace(PROJECT, "other-project"), {}, 404),
        (RAW.replace(REGION, "us-east1"), {}, 404),
        (RAW.replace("anthropic", "google"), {}, 404),
        (RAW.replace(MODEL, "open-model"), {}, 400),
        (RAW.replace(MODEL, "claude-bad%2Fpath"), {}, 400),
        (RAW.replace(MODEL, "claude-3:alias"), {}, 400),
        (RAW + "?key=other", {}, 400), (STREAM + "?alt=sse&alt=json", {}, 400),
        (RAW, {"Authorization": ""}, 401),
        (RAW, {"authorization": TOKEN}, 401), (RAW, {"content-type": "application/json"}, 415),
        (RAW, {"X-Headroom-Token": "listener-example"}, 401),
        (RAW, {"Connection": "x-test, content-type"}, 415),
        (RAW, {"Host": "other.invalid"}, 403), (RAW, {"Origin": "https://other.invalid"}, 403),
        (RAW, {"Authorization": "Bearer listener-example"}, 401),
        (RAW, {"Authorization": "Bearer not-a-fixture"}, 401),
        (RAW, {"Authorization": TOKEN + " extra"}, 401),
        (RAW, {"Connection": "Authorization"}, 401),
        (RAW, {"X-Headroom-Proxy-Token": "wrong"}, 401),
        (RAW, {"X-Headroom-Base-URL": "http://127.0.0.1:1"}, 400),
        (RAW, {"X-Goog-User-Project": "another-project"}, 400),
        (RAW, {"X-Goog-Api-Key": "another-key"}, 400),
        (RAW, {"X-API-Key": "other"}, 400),
        (RAW, {"Content-Type": "text/plain"}, 415),
        (RAW, {"Content-Encoding": "gzip"}, 400),
        (RAW, {"Upgrade": "websocket"}, 400),
        ("/v1/messages", {}, 404),
    ]
    for index, (path, extra, code) in enumerate(cases):
        status, _, raw = request(port, path, "POST", BODY, {**HEADERS, **extra})
        check(status == code and not server.seen, f"scope/auth guard {index} failed: {status}")
        check(TOKEN.encode() not in raw and PROJECT.encode() not in raw, "reflected secret")
    for path, code in ((RAW, 405), ("/healthz/upstream", 404)):
        status, _, _ = request(port, path, headers=HEADERS)
        check(status == code and not server.seen, "unexpected forwarded GET")
    status, _, _ = request(port, RAW, "POST", [BODY, b" " * 4096], HEADERS)
    check(status == 413 and not server.seen, "chunked limit was not enforced")
    status, _, _ = request(port, RAW, "POST", b'{"anthropic_version":"v","anthropic_version":"v"}', HEADERS)
    check(status == 400 and not server.seen, "ambiguous JSON admitted")
    server.reply = 307
    status, reply, _ = request(port, RAW, "POST", BODY, HEADERS)
    check(status == 502 and not reply.get("Location") and len(server.seen) == 1,
          "redirect followed or exposed")
    return len(cases) + 5


def startup(exe):
    common = ["--vertex-caller-project", PROJECT, "--vertex-region", REGION]
    flags = [common, ["--vertex-region", REGION], ["--vertex-caller-project", PROJECT],
             ["--enable-vertex-native", "true"], ["--vertex-loopback-fixture"],
             [*common, "--vertex-loopback-fixture", "--compression"]]
    with tempfile.TemporaryDirectory() as home:
        for args in flags:
            proc = subprocess.run([exe, "native-proxy", "--listen", f"{HOST}:0", "--upstream",
                                   f"http://{HOST}:1", *args], cwd=home,
                                  env=BASE["environment"](home), timeout=5, capture_output=True)
            check(proc.returncode in (1, 2), "unsafe or incomplete profile accepted")
    return len(flags)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("checkout", type=Path, help="clean, pinned reference source")
    p.add_argument("stock", type=Path, help="stock upstream headroom-proxy")
    p.add_argument("oracle", type=Path, help="upstream with test-only StaticTokenSource runner")
    p.add_argument("candidate", type=Path, help="port headroom binary")
    args = p.parse_args()
    tree, count = BASE["source_tree"](args.checkout)
    check(tree == BASE["TREE"] and count == 2973, "unrecognized reference tree")
    stock, oracle, candidate = (x.resolve(strict=True) for x in (args.stock, args.oracle, args.candidate))
    with ThreadingHTTPServer((HOST, 0), Capture) as server:
        server.seen = []
        worker = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        try:
            with launch(stock, "stock", server) as port:
                negative = denials(port, server)
            with launch(oracle, "oracle", server) as port:
                positive = accepted(port, server, oracle=True)
                check(denials(port, server) == negative, "stock and library differ")
                ledger = totals(port)
                metadata = header_cases(port, server, oracle=True)
            with launch(stock, "transparent", server) as port:
                check(accepted(port, server) == positive, "stock transparent wire mismatch")
                check(header_cases(port, server) == metadata, "stock transparent header mismatch")
            with launch(candidate, "candidate", server) as port:
                check(accepted(port, server) == positive, "wire mismatch")
                check(denials(port, server) == negative, "admission mismatch")
                check(totals(port) == ledger, "ledger mismatch")
                check(header_cases(port, server) == metadata, "Vertex header mismatch")
                header_guards = header_cases(port, server, guards=True)
                guards = protected(port, server)
        finally:
            server.shutdown()
            worker.join(timeout=3)
    print(json.dumps({"release": BASE["RELEASE"], "stock_denials": len(negative),
                      "stock_passthrough": len(positive), "static_source_wire_cases": len(positive),
                      "header_cases": len(metadata), "header_guards": len(header_guards),
                      "usage": ledger,
                      "local_guards": guards, "startup_guards": startup(candidate),
                      "sha256": {k: BASE["sha256"](v) for k, v in [
                          ("stock", stock), ("oracle", oracle), ("candidate", candidate)]},
                      "adc_or_live_vertex_verified": False}))


if __name__ == "__main__":
    main()
