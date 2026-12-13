"""Offline release gate for the independent port against v0.46.0.

Only trusted local binaries, synthetic credentials and loopback peers. This
does not fetch a release, start a provider, authenticate a user or make a
paid request. Exit 0 = every required contract proven, 1 = incomplete or
different, 2 = invalid setup or broken check. See README for build commands.
"""
import argparse
from collections import Counter
from contextlib import contextmanager
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import runpy
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time

RELEASE = "af9f752c802aa9f249aa5be89e10f3f6bccb5623"
TREE = "64d70561e911eae65e87b7532b8942c4ae2cc030"
SDK = "d26d6ca7519d3e03cea375f784247ba52c2906ef76fb70d99f4e999df5e56e55"
ROOT = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
CONTROL = {"X-Headroom-Proxy-Token": "listener-example"}
AUTH = dict(CONTROL, Authorization="Bearer provider-example")
RESPONSES = (
    b'event: response.completed\r\n'
    b'data: {"type":"response.completed","response":\r\n'
    b'data: {"status":"completed","service_tier":"priority","usage":'
    b'{"input_tokens":18,"input_tokens_details":{"cached_tokens":6},"output_tokens":7}}}\r\n\r\n'
)
MESSAGES = (
    b'event: message_start\rdata: {"type":"message_start","message":{"id":"x",'
    b'"usage":{"input_tokens":9,"cache_creation_input_tokens":4,"output_tokens":1}}}\r\r'
    b'event: message_delta\rdata: {"type":"message_delta","delta":{"stop_reason":"end_turn"},'
    b'"usage":{"output_tokens":4}}\r\r'
    b'event: message_stop\rdata: {"type":"message_stop"}\r\r'
)
CHAT = (
    b'data: {"choices":[],"usage":{"prompt_tokens":14,"completion_tokens":6,'
    b'"prompt_tokens_details":{"cached_tokens":4}}}\n\ndata: [DONE]\n\n'
)
EVENTS = {"/v1/responses": RESPONSES, "/v1/messages": MESSAGES, "/v1/chat/completions": CHAT}
BODY = b'{"stream":true, "model":"fixture", "messages":[]}'


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def environment(home):
    return dict(HOME=home, PATH=os.defpath, HF_HUB_OFFLINE="1", HEADROOM_OFFLINE="1",
                AWS_EC2_METADATA_DISABLED="true", NO_PROXY=HOST, no_proxy=HOST,
                XDG_CACHE_HOME=home, XDG_CONFIG_HOME=home, XDG_DATA_HOME=home)


def command(args, timeout=180):
    with tempfile.TemporaryDirectory() as home:
        run = subprocess.run(args, cwd=home, env=environment(home), capture_output=True,
                             text=True, timeout=timeout, check=True)
        return run.stdout, run.stderr


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def git_digest(kind, data):
    return hashlib.sha1(kind + b" " + str(len(data)).encode() + b"\x00" + data).digest()


def source_tree(root):
    """Compute the release Git tree without invoking git or a checkout hook."""
    entries = []

    def walk(base):
        tree = []
        for path in base.iterdir():
            if base == root and path.name == ".git":
                continue
            mode = path.lstat().st_mode
            name = os.fsencode(path.name)
            if stat.S_ISDIR(mode):
                digest = walk(path)
                key, marker = name + b"/", b"40000"
            elif stat.S_ISREG(mode):
                digest = git_digest(b"blob", path.read_bytes())
                key, marker = name, (b"100755" if mode & stat.S_IXUSR else b"100644")
                entries.append(digest)
            else:
                raise ValueError("non-regular file in release tree")
            tree.append((key, marker + b" " + name + b"\0" + digest))
        return git_digest(b"tree", b"".join(value for _, value in sorted(tree)))

    return walk(root).hex(), len(entries)


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def serve(self):
        self.connection.settimeout(6)
        n = int(self.headers.get("Content-Length", 0))
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = bytearray()
            while True:
                n = int(self.rfile.readline(128).split(b";")[0], 16)
                check(n + len(chunks) < 32 * 1024, "unexpected fixture chunk")
                if n == 0:
                    check(self.rfile.readline(128) == b"\r\n", "unexpected fixture trailer")
                    break
                chunks.extend(self.rfile.read(n))
                check(self.rfile.read(2) == b"\r\n", "bad fixture delimiter")
            body = bytes(chunks)
        else:
            check(0 <= n < 32 * 1024, "unexpected fixture length")
            body = self.rfile.read(n)
        self.server.observed.append((self.command, self.path, self.headers, body))
        path = self.path.partition("?")[0].removeprefix("/fixed")
        content_type, content, status = "application/json", b'{"ok":true}', 200
        if path == "/v1/chat/completions" and "probe=stats" in self.path:
            content = b'{"model":"gpt-4o","usage":{"prompt_tokens":90,"completion_tokens":12,' \
                      b'"prompt_tokens_details":{"cached_tokens":60}}}'
        elif path in EVENTS:
            content_type, content = "text/event-stream; charset=utf-8", EVENTS[path]
            if "probe=case" in self.path:
                content_type = "Text/Event-Stream; Charset=UTF-8"
            if "probe=other" in self.path:
                content_type = "text/event-stream-extra"
        elif path == "/healthz":
            status = self.server.health
        elif path == "/redirect":
            status = 307
        else:
            content_type, content = "application/octet-stream", body or b"fixed\x00reply"
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(content)))
        self.send_header("X-Fixture", "one")
        self.send_header("X-Fixture", "two")
        if status == 307:
            self.send_header("Location", "/not-followed")
        self.end_headers()
        # Deliberately split inside data fields and CRLF pairs.
        try:
            for i in range(0, len(content), 7):
                self.wfile.write(content[i:i + 7])
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            if path != "/healthz":
                raise

    do_GET = do_POST = do_PATCH = do_DELETE = serve


@contextmanager
def peer():
    with ThreadingHTTPServer((HOST, 0), Fixture) as server:
        server.observed = []
        server.health = 200
        worker = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join(timeout=3)


def request(port, path, method="GET", body=None, headers=CONTROL):
    client = http.client.HTTPConnection(HOST, port, timeout=8)
    try:
        client.request(method, path, body, headers)
        answer = client.getresponse()
        return answer.status, answer.headers, answer.read()
    finally:
        client.close()


