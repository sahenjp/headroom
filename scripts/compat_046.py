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
        if path in EVENTS:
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
def listener(exe, server, profile, *extra, disabled=None):
    native = profile == "reference"
    with socket.socket() as reservation:
        reservation.bind((HOST, 0))
        port = reservation.getsockname()[1]
    with tempfile.TemporaryDirectory() as home:
        env = environment(home)
        env.update(HEADROOM_PROXY_TOKEN="listener-example")
        if disabled is not None:
            env["HEADROOM_DISABLE_FEATURES"] = disabled
        url = f"http://{HOST}:{server.server_port}"
        if profile == "regular":
            args = [exe, "proxy", "--host", HOST, "--port", str(port), "--stateless",
                    "--openai-api-url", url, "--anthropic-api-url", url]
        else:
            args = [exe] if native else [exe, "native-proxy"]
            args.extend(["--listen", f"{HOST}:{port}", "--upstream", url + "/fixed",
                         "--upstream-timeout", "8s", "--upstream-connect-timeout", "3s",
                         "--max-body-bytes", "16KiB", "--graceful-shutdown-timeout", "1s"])
            if native:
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


def sdk_loopback(python, candidate):
    _, err = command([python, "-E", "-s", "-B", ROOT / "adapters/python-compat/verify.py",
                      candidate, "--reference"], timeout=300)
    result = re.search(r"Ran (\d+) tests?", err)
    check(result and int(result.group(1)) >= 29 and re.search(r"^OK$", err, re.M),
          "SDK loopback tests absent, skipped or incomplete")
    return {"tests": int(result.group(1)), "scope": "offline adapter including reference worker"}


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
    parser.add_argument("--codec", type=Path, help="port verify_046 example executable")
    parser.add_argument("--sse-contract", type=Path, help="port sse_contract_046 test executable")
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
    gate.run("native_http_sse", compare, exe, native)
    gate.run("native_opaque_responses", compare, exe, native,
             "--enable-responses-streaming", "false", observed=False)
    gate.run("native_force_off", compare, exe, native,
             "--enable-responses-streaming", "true", disabled=" OPENAI-Responses-Streaming; ", observed=False)
    gate.run("fixed_origin_guards", safety, exe)
    gate.run("python_sse_policy_and_regular_cli", python_policy, exe, source)
    gate.run("sse_public_api", public_sse, paths["sse_contract"])
    gate.run("decoder", codec, paths["codec"], source)
    gate.run("lossless_cli", local, "verify_proxy_046.py", exe)
    gate.run("local_tls", local, "verify_wss.py", exe)
    inventory = gate.run("python_export_contract", sdk_inventory, python)
    if inventory:
        full = inventory["fully_native"] == inventory["total"]
        gate.add("python_independent_implementation", "pass" if full else "different",
                 proven=inventory["fully_native"], required=inventory["total"])
        if inventory["delegated"]:
            gate.add("python_delegated_types", "reference_only", names=inventory["delegated"])
    else:
        gate.add("python_independent_implementation", "unverified", reason="no complete inventory")
    gate.run("python_bridge", sdk_loopback, python, exe)
    # These are independent obligations. Replace a row with an actual
    # contract check when it becomes available. A passing mock never
    # authorizes real credentials, provider access or a release.
    for key, scope in {
        "provider_accounts": "Live OpenAI, GitHub and provider entitlements; no interactive sign-in",
        "cloud_dispatch": "Live AWS/Vertex dispatch, binary protocols and profile resolution",
        "gemini_persistence": "File batches, restart recovery and full Python orchestration",
        "native_rollout": "Full registry, channels, compression, metrics, flags and TLS policy",
        "all_transforms": "Every encoder, model, prompt and token accounting mode",
        "external_integrations": "Editor installation, SDK/CLI integrations and packaging",
    }.items():
        gate.add(key, "unverified", scope=scope)
    return gate.emit()


if __name__ == "__main__":
    sys.exit(main())
