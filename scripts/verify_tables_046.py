"""Offline loopback comparison for the port's narrow tables-046 mode.

Use local binaries you built from the supplied trees. Success means the
data-preserving table subset matched, including protected counterexamples;
it does not mean all native live_zone behavior is implemented.
"""
import argparse
from contextlib import contextmanager
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import threading
import time

BASE = runpy.run_path(str(Path(__file__).with_name("compat_046.py")))
HOST, CONTROL, check = BASE["HOST"], BASE["CONTROL"], BASE["check"]
CHAT = "/v1/chat/completions"
RESPONSES = "/v1/responses"
MESSAGES = "/v1/messages"


def compact(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":"))


class Capture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.connection.settimeout(5)
        n = int(self.headers.get("Content-Length", 0))
        check(0 < n <= 2 ** 20, "bad fixture length")
        body = self.rfile.read(n)
        check(len(body) == n, "incomplete fixture")
        check("x-headroom-proxy-token" not in self.headers, "listener token escaped")
        self.server.seen.append((self.path, body))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", "11")
        self.end_headers()
        self.wfile.write(b'{"ok":true}')


@contextmanager
def listener(binary, server, reference, mode):
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    with tempfile.TemporaryDirectory() as home:
        args = [binary]
        if reference:
            args.extend(["--enable-bedrock-native", "false", "--enable-vertex-native", "false"])
        else:
            args.append("native-proxy")
        args.extend(["--listen", f"{HOST}:{port}", "--upstream",
                     f"http://{HOST}:{server.server_port}/only",
                     "--max-body-bytes", "2MiB", "--compression-max-body-bytes", "1MiB",
                     "--graceful-shutdown-timeout", "1s"])
        if mode:
            args.extend(["--compression", "--compression-mode", mode])
        env = BASE["environment"](home)
        env.update(HEADROOM_PROXY_TOKEN="listener-example", HEADROOM_PROXY_STATS="false")
        with subprocess.Popen(args, cwd=home, env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL) as proc:
            try:
                for _ in range(300):
                    check(proc.poll() is None, "listener exited early")
                    try:
                        with socket.create_connection((HOST, port), timeout=0.2):
                            break
                    except OSError:
                        time.sleep(0.05)
                else:
                    raise TimeoutError("listener startup timed out")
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


def send(server, port, path, wire, headers):
    client = http.client.HTTPConnection(HOST, port, timeout=30)
    try:
        server.seen.clear()
        client.request("POST", path, wire,
                       {**CONTROL, "Content-Type": "application/json", **headers})
        result = client.getresponse()
        check(result.status == 200 and result.read() == b'{"ok":true}', "response changed")
        check(len(server.seen) == 1 and server.seen[0][0] == "/only" + path,
              "expected exactly one post to the fixed prefix")
        return server.seen[0][1]
    finally:
        client.close()


def rows(n):
    # Shape from af9f752, crates/headroom-proxy/tests/integration_chat_completions.rs.
    return [dict(id=i, kind="row", value=f"repeat-{i % 5}", status="ok") for i in range(n)]


def chat(text):
    return dict(model="gpt-4o", messages=[
        dict(role="user", content="summarize the rows below"),
        dict(role="assistant", content="fetching"),
        dict(role="tool", tool_call_id="t1", content=text),
    ])


def response(n):
    return dict(model="gpt-4o", input=[dict(type="function_call_output",
                                            call_id="call1", output=compact(rows(n)))])


def message(n, model="gpt-4o", **fields):
    tool = dict(type="tool_result", tool_use_id="t1", content=compact(rows(n)), **fields)
    return dict(model=model, max_tokens=100, messages=[dict(role="user", content=[tool])])


def cases():
    text = compact(rows(1500))
    body = chat(text)
    yield "chat", CHAT, body, {}
    yield "customer-key", CHAT, dict(body, prompt_cache_key="customer"), {}
    yield "payg", CHAT, body, {"Authorization": "Bearer sk-test"}
    yield "oauth", CHAT, body, {"Authorization": "Bearer a.b.c"}
    yield "client", CHAT, body, {"User-Agent": "codex-cli/1"}
    yield "parallel", CHAT, dict(body, n=3), {}
    tiny = dict(role="tool", tool_call_id="t2", content="tiny")
    yield "history", CHAT, dict(body, messages=body["messages"] + [tiny]), {}
    yield "prompt", CHAT, dict(model="gpt-4o", messages=[dict(role="user", content=text)]), {}
    yield "response", RESPONSES, response(1500), {}
    yield "message", MESSAGES, message(1500), {}
    yield "frozen", MESSAGES, message(1500, cache_control={"type": "ephemeral"}), {}
    log = "".join(f"2024-01-01 12:00:01 INFO worker #3: record {i} complete, run {i % 5}\n"
                  for i in range(250))
    yield "log", CHAT, chat(log), {}
    for n in (2, 10, 15, 20, 25, 50, 100, 200, 500):
        yield f"plain{n}", CHAT, chat(compact(rows(n))), {}
        yield f"pretty{n}", CHAT, chat(json.dumps(rows(n), indent=2)), {}
        obj = {"doc": [f"string {i}" for i in range(n)], "field": True}
        yield f"object{n}", CHAT, chat(json.dumps(obj, indent=2)), {}
    yield "claude", MESSAGES, message(75, model="claude-3-5-sonnet-20241022"), {}
    for n in (10, 75):
        yield f"response{n}", RESPONSES, response(n), {}
    for n in (5, 6, 7, 8, 9, 11, 33, 65, 1000):
        yield f"boundary{n}", CHAT, chat(compact(rows(n))), {}
    for n in (17, 152, 592):
        records = [{"sample_id": i + 1, "times": -i, "label": f"日本語{i % 3}",
                    "path": f'record {i}: #one, "sample"'} for i in range(n)]
        yield f"unicode{n}", CHAT, chat(compact(records)), {}
    yield "bypass", CHAT, dict(chat(compact(rows(75))), model="different"), {
        "x-headroom-bypass": "true"}