@contextmanager
def listener(exe, server, profile, *extra, disabled=None, channel=None, interceptor=False,
             features=None, override=None):
    native = profile in {"reference", "stable"}
    with socket.socket() as reservation:
        reservation.bind((HOST, 0))
        port = reservation.getsockname()[1]
    with tempfile.TemporaryDirectory() as home:
        env = environment(home)
        env.update(HEADROOM_PROXY_TOKEN="listener-example")
        if interceptor:
            env.update(HEADROOM_PROXY_COMPRESSION="true", HEADROOM_PROXY_COMPRESSION_MODE="off",
                       HEADROOM_PROXY_BETA_HEADER_STICKY="enabled")
        if channel is not None:
            env["HEADROOM_ROLLOUT_CHANNEL"] = channel
        if disabled is not None:
            env["HEADROOM_DISABLE_FEATURES"] = disabled
        if features is not None:
            env["HEADROOM_FEATURES"] = features
        if override is not None:
            env["HEADROOM_UNSAFE_ALLOW_UNSTABLE_FEATURES"] = override
        url = f"http://{HOST}:{server.server_port}"
        if profile == "regular":
            args = [exe, "proxy", "--host", HOST, "--port", str(port), "--stateless",
                    "--openai-api-url", url, "--anthropic-api-url", url]
        else:
            args = [exe] if native else [exe, "native-proxy"]
            args.extend(["--listen", f"{HOST}:{port}", "--upstream", url + "/fixed",
                         "--upstream-timeout", "8s", "--upstream-connect-timeout", "3s",
                         "--max-body-bytes", "16KiB", "--graceful-shutdown-timeout", "1s"])
            if profile == "reference":
                args.extend(["--enable-bedrock-native", "false", "--enable-vertex-native", "false"])
        args.extend(extra)
        with subprocess.Popen(args, cwd=home, env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL) as proc:
            try:
                for _ in range(400):
                    if proc.poll() is not None:
                        raise RuntimeError("listener startup failed: " + profile)
                    try:
                        status, _, _ = request(port, "/livez" if profile == "regular" else "/healthz")
                    except ConnectionRefusedError:
                        time.sleep(0.025)
                        continue
                    check(status == 200, "startup probe rejected: " + profile)
                    break
                else:
                    raise TimeoutError("listener startup timed out: " + profile)
                yield port
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                        raise


def metrics(port):
    status, _, wire = request(port, "/metrics")
    check(status == 200, "metrics unavailable")
    return {line.split()[0]: float(line.split()[1]) for line in wire.decode().splitlines()
            if line and not line.startswith("#") and len(line.split()) == 2}


def sample(exe, profile, *flags, disabled=None):
    """Summarize synthetic network observations rather than storing transcripts."""
    facts = {}
    with peer() as mock, listener(exe, mock, profile, *flags, disabled=disabled) as port:
        cold = metrics(port)
        for metric, label in [("proxy_response_status_count_total", "status"),
                              ("proxy_service_tier_count_total", "tier")]:
            facts["cold_" + metric] = cold.get(metric + "{" + label + '="__init__"}') == 0
        code, _, data = request(port, "/healthz")
        facts["health"] = code == 200 and json.loads(data) == {"ok": True, "service": "headroom-proxy"}
        for upstream_code in [200, 429]:
            mock.health = upstream_code
            code, _, data = request(port, "/healthz/upstream")
            payload = {"ok": True} if upstream_code == 200 else {"ok": False, "upstream_status": 429}
            facts["origin_health_" + str(upstream_code)] = (
                code == (200 if upstream_code == 200 else 503) and json.loads(data) == payload
                and mock.observed[-1][1] == "/healthz"
            )
        mock.health = 200
        for method, path, body in [
            ("PATCH", "/opaque/%E6%9D%B1?a=%2F&a=two+words", b"\x00sample\xff"),
            ("GET", "/v1/conversations/test/items?limit=5", None),
            ("DELETE", "/v1/conversations/test", None),
            *[("POST", path, BODY) for path in EVENTS],
        ]:
            headers = dict(AUTH, Accept="text/event-stream" if path in EVENTS else "*/*")
            headers["Content-Type"] = "application/json" if path in EVENTS else "application/octet-stream"
            before = len(mock.observed)
            code, hs, data = request(port, path, method, body, headers)
            key = method + " " + path
            found = len(mock.observed) == before + 1
            facts[key + " request"] = found and mock.observed[-1][0:2] == (method, "/fixed" + path)
            facts[key + " body"] = found and mock.observed[-1][3] == (body or b"")
            facts[key + " result"] = code == 200 and data == EVENTS.get(path, body or b"fixed\x00reply")
            facts[key + " headers"] = hs.get_all("X-Fixture") == ["one", "two"]
            facts[key + " credentials"] = found and (
                mock.observed[-1][2].get("Authorization") == AUTH["Authorization"]
                and "x-headroom-proxy-token" not in mock.observed[-1][2]
            )
        for path in ["/v1/responses", "/v1/chat/completions"]:
            facts["GET " + path] = request(port, path, headers=AUTH)[0] == 405
        series = metrics(port)
        for label in ['proxy_response_status_count_total{status="completed"}',
                      'proxy_service_tier_count_total{tier="priority"}']:
            facts[label] = series.get(label, 0)
    return facts


def off_observations(exe, profile):
    """Observe real ingress limits, metadata, and response bytes, never caller data."""
    rows = []
    route = ["/v1/messages", "/v1/chat/completions", "/v1/responses"]
    cap = ["--compression-max-body-bytes", "512B"]
    cli = ["--compression", "--compression-mode", "off", *cap]

    def record(path, body, *, method="POST", extra=None, chunked=False):
        headers = {**CONTROL, "Content-Type": "Application/JSON; charset=utf-8",
                   "Authorization": "Bearer sk-fixture", **(extra or {})}
        before = len(mock.observed)
        status, response, result = request(port, path, method, iter([body[:31], body[31:]])
                                           if chunked else body, headers)
        if status == 413:
            check(len(mock.observed) == before, "rejected body reached upstream")
            rows.append((status, response["Content-Type"], result))
            return
        check(status == 200 and len(mock.observed) == before + 1, "unexpected ingress outcome")
        met, url, sent, payload = mock.observed[-1]
        check(met == method and url == "/fixed" + path and sent["Authorization"] == headers["Authorization"]
              and not any(k.lower().startswith("x-headroom-") for k in sent), "interceptor leaked headers")
        check(result == EVENTS.get(path.partition("?")[0], body or b"fixed\x00reply"),
              "unexpected peer response")
        rows.append((status, payload, sent.get_all("OpenAI-Beta"), sent.get_all("Anthropic-Beta")))

    before_key = b'{ "model":"m[1m]", "messages":[{"role":"system","content":{"b":1,"a":2}}],"input":"x","stream":true}'
    # Disabled means transparent, even if the optional capacity is set.
    with peer() as mock, listener(exe, mock, profile, *cap) as port:
        for path in route:
            record(path, before_key.ljust(513))
            check(rows[-1][1] == before_key.ljust(513), "disabled interception changed bytes")
    with peer() as mock, listener(exe, mock, profile, *cli) as port:
        for path in route:
            for chunked in (False, True):
                record(path + "?fixed=true", before_key.ljust(513), chunked=chunked)
                check(rows[-1] == (413, "text/plain; charset=utf-8", b"request body exceeds configured limit"),
                      "unexpected compression cap response")
                record(path, before_key.ljust(512), chunked=chunked)
                payload = json.loads(rows[-1][1])
                if path == route[0]:
                    check(payload["model"] == "m" and "prompt_cache_key" not in payload,
                          "Anthropic suffix was not isolated")
                else:
                    check(payload["model"] == "m[1m]" and
                          payload["prompt_cache_key"] == "179e2f506ab912ca3925acdd4fa6f3e9",
                          "cache prefix mismatched")
            record(path, b" " * 513, extra={"Content-Type": "application/problem+json"})
            record(path, b"{malformed")
            record(path, b'[{"n":5}]')
            record(path, b'{ "model":"m[1m]-later", "n":3, "prompt_cache_key": "customer" }')
            record(path, b'{"model":"m[1m][1m]", "prompt_cache_key":""}')
            for credential in [{"Authorization": "Bearer a.b.c"}, {"User-Agent": "Test CODEX-CLI/1"},
                               {"Authorization": "Bearer sk-ant-oat-example"}]:
                record(path, before_key, extra=credential)
        record("/v1/chat/completions", b'{"n":3,"messages":[]}')
        record("/v1/responses", b'{"model":"gpt-4o","instructions":["x"],"tools":[{"z":2,"a":1}]}')
        record("/v1/responses", b'{"input":[{"role":"system","content":null}],"messages":[{"role":"system","content":"z"}]}')
        for path in ["/v1/messages/count_tokens", "/v1/responses/extra", "/raw"]:
            record(path, b" " * 513)
        record("/v1/messages", b" " * 513, method="PATCH")
        session = {"X-Headroom-Session-Id": "synthetic"}
        record(route[1], BODY, extra={**session, "OpenAI-Beta": "A, b"})
        record(route[2], BODY, extra={**session, "OpenAI-Beta": "B, c"})
        record(route[2], BODY, extra=session)
        check(rows[-1][2] == ["A,b,c"], "OpenAI session union lost")
        record(route[0], BODY, extra=session)
        check(rows[-1][3] is None, "cross-provider beta transfer")
        record(route[0], BODY, extra={**session, "Anthropic-Beta": "x,y"})
        record(route[0], BODY, extra=session)
        check(rows[-1][3] == ["x,y"], "Anthropic session union lost")
        record(route[0], BODY, extra={"X-Headroom-Session-Id": "other"})
        check(rows[-1][3] is None, "cross-session beta transfer")
    with peer() as mock, listener(exe, mock, profile, "--beta-header-sticky", "disabled",
                                  *cap, interceptor=True) as port:
        record(route[1], BODY, extra={**session, "OpenAI-Beta": "A, b"})
        record(route[1], BODY, extra=session)
        check(rows[-1][2] is None and "prompt_cache_key" in json.loads(rows[-1][1]),
              "sticky veto or environment activation mismatch")
        record(route[0], b" " * 513)
        check(rows[-1][0] == 413, "environment activation did not enable cap")
    return rows


def interceptor_guards(candidate):
    """Independent fixed-listener safeguards: do not emulate unsafe fallbacks."""
    flags = ["--compression", "--compression-mode", "off", "--compression-max-body-bytes", "512B"]
    headers = {**CONTROL, "Authorization": "Bearer sk-fixture", "Content-Type": "application/json",
               "X-Headroom-Session-Id": "synthetic"}
    with peer() as mock, listener(candidate, mock, "fixed", *flags) as port:
        for path in EVENTS:
            # No body bytes are sent. A server that buffers before rejecting will time out.
            client = http.client.HTTPConnection(HOST, port, timeout=3)
            try:
                client.putrequest("POST", path)
                for k, v in headers.items():
                    client.putheader(k, v)
                client.putheader("Content-Length", "513")
                client.endheaders()
                response = client.getresponse()
                check(response.status == 413 and response.read() == b"request body exceeds configured limit",
                      "failed header-only admission")
            finally:
                client.close()
        code, _, _ = request(port, "/v1/messages", "POST", b" " * 513,
                             {"Content-Type": "application/json"})
        check(code == 401 and not mock.observed, "admission ran before authorization")
        for condition in [{"Digest": "synthetic"}, {"Signature-Input": "synthetic"},
                          {"Content-Encoding": "identity"}, {"X-Headroom-Bypass": "true"},
                          {"Authorization": "Bearer opaque"}, {"Authorization": "Basic synthetic"},
                          {"X-Amz-Content-Sha256": "synthetic"}]:
            for path in EVENTS:
                payload = b'{ "model": "m[1m]", "messages":[] }'
                status, _, _ = request(port, path, "POST", payload, headers | condition)
                check(status == 200 and mock.observed[-1][3] == payload, "protected bytes changed")
        for path, body in [("/v1/responses?x-amz-%73ignature=synthetic", BODY),
                           ("/v1/chat/completions", br'{"a":1,"\u0061":2}'),
                           ("/v1/responses", br'{"\u0024serde_json::private::Number":"12"}')]:
            status, _, _ = request(port, path, "POST", body, headers)
            check(status == 200 and mock.observed[-1][3] == body, "ambiguous body changed")

        def send(extra):
            request(port, "/v1/chat/completions", "POST", BODY, headers | extra)
            return mock.observed[-1][2].get("OpenAI-Beta")

        check(send({"OpenAI-Beta": "demo"}) == "demo", "beta source missing")
        for other in [{"OpenAI-Project": "other"}, {"OpenAI-Organization": "other"},
                      {"Authorization": "Bearer sk-separate"}, {"Connection": "OpenAI-Beta"}]:
            check(send(other) is None, "beta crossed authorization or tenant scope")
        check(send({}) == "demo", "beta not retained")
    with peer() as mock, listener(candidate, mock, "fixed", "--compression",
                                  "--compression-max-body-bytes", "64KiB") as port:
        check(request(port, "/v1/messages", "POST", b" " * 16385, headers)[0] == 413
              and not mock.observed, "interceptor increased hard ceiling")


def native_interceptor(candidate, native):
    expected = off_observations(native, "reference")
    actual = off_observations(candidate, "fixed")
    interceptor_guards(candidate)
    return dict(status="pass" if actual == expected else "different",
                compared=len(expected), equal=sum(a == b for a, b in zip(actual, expected)),
                scope="master switch, off metadata and limits on synthetic JSON; not live_zone")


def safety(exe):
    with peer() as mock, listener(exe, mock, "fixed", "--metrics-require-loopback", "true") as port:
        for headers, status in [
            ({}, 401), ({"Authorization": "Bearer listener-example",
                        "X-Headroom-Proxy-Token": "wrong"}, 401),
            (dict(CONTROL, **{"X-Headroom-Token": "listener-example"}), 401),
            (dict(AUTH, Host="outside.invalid"), 403),
            (dict(AUTH, **{"X-Headroom-Base-Url": "http://127.0.0.1:1"}), 400),
            (dict(AUTH, **{"X-Headroom-Bedrock": "messages"}), 400),
        ]:
            check(request(port, "/v1/responses", headers=headers)[0] == status, "unexpected guard result")
        check(request(port, "/opaque", "POST", b"0" * 16385)[0] == 413, "body limit not enforced")
        check(request(port, "/p/fixture/api/hello", headers={})[0] == 200, "hello probe failed")
        check(not mock.observed, "rejected or local-only requests forwarded")
        status, hs, _ = request(port, "/redirect")
        check(status == 307 and hs["Location"] == "/not-followed" and len(mock.observed) == 1,
              "redirect was not returned intact")
        check(request(port, "/opaque", headers={"Authorization": "Bearer listener-example"})[0] == 200
              and "authorization" not in mock.observed[-1][2], "listener credential forwarded")
        check(request(port, "/metrics")[0] == 200, "local metrics rejected")
    return {"guards": 11}