def negatives():
    text = compact(rows(75))
    for key, value in [("x-signature", "value"), ("x-headroom-bypass", "true"),
                       ("content-digest", "value"), ("authorization", "Bearer unknown"),
                       ("cookie", "synthetic=1"), ("x-amz-date", "empty"),
                       ("content-type", "text/plain")]:
        yield CHAT, chat(text), {key: value}
    yield CHAT + "?signature=x", chat(text), {}
    yield CHAT, chat(compact([dict(row, extra={"x": 1}) for row in rows(75)])), {}
    yield CHAT, chat(text[:-3]), {}
    yield CHAT, chat(text.replace('{"id":0', '{"id":100,"id":0')), {}
    yield CHAT, chat("Some text:\n" + text), {}
    yield CHAT, dict(chat(text), model="different"), {}
    yield CHAT, dict(chat(text), n=2), {}
    yield CHAT, dict(chat(text), custom="1"), {}
    yield CHAT, chat(compact([dict(row, line="a\nb") for row in rows(75)])), {}
    yield CHAT, chat(compact(rows(2100))), {}
    yield CHAT, chat(text.replace("repeat-1", "<<ccr:foo,log,12>>")), {}


def field(path, body):
    if path == MESSAGES:
        return body["messages"][0]["content"][0]["content"]
    if path == RESPONSES:
        return body["input"][0]["output"]
    return body["messages"][-1]["content"]


def verify(server, candidate, official):
    tests = list(cases())
    controls = list(negatives())
    observations = {}
    for label, binary, reference, mode in [
        ("reference", official, True, "live_zone"), ("metadata", official, True, "off"),
        ("default", candidate, False, None), ("off", candidate, False, "off"),
        ("tables", candidate, False, "tables-046"),
    ]:
        with listener(binary, server, reference, mode) as port:
            observations[label] = {name: send(server, port, path, compact(obj).encode(), headers)
                                   for name, path, obj, headers in tests}
            if label == "tables":
                for path, obj, headers in controls:
                    signed = send(server, port, path, compact(obj).encode(), headers)
                    check(field(path, json.loads(signed)) == field(path, obj), "unsafe edit")
    changed, live_diff, off_diff = [], [], []
    for name, path, obj, _ in tests:
        original = compact(obj).encode()
        edited = observations["tables"][name]
        check(observations["default"][name] == original, "default changed: " + name)
        if observations["off"][name] != observations["metadata"][name]:
            off_diff.append(name)
        if edited != observations["reference"][name]:
            live_diff.append(name)
        if edited != observations["off"][name]:
            changed.append(name)
            check(edited == observations["reference"][name], "mutated different bytes: " + name)
            check(field(path, json.loads(edited)) != field(path, obj), "wrong field: " + name)
        if name == "bypass":
            check(edited == original, "bypass did not protect original bytes")
    check(set(live_diff) == {"prompt", "log", "bypass"}, "unexpected profile differences")
    check(off_diff == ["bypass"], "unexpected metadata differences")
    check(len(changed) == 33 and {"chat", "message", "response", "response10", "claude"}
          .issubset(changed), "table path not exercised")
    return {"cases": len(tests), "changed_exact": len(changed), "protected": len(controls),
            "default_exact": len(tests), "live_zone_exact": len(tests) - len(live_diff),
            "live_zone_differences": live_diff, "off_differences": off_diff,
            "full_live_zone": False}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("candidate", "native-proxy", "upstream"):
        parser.add_argument("--" + arg, required=True, type=Path)
    args = parser.parse_args()
    BASE["source_check"](args.upstream.absolute())
    with ThreadingHTTPServer((HOST, 0), Capture) as server:
        server.seen = []
        worker = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        try:
            result = verify(server, args.candidate.absolute(), args.native_proxy.absolute())
            print(json.dumps(result, sort_keys=True))
        finally:
            server.shutdown()
            worker.join(timeout=3)


if __name__ == "__main__":
    main()