def python_policy(exe, source):
    policy = source / "headroom/proxy"
    parse = runpy.run_path(str(policy / "sse_byte_buffer_policy.py"))["parse_sse_events_from_byte_buffer"]
    is_sse = runpy.run_path(str(policy / "nonstream_sse_policy.py"))["is_event_stream"]
    splits = 0
    for content in EVENTS.values():
        baseline = parse(bytearray(content))
        for i in range(len(content) + 1):
            buf = bytearray(content[:i])
            first = parse(buf)
            buf.extend(content[i:])
            check(first + parse(buf) == baseline and not buf, "reference split mismatch")
            splits += 1
    with peer() as mock, listener(exe, mock, "regular") as port:
        for path in EVENTS:
            status, _, wire = request(port, path, "POST", BODY, dict(AUTH, **{"Content-Type": "application/json"}))
            check(status == 200 and wire == EVENTS[path], "regular SSE bytes changed: " + path)
        series = metrics(port)
        expected = dict(headroom_sse_usage_observed=3, headroom_output_tokens=17, headroom_new_input_tokens=35)
        check(all(series.get(k) == v for k, v in expected.items()), "regular SSE token accounting differs")
        observed = 3
        for suffix in ["case", "other"]:
            status, hs, wire = request(port, "/v1/responses?probe=" + suffix, "POST", BODY, AUTH)
            check(status == 200 and wire == RESPONSES, "media type probe failed")
            observed += int(is_sse(hs["Content-Type"]))
            check(metrics(port)["headroom_sse_usage_observed"] == observed, "SSE media type classification")
    return {"python_split_positions": splits, "rust_cli_streams": 5, "baseline_usage": expected}


def compare(candidate, native, *flags, observed=True, disabled=None):
    wanted = sample(native, "reference", *flags, disabled=disabled)
    got = sample(candidate, "fixed", *flags, disabled=disabled)
    # Matching absence of a measurement is not evidence unless the
    # operator explicitly disabled that measurement.
    invalid = [key for key, value in wanted.items()
               if value != (int(observed) if key.startswith("proxy_") else True)]
    check(not invalid, "unexpected reference result: " + ", ".join(invalid))
    mismatch = [k for k, value in wanted.items() if got.get(k) != value]
    return dict(status="different" if mismatch else "pass",
                compared=len(wanted), differences=mismatch)


def native_host(candidate, native):
    # Host rewriting changes a virtual-host routing input, never the URL
    # chosen by the operator. Only exercise explicit local fixture peers.
    matrix = [([], True), (["--rewrite-host", "true"], True),
              (["--rewrite-host", "false"], False), (["--no-rewrite-host"], False),
              (["--no-rewrite-host", "--rewrite-host", "true"], False),
              (["--rewrite-host", "false", "--no-rewrite-host"], False)]
    samples = guards = 0
    for flags, rewrite in matrix:
        for exe, profile in [(native, "reference"), (candidate, "fixed")]:
            with peer() as mock, listener(exe, mock, profile, *flags) as port:
                for host, method, path, payload in [
                        (HOST, "GET", "/opaque?q=%2F", None),
                        ("localhost", "POST", "/opaque", b"fixture"),
                        ("LocalHost", "POST", "/v1/responses", BODY)]:
                    original = f"{host}:{port}"
                    headers = dict(AUTH, Host=original)
                    code, _, wire = request(port, path, method, payload, headers)
                    check(code == 200 and wire == (RESPONSES if payload == BODY else payload or b"fixed\x00reply"),
                          "Host policy changed the response")
                    actual_method, actual_path, upstream, body = mock.observed[-1]
                    expected = f"{HOST}:{mock.server_port}" if rewrite else original
                    check((actual_method, actual_path, body) == (method, "/fixed" + path, payload or b"")
                          and upstream.get_all("Host") == [expected]
                          and "x-headroom-proxy-token" not in upstream, "Host policy changed the request")
                    samples += 1
                check(len(mock.observed) == 3, "duplicate upstream request")
                if not rewrite and profile == "fixed":
                    for headers in [dict(AUTH, Host="outside.invalid"),
                                    dict(AUTH, Host=f"localhost:{mock.server_port}"),
                                    dict(AUTH, Connection="keep-alive, hOsT"),
                                    dict(AUTH, Connection="Upgrade", Upgrade="websocket")]:
                        check(request(port, "/opaque", headers=headers)[0] in {400, 403}
                              and len(mock.observed) == 3, "unsafe Host accepted")
                        guards += 1
    for origin in ["https://example.invalid", "http://localhost:99", "https://127.0.0.1:99",
                   "http://127.1:99", "http://0x7f000001:99"]:
        with tempfile.TemporaryDirectory() as home:
            r = subprocess.run([candidate, "native-proxy", "--listen", f"{HOST}:0",
                                "--upstream", origin, "--no-rewrite-host"], timeout=4,
                               cwd=home, env=environment(home), capture_output=True)
            check(r.returncode == 1 and b"preserving Host requires" in r.stderr,
                  "nonliteral or non-HTTP upstream accepted")
            guards += 1
    check(samples == 36 and guards == 21, "missing Host policy cases")
    return {"pairs": samples // 2, "guards": guards,
            "scope": "ordinary HTTP to a literal loopback fixture, not TLS or WebSocket"}


def native_listener(candidate, native, source):
    output, _ = command([sys.executable, "-IB", ROOT / "scripts/verify_listener_046.py",
                         "--candidate", candidate, "--native-proxy", native, "--upstream", source],
                        timeout=240)
    evidence = json.loads(output)
    check(evidence == {"profiles": 5, "wire_pairs": 65, "local_probes": 20,
                       "stricter_loopback": True, "guards": 24, "startup": 17,
                       "transport_pairs": 6},
          "incomplete listener or header policy checks")
    return dict(status="different", **evidence,
                scope="selected hints only; unlike upstream, loopback is not exempt from listener auth")


def native_options(candidate, native):
    def names(argv):
        stdout, _ = command([*argv, "--help"])
        return set(re.findall(r"^\s*(--[a-z][a-z0-9-]+)\b", stdout, re.M))

    expected = names([native])
    offered = names([candidate, "native-proxy"])
    check(len(expected) == 35 and "--upstream" in offered, "unexpected native CLI inventory")
    return dict(status="different" if expected != offered else "pass",
                common=sorted(expected & offered), missing=sorted(expected - offered),
                additional=sorted(offered - expected), scope="names only; not behavior")


def client_policy(candidate, native, source, actual, oracle, compiler):
    out, _ = command([sys.executable, "-IB", ROOT / "scripts/verify_auth_mode_046.py",
                      "--candidate", candidate, "--native-proxy", native,
                      "--upstream", source, "--candidate-core", actual,
                      "--native-core", oracle, "--rustc", compiler], timeout=420)
    data = json.loads(out)
    check(data["account_checks"] is False and data["body_pairs"] == data["policy_events"] == 72
          and data["invalid_configs"] == 2 and data["quiet_defaults"] == 18
          and data["rust"]["counts"] == {"class": 780, "mode": 3, "ttl": 8, "gain": 8100}
          and re.fullmatch("[0-9a-f]{64}", data["rust"]["sha256"]),
          "missing or incomplete client mode comparison")
    return {**data, "scope": "local client hints, policy selection and cache keys; no account access"}


def frozen_prefix(candidate, native, source, actual, oracle, compiler):
    out, _ = command([sys.executable, "-IB", ROOT / "scripts/verify_cache_control_046.py",
                      "--candidate", candidate, "--native-proxy", native,
                      "--upstream", source, "--candidate-core", actual,
                      "--native-core", oracle, "--rustc", compiler], timeout=420)
    data = json.loads(out)
    check(data["account_checks"] is False and data["full_live_zone"] is False
          and data["body_pairs"] == 108 and data["floor_events"] == 60
          and data["ttl_warnings"] == 21 and data["protected"] == 7
          and data["invalid_configs"] == 6 and data["rust"]["exact"] == 16384
          and data["rust"]["sha256"] == "6946cd6126c7fb50b84b27de52fad9728cad2eac60233b8de8658c0ad19619f0"
          and set(data["transforms"]) == {"enabled", "disabled"}
          and all(row["exact"] + len(row["differences"]) == 3 for row in data["transforms"].values()),
          "frozen boundary, transform or policy evidence incomplete")
    different = any(row["differences"] for row in data["transforms"].values())
    return dict(status="different" if different else "unverified", **data,
                scope="local Anthropic prefix policy and selected tool outputs, not full live_zone")


def fixed_stats(exe, profile):
    with tempfile.TemporaryDirectory() as home, peer() as mock:
        ledger = Path(home) / "synthetic-stats.json"
        with listener(exe, mock, profile, "--stats", "true", "--stats-path", str(ledger)) as port:
            status, _, raw = request(port, "/stats")
            check(status == 200 and not mock.observed and json.loads(raw)["requests"]["total"] == 0,
                  "stats are not local")
            headers = dict(AUTH, **{"Content-Type": "application/json"})
            status, _, _ = request(port, "/v1/chat/completions?probe=stats", "POST", BODY, headers)
            check(status == 200, "synthetic stats input rejected")
            for _ in range(100):
                data = json.loads(request(port, "/stats")[2])
                if data["requests"]["total"]:
                    break
                time.sleep(0.025)
            fields = dict(requests=data["requests"], tokens=data["tokens"])
            for name in ["hour", "day", "week", "month"]:
                bucket = json.loads(request(port, "/stats/timeseries?bucket=" + name)[2])
                fields[name] = sum(item["requests"] for item in bucket["points"])
            fields["events"] = len(json.loads(request(port, "/stats/events?limit=1")[2])["events"])
            fields["dashboard"] = request(port, "/dashboard")[0]
            check(len(mock.observed) == 1, "stats request left the listener")
        with listener(exe, mock, profile, "--stats", "true", "--stats-path", str(ledger)) as port:
            reloaded = json.loads(request(port, "/stats")[2])
            fields["restart"] = [reloaded["session"]["requests"], reloaded["lifetime"]["requests"],
                                 reloaded["lifetime"]["input_tokens"]]
        return fields


def native_rollout(candidate, native):
    """Only stable, no-override controls. This never requests any provider."""
    digests = []
    for flags, disabled in [([], None), (["--enable-responses-streaming", "false"], None),
                            (["--enable-responses-streaming", "true"], "openai_responses_streaming")]:
        observations = []
        for exe, profile in [(native, "stable"), (candidate, "fixed")]:
            with peer() as mock, listener(exe, mock, profile, *flags, disabled=disabled) as port:
                status, _, body = request(port, "/rollout/status")
                check(status == 200 and not mock.observed, "rollout/status must be local")
                observations.append(body)
        if observations[0] != observations[1]:
            return {"status": "different", "reason": "stable policy snapshot differs"}
        result = json.loads(observations[0])
        check(result["channel"] == "stable" and result["unsafe_override"] is False,
              "unexpected rollout policy")
        digests.append(result["snapshot_digest"])
    check(len(set(digests)) == 3, "effective veto and requested switch were conflated")
    # Exercise the policy selector, not just the presence of a flag.
    variants = [(["--rollout-channel", "stable"], None), ([], "prod"),
                (["--rollout-channel", "production"], "canary")]
    for flags, channel in variants:
        for exe, profile in [(native, "stable"), (candidate, "fixed")]:
            with peer() as mock, listener(exe, mock, profile, *flags, channel=channel) as port:
                status, _, body = request(port, "/rollout/status")
                check(status == 200 and not mock.observed, "local stable selector expected")
                if json.loads(body)["snapshot_digest"] != digests[0]:
                    return {"status": "different", "reason": "stable selector or precedence differs"}
    expected = fixed_stats(native, "reference")
    actual = fixed_stats(candidate, "fixed")
    check(expected["requests"]["total"] == 1 and expected["tokens"]["input"] == 30
          and expected["restart"] == [0, 1, 30], "reference stats incorrect")
    if actual != expected:
        return {"status": "different", "reason": "fixed-origin aggregate or restart mismatch"}
    return {"status": "unverified", "stable_profiles_matched": len(digests),
            "stable_selector_matches": len(variants),
            "fixed_stats_fields_matched": sorted(expected),
            "snapshot_digests": digests,
            "scope": "selected stable policies and stats; compression, provider activation and TLS policy unverified"}


def rollout_matrix(candidate, native, source):
    """Canary is registry-only. Never enable or request a provider without a veto."""
    vectors = json.loads((source / "tests/fixtures/rollout_policy_vectors.json").read_bytes())
    check(len(vectors) == 6, "unexpected pinned rollout fixture")
    probes = {(v["channel"], v["requested"], v["disabled"], v["unsafe"]): v for v in vectors}
    matched = set()
    snapshots = set()
    observed_streams = 0
    aliases = {"stable": "production", "beta": "preview", "canary": "nightly", "dev": "development"}
    for channel, alias in aliases.items():
        for mask in range(8):
            requested, disabled, override = (bool(mask & bit) for bit in (1, 2, 4))
            # Vary the orthogonal Bedrock and Responses vetoes as well.
            wanted = [" CANARY-Probe ", "canary_probe"] if requested else []
            if disabled:
                wanted += ["OPENAI-Responses-Streaming"]
            if override:
                wanted += ["native-bedrock"]
            vetoes = ["canary-probe"] if disabled else []
            if requested:
                vetoes += ["openai_responses_streaming"]
            settings = dict(disabled=";".join(vetoes), channel=" " + alias.upper() + " ",
                            features=";".join(wanted), override=str(override).lower())
            args = ["--enable-bedrock-native", "false", "--enable-responses-streaming",
                    str(not disabled).lower()]
            # Exercise conflicting CLI/environment selectors together.
            if requested and disabled:
                args += ["--rollout-channel", settings["channel"],
                         "--features", settings["features"], "--disable-features", settings["disabled"],
                         "--unsafe-allow-unstable-features", settings["override"]]
                settings = dict(channel="beta" if channel == "stable" else "stable",
                                features="", disabled="", override=str(not override).lower())
            key = (channel, requested, disabled, override)
            observations = []
            for binary, profile in [(native, "stable"), (candidate, "fixed")]:
                with peer() as mock, listener(binary, mock, profile, *args, **settings) as port:
                    status, headers, body = request(port, "/rollout/status")
                    check(status == 200 and headers["Content-Type"] == "application/json"
                          and not mock.observed, "rollout status is not local JSON")
                    state = json.loads(body)
                    probe, bedrock, stream = state["features"]
                    check(state["channel"] == channel and state["unsafe_override"] == override
                          and state["qualification_eligible"] == (not override), "wrong channel provenance")
                    check(bedrock["name"] == "native_bedrock" and not bedrock["enabled"]
                          and bedrock["decision"] == "disabled" and bedrock["requested"] == override,
                          "legacy Bedrock veto incorrect")
                    if key in probes:
                        expected = probes[key]
                        check(probe["name"] == "canary_probe"
                              and all(probe[k] == expected[k] for k in ("enabled", "decision")),
                              "disagreement with shared rollout vector")
                        matched.add(key)
                    enabled = not requested and not disabled
                    check(stream["enabled"] == enabled and stream["requested"], "wrong Responses policy")
                    auth = dict(AUTH, Accept="text/event-stream", **{"Content-Type": "application/json"})
                    code, _, wire = request(port, "/v1/responses", "POST", BODY, auth)
                    check(code == 200 and wire == RESPONSES and len(mock.observed) == 1
                          and mock.observed[0][3] == BODY, "Responses wire or dispatch changed")
                    # The observation tee may finish after the final wire byte.
                    series = 'proxy_response_status_count_total{status="completed"}'
                    for attempt in range(50):
                        count = metrics(port).get(series, 0)
                        if count or (not enabled and attempt >= 2):
                            break
                        time.sleep(0.01)
                    check(count == int(enabled), f"stream observation mismatch: {key}, {profile}")
                    check(request(port, "/rollout/status")[2] == body and len(mock.observed) == 1,
                          "rollout changed or left the listener")
                    observations.append(body)
            if observations[0] != observations[1]:
                return {"status": "different", "case": list(key)}
            snapshots.add(observations[0])
            observed_streams += int(enabled)
    check(len(snapshots) == 32 and len(matched) == 6 and observed_streams == 8, "incomplete rollout matrix")

    # Reject unknown selectors on both binaries. Never attempt unvetoed
    # Bedrock activation on the reference; the port must reject it.
    guards = 0
    for binary, prefix in [(native, []), (candidate, ["native-proxy"])]:
        invalid = [["--rollout-channel", "next"], ["--features", "bad"],
                   ["--disable-features", "canary_probe,typo"]]
        if prefix:
            invalid += [["--features", "native_bedrock"], ["--enable-bedrock-native", "true"],
                        ["--rollout-channel", "dev", "--features", "native-bedrock",
                         "--unsafe-allow-unstable-features", "true"]]
        for i, flags in enumerate(invalid):
            with tempfile.TemporaryDirectory() as home:
                result = subprocess.run([binary, *prefix, "--listen", f"{HOST}:0",
                                         "--upstream", f"http://{HOST}:9", *flags], env=environment(home),
                                        cwd=home, timeout=4, capture_output=True)
                check(result.returncode == (2 if i < 3 else 1)
                      and (i < 3 or b"native_bedrock cannot run" in result.stderr),
                      "invalid selector or unsupported activation accepted")
                guards += 1
    return {"exact_snapshots": len(snapshots), "shared_fixture_vectors": len(matched),
            "stream_observed": observed_streams, "stream_unobserved": len(snapshots) - observed_streams,
            "startup_rejections": guards,
            "scope": "four rollout channels, canary registry, legacy vetoes and Responses observation only"}


def compare_core(source, native, port, compiler):
    """Compare bytes and fields against the built Rust library, not just captures."""
    check(compiler.is_file() and compiler.name == "rustc", "supply the trusted toolchain rustc")
    with tempfile.TemporaryDirectory() as home:
        env = environment(home)
        env["PATH"] = str(compiler.parent) + os.pathsep + os.defpath
        run = subprocess.run([sys.executable, "-IB", ROOT / "scripts/compare_native_046.py",
                              source, native, port], capture_output=True, text=True,
                             cwd=home, env=env, timeout=360)
    groups = {}
    sizes = {"text_crusher": 6, "log_compressor short": 19, "log_compressor long": 1,
             "diff_compressor short": 22, "diff_compressor long": 5}
    for name, bodies, count, fields, total in re.findall(
            r"^([a-z_]+(?: short| long)?): bytes (\d+)/(\d+), all compared fields (\d+)/(\d+)$",
            run.stdout, re.M):
        check(name not in groups and count == total and 0 <= int(fields) <= int(bodies) <= int(total),
              "invalid or duplicate transform result")
        groups[name] = dict(total=int(total), bodies=int(bodies), fields=int(fields))
    check({k: v["total"] for k, v in groups.items()} == sizes, "incomplete native probe")
    mismatch = any(v["fields"] != v["total"] for v in groups.values())
    check(run.returncode == int(mismatch), "invalid native probe exit")
    return {"status": "different" if mismatch else "unverified", "cases": groups,
            "native_core_sha256": sha256(native), "candidate_core_sha256": sha256(port),
            "scope": "53 no-store Rust cases, not all encoders, models or token accounting"}


def codec(exe, source):
    stdout, _ = command([exe, source / "tests/parity/fixtures/compaction_codec/cases.json"])
    check("Matched 193 decoder cases (43 exact reversals)" in stdout, "decoder replay incomplete")
    return {"decoder_cases": 193, "exact_reversals": 43}


def public_sse(exe):
    stdout, _ = command([exe, "--quiet"])
    check("33 passed; 0 failed; 0 ignored;" in stdout, "public SSE tests incomplete")
    return {"passed": 33, "scope": "deterministic v0.46.0 cases, not upstream property tests"}


def sdk_inventory(python):
    stdout, _ = command([python, "-IB", ROOT / "adapters/python-compat/sdk_surface.py"])
    data = json.loads(stdout)
    entries = data["exports"]
    contract = [{k: item[k] for k in ("name", "signature", "fields")} for item in entries]
    digest = hashlib.sha256(json.dumps(contract, sort_keys=True).encode()).hexdigest()
    check(data["version"] == "0.46.0" and data["package_files"] == 611
          and data["signature_sha256"] == digest == SDK, "unexpected Python contract")
    check(len({e["name"] for e in entries}) == len(entries) == data["total"] == 88,
          "Python export count drift")
    by_status = Counter(e["status"] for e in entries)
    check(set(by_status) <= {"native", "partial", "delegated", "unimplemented"}
          and by_status["native"] == data["matches"] == data["total"] - data["gaps"]
          and all(by_status[k] == data[k] for k in ("partial", "delegated", "unimplemented")),
          "invalid Python coverage partition")
    return {"signature_sha256": digest, "total": len(entries), "package_files": data["package_files"],
            "fully_native": by_status["native"], **{k: sorted(e["name"] for e in entries if e["status"] == k)
                                                    for k in ("partial", "delegated", "unimplemented")}}


def sdk_loopback(python, candidate, source, *, example=None):
    _, err = command([python, "-E", "-s", "-B", ROOT / "adapters/python-compat/verify.py",
                      candidate, "--reference"], timeout=300)
    result = re.search(r"Ran (\d+) tests?", err)
    check(result and int(result.group(1)) >= 72 and re.search(r"^OK$", err, re.M),
          "SDK loopback tests absent, skipped or incomplete")
    output, detail = command([python, "-IB", ROOT / "adapters/python-compat/verify_cache_policy.py",
                              source / "tests"])
    policy = json.loads(output)
    check("Ran 11 tests" in detail and re.search(r"^OK$", detail, re.M) and policy == {
        "test_anthropic.py": {"histories": 9, "sha256":
                              "a19786db579ab161c64929cd2fff6f50855850e898757561fb8e7cd934c9e25e"},
        "test_google.py": {"histories": 5, "sha256":
                           "63bc1a6a53bd9dbff09b25c0d1d2da8b4738818ffc81c299b3676456ae3972f6"},
        "test_openai.py": {"histories": 15, "sha256":
                           "ac0208e9af6c64be187950d8df6bad4fc3ab1d2cdbae7073b62628891b98940c"},
    }, "local cache planning checks incomplete")
    local_report = {"status": "unverified"}
    if example:
        output, detail = command([python, "-IB", ROOT / "adapters/python-compat/verify_local.py",
                                  example], timeout=180)
        counts = json.loads(output)
        check(counts == {"batches": 66, "concurrent": 275, "messages": 65, "texts": 275, "waste": 131}
              and "Ran 4 tests" in detail and re.search(r"^OK$", detail, re.M),
              "local SDK example incomplete")
        output, detail = command([python, "-IB", ROOT / "adapters/python-compat/verify_analysis.py",
                                  source / "tests", example], timeout=240)
        analysis = json.loads(output)
        check("Ran 6 tests" in detail and re.search(r"^OK$", detail, re.M)
              and analysis == {
                  "detector_inputs": 7, "parser_inputs": 7,
                  "fixture_sha256": {
                      "test_cache_aligner_detector_only.py":
                          "1d8fb1c4f7562046a934c139a4879c5771fd0b177104f2bbb5d6b6e84b97d234",
                      "test_parser.py":
                          "e02f4a1c757200b4c2e2abeeb5193a14c88e85a6d2772c4dce5c465f9f865fb7",
                  },
              }, "local parser or detector checks incomplete")
        local_report = {"status": "pass", "counts": counts, "sha256": sha256(example),
                        "analysis": analysis, "scope": "selected estimator, waste, parser and detector fixtures"}
    output, detail = command([python, "-IB", ROOT / "adapters/python-compat/verify_relevance.py",
                              source / "tests/test_relevance.py"])
    ranking = json.loads(output)
    check("Ran 6 tests" in detail and re.search(r"^OK$", detail, re.M)
          and ranking == {"fixture_sha256": "2085ee8fe3e7a1f4eaf38bf3b09755f081ac84cad673ac0c4de81bedb577062d",
                          "fixtures": 8, "items": 15, "profiles": ["bm25", "hybrid-no-model"]},
          "local relevance verification incomplete")
    return {"tests": int(result.group(1)), "local_examples": local_report, "relevance": ranking,
            "cache_planning": policy, "scope": "offline adapter including reference worker; "
            "paired fixture histories, not live provider caches"}


def gemini_restart_and_file(python, candidate, source, extras):
    out, _ = command([python, "-IB", ROOT / "scripts/verify_gemini_batch_046.py",
                      "--candidate", candidate, "--upstream", source, "--extras", extras],
                     timeout=840)
    data = json.loads(out)
    check(all(data[key] is True for key in ("file_passthrough", "post_restart_passthrough",
                                           "same_process_continuation"))
          and type(data["post_restart_continuations"]) is int
          and data["post_restart_continuations"] == 0 and data["ttl_seconds"] == 86400
          and data["recovered_records"] == 200
          and all(type(data[k]) is bool for k in ("same_markers", "candidate_exact_text",
                                                   "reference_exact_text")),
          "incomplete file or restart comparison")
    wire = data["wire_046"]
    check(all(wire[k] is True for k in ("create_row_equal", "continuation_equal", "same_markers",
                                         "post_restart_passthrough"))
          and wire["recovered_records"] == 200, "selected inline comparison incomplete")
    check(wire["extended"] == {"creates": 14, "polls": 14, "continuations": 20},
          "extended inline differential missing or incomplete")
    # This top-level lifecycle has always enabled CONTINUATION and
    # USER_ARRAYS. It is *not* the ordinary proxy's zero-configuration path.
    check(data["same_markers"] is True and data["candidate_exact_text"] is False
          and data["reference_exact_text"] is False, "two-switch marker or recovery mismatch")
    expected = {
        "configured_create_errors": {
            "malformed": 7, "non_object": 6, "non_utf8": 2, "pre_header_abort": 2,
            "provider_passthrough": 4, "create_attempts": 6, "continuations": 0, "retries": 0,
        },
        "zero_configuration": {
            "creates": 13, "polls": 13, "matched_creates": 10, "matched_polls": 12,
            "create_differences": ["omitted", "multipart", "system"],
            "candidate_continuations": 0, "reference_continuations": 1,
        },
        "two_switch_arrays": {
            "create_row_equal": True, "continuation_equal": True, "marker_length": 12,
            "matrix": {"creates": 14, "polls": 14, "continuations": 17,
                       "matched_creates": 13, "matched_polls": 12,
                       "unresolved": ["user-parts", "rounds"]},
        },
        "legacy_wire": {"marker_length": 24, "exact_text": True, "item_count": 200},
    }
    for name, profile in expected.items():
        check(json.dumps(data[name], sort_keys=True) == json.dumps(profile, sort_keys=True),
              "unexpected Gemini profile: " + name)
    return {"file_passthrough": True, "post_restart_passthrough": True,
            "same_process_continuation": True, "post_restart_continuations": 0,
            "ttl_seconds": 86400, "recovered_records": data["recovered_records"],
            "same_markers": data["same_markers"], "reference_exact_text": data["reference_exact_text"],
            "candidate_exact_text": data["candidate_exact_text"],
            "primary_profile": "two_switch_arrays", "selected_wire_profile": wire,
            **{name: data[name] for name in expected},
            "scope": "selected local Python and CLI paths; not service access, quotas or capacity"}


def local(script, candidate):
    command([sys.executable, "-I", "-B", ROOT / "scripts" / script, candidate])
    return {"script": script}


class Gate:
    def __init__(self):
        self.tests = {}

    def add(self, key, status, **details):
        if key in self.tests:
            raise AssertionError("duplicate contract")
        self.tests[key] = dict(status=status, **details)

    def run(self, key, function, *args, **kwargs):
        if None in args:
            self.add(key, "unverified", reason="local input not supplied")
            return None
        try:
            result = function(*args, **kwargs)
        except (OSError, ValueError, RuntimeError, KeyError, AssertionError, TypeError,
                subprocess.SubprocessError, http.client.HTTPException) as error:
            # No subprocess output, arbitrary paths, URLs, payloads or headers
            # in the JSON. Only expose the fixed check identifier/error type.
            self.add(key, "error", error=type(error).__name__)
            return None
        self.add(key, **dict({"status": "pass"}, **result))
        return result

    def emit(self):
        statuses = {row["status"] for row in self.tests.values()}
        complete = bool(self.tests) and statuses == {"pass"}
        print(json.dumps(dict(reference=RELEASE, full_compatibility=complete, checks=self.tests),
                         sort_keys=True, indent=2))
        return 0 if complete else 2 if "error" in statuses else 1


def source_check(source):
    digest, count = source_tree(source)
    check((digest, count) == (TREE, 2973), "not the pinned source tree")
    return {"git_tree": digest, "files": count}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=Path, help="trusted port: headroom binary")
    parser.add_argument("--upstream", required=True, type=Path, help="pristine v0.46.0 checkout")
    parser.add_argument("--native-proxy", type=Path, help="unmodified upstream headroom-proxy executable")
    parser.add_argument("--python", type=Path, help="locked headroom-ai 0.46.0 Linux x86_64 venv interpreter")
    parser.add_argument("--sdk-example", type=Path, help="port sdk_046 example executable")
    parser.add_argument("--gemini-extras", type=Path, help="isolated pinned FastAPI extras directory")
    parser.add_argument("--codec", type=Path, help="port verify_046 example executable")
    parser.add_argument("--sse-contract", type=Path, help="port sse_contract_046 test executable")
    parser.add_argument("--native-core", type=Path, help="upstream headroom-core Cargo rlib")
    parser.add_argument("--candidate-core", type=Path, help="port headroom-core Cargo rlib")
    parser.add_argument("--rustc", type=Path, help="matching real Rust compiler (not a rustup shim)")
    args = parser.parse_args()
    # Preserve interpreter symlinks: resolving venv/bin/python would silently
    # test the system environment.
    paths = {k: p.absolute() if p else None for k, p in vars(args).items()}
    source, exe, native, python = (paths[k] for k in ("upstream", "candidate", "native_proxy", "python"))
    gate = Gate()
    if not gate.run("release_source", source_check, source):
        return gate.emit()
    gate.run("port_binary", lambda p: {"sha256": sha256(p)}, exe)
    gate.run("upstream_binary", lambda p: {"sha256": sha256(p)}, native)
    gate.run("native_option_names", native_options, exe, native)
    gate.run("native_listener_controls", native_listener, exe, native, source)
    gate.run("native_http_sse", compare, exe, native)
    gate.run("native_opaque_responses", compare, exe, native,
             "--enable-responses-streaming", "false", observed=False)
    gate.run("native_force_off", compare, exe, native,
             "--enable-responses-streaming", "true", disabled=" OPENAI-Responses-Streaming; ", observed=False)
    gate.run("fixed_origin_guards", safety, exe)
    gate.run("native_rollout", native_rollout, exe, native)
    gate.run("native_rollout_matrix", rollout_matrix, exe, native, source)
    gate.run("native_local_host", native_host, exe, native)
    gate.run("native_interceptor_off", native_interceptor, exe, native)
    gate.run("native_client_policy", client_policy, exe, native, source, paths["candidate_core"],
             paths["native_core"], paths["rustc"])
    gate.run("native_frozen_prefix", frozen_prefix, exe, native, source, paths["candidate_core"],
             paths["native_core"], paths["rustc"])
    gate.run("all_transforms", compare_core, source, paths["native_core"],
             paths["candidate_core"], paths["rustc"])
    gate.run("python_sse_policy_and_regular_cli", python_policy, exe, source)
    gate.run("sse_public_api", public_sse, paths["sse_contract"])
    gate.run("decoder", codec, paths["codec"], source)
    gate.run("lossless_cli", local, "verify_proxy_046.py", exe)
    gate.run("local_tls", local, "verify_wss.py", exe)
    lifecycle = gate.run("gemini_restart_and_file_behavior", gemini_restart_and_file, python,
                         exe, source, paths["gemini_extras"])
    differs = lifecycle and (lifecycle["zero_configuration"]["create_differences"]
                             or lifecycle["two_switch_arrays"]["matrix"]["unresolved"]
                             or not lifecycle["same_markers"]
                             or lifecycle["candidate_exact_text"] != lifecycle["reference_exact_text"])
    gate.add("gemini_inline_orchestration", "different" if differs else "unverified",
             scope="zero-config shapes and unsolicited retrieval; opt-in multipart, rounds and capacity")
    inventory = gate.run("python_export_contract", sdk_inventory, python)
    if inventory:
        full = inventory["fully_native"] == inventory["total"]
        gate.add("python_independent_implementation", "pass" if full else "different",
                 proven=inventory["fully_native"], required=inventory["total"])
        if inventory["delegated"]:
            gate.add("python_delegated_types", "reference_only", names=inventory["delegated"])
    else:
        gate.add("python_independent_implementation", "unverified", reason="no complete inventory")
    gate.run("python_bridge", sdk_loopback, python, exe, source, example=paths["sdk_example"])
    # These are independent obligations. Replace a row with an actual
    # contract check when it becomes available. A passing mock never
    # authorizes real credentials, provider access or a release.
    for key, scope in {
        "provider_accounts": "Live OpenAI, GitHub and provider entitlements; no interactive sign-in",
        "cloud_dispatch": "Live AWS/Vertex and Gemini dispatch, binary protocols, capacity and profile resolution",
        "external_integrations": "Editor installation, SDK/CLI integrations and packaging",
    }.items():
        gate.add(key, "unverified", scope=scope)
    return gate.emit()


if __name__ == "__main__":
    sys.exit(main())
