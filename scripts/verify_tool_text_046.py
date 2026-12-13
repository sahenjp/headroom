"""Synthetic, loopback-only comparison with the pinned af9f752 native proxy.

Tests a narrow archived-tool subset, not full live_zone parity. No provider
accounts, keys, downloads, non-loopback destinations or user files.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
import http.client
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import runpy
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
TOOLS = runpy.run_path(str(HERE / "verify_tables_046.py"))
HOST, CHAT, MESSAGES, RESPONSES = [TOOLS[k] for k in ("HOST", "CHAT", "MESSAGES", "RESPONSES")]
check, send, field, compact = [TOOLS[k] for k in ("check", "send", "field", "compact")]
CONTROL = TOOLS["CONTROL"]
RESTORE = HERE / "restore_tool_text_046.py"
RESTORER = runpy.run_path(str(RESTORE))["restore"]


def log(n, level="INFO", alerts=None, tag="", stamp="2024-01-01 12:00:01 ", lf=True):
    alerts = alerts or {}
    return "\n".join(f"{stamp}{alerts.get(i, level)} worker #3: record {i} complete, "
                     f"run {i % 5}{tag}" for i in range(n)) + ("\n" if lf else "")


def diff(name, left=6, inside=0, right=4, changes=32, index=False, lf=True):
    context = lambda n: [f" context {name} {i} " + "reference " * 12 for i in range(n)]
    body = context(left)
    for i in range(changes):
        if i == 16:
            body.extend(context(inside))
        body += [f"-previous value {i}", f"+current value {i}"]
    body.extend(context(right))
    count = left + inside + right + changes
    header = [f"diff --git a/{name} b/{name}"]
    if index:
        header.append("index 1234abc..deaf001 100644")
    header += [f"--- a/{name}", f"+++ b/{name}", f"@@ -10,{count} +10,{count} @@ section"]
    return "\n".join(header + body) + ("\n" if lf else "")


def examples():
    yield "plain", log(250)
    yield "debug", log(52, "DEBUG")
    yield "trace", log(59, "TRACE", stamp="")
    yield "case", log(79, "Info", stamp="")
    yield "error", log(110, alerts={55: "ERROR"})
    yield "fail", log(110, alerts={55: "FAILED"})
    yield "warning", log(70, alerts={12: "WARNING"})
    yield "first", log(74, alerts={0: "ERROR"})
    yield "last", log(82, alerts={81: "FAIL"})
    yield "near", log(99, alerts={11: "ERROR", 12: "WARN", 14: "Failed"})
    yield "no-lf", log(62, lf=False)
    yield "utf8", log(66, alerts={1: "ERROR"}, tag=" 入力確認🙂")
    yield "escaped", log(77, alerts={25: "error"}, tag=r' a\b "text"')
    yield "fractional", log(90, alerts={20: "Warn"}, stamp="2024-01-01 12:00:01.123Z ")
    yield "repeated-warn", "WARNING same sample warning\n" * 90
    yield "threshold", log(49)
    yield "large", log(1900, alerts={1456: "ERROR"})
    yield "diff", diff("alpha.rs")
    yield "diff-middle", diff("beta.rs", 2, 8, 3)
    yield "diff-index", diff("gamma.rs", index=True)
    yield "diff-no-lf", diff("delta.rs", 8, 0, 2, lf=False)
    yield "diff-unicode", diff("日本語.rs", 2, 10, 2)
    yield "diff-multi", diff("old.txt") + diff("new.txt")


def envelope(path, text):
    if path == CHAT:
        return TOOLS["chat"](text)
    if path == RESPONSES:
        return dict(model="gpt-4o", input=[dict(type="function_call_output",
                                                call_id="call1", output=text)])
    tool = dict(type="tool_result", tool_use_id="t1", content=text)
    return dict(model="claude-3-5-sonnet-20241022", max_tokens=100,
                messages=[dict(role="user", content=[tool])])


def cases():
    for name, text in examples():
        for path in (CHAT, RESPONSES, MESSAGES):
            yield name + path, path, envelope(path, text), {}
    for suffix, options, headers in [
        ("client-key", {"prompt_cache_key": "customer"}, {}),
        ("authorization", {}, {"Authorization": "Bearer sk-fixture-secret"}),
        ("subscription", {}, {"User-Agent": "codex-cli/1"}),
        ("api-key", {}, {"x-api-key": "synthetic-provider-key"}),
    ]:
        yield suffix, CHAT, dict(envelope(CHAT, log(250)), **options), headers


def inert():
    yield "iso-search-route", log(90, alerts={20: "Warn"}, stamp="2024-01-01T12:00:01.123Z ")
    yield "line-floor", log(48)
    yield "bytes-floor", "INFO hi\\n" * 60
    yield "short-diff", diff("short", changes=2)


def controls():
    text = log(351)
    for name, value in [("cache-control", "no-store"), ("x-headroom-no-store", "true"),
                        ("content-digest", "synthetic"), ("x-signature", "signed"),
                        ("authorization", "Bearer opaque"), ("content-type", "text/plain"),
                        ("cookie", "synthetic=1"), ("x-headroom-bypass", "true")]:
        yield CHAT, envelope(CHAT, text), {name: value}
    yield CHAT + "?signature=synthetic", envelope(CHAT, text), {}
    yield CHAT + "?custom=1", envelope(CHAT, text), {}
    for protected in [
        log(48), log(6), "INFO hi\n" * 60, log(4000),
        log(52) + "INFO <<ccr:abcdef012345>>", log(53) + "INFO hash=123456789abc",
        log(54) + "INFO Authorization: Bearer fictional",
        log(55) + "INFO password=do-not-retain",
        log(56) + "INFO " + "x" * 4097,
        log(57) + "\x00", log(58) + "commentary does not belong to a log",
        log(59) + '{"name": "bad"', log(60) + "INFO [251 lines omitted]",
        log(61, alerts={10: "ERROR", 40: "ERROR"}), log(62).replace("\n", "\r\n"),
        diff("bad") + "unrecognized suffix", diff("bad").replace(",42", ",99"),
        diff("bad").replace("@@ -10", "@@ -18446744073709551615"),
        diff("mode").replace("--- a/", "new file mode 100755\n--- a/"),
        diff("bad").replace("--- a/", "Binary files a/file and b/file differ\n--- a/"),
        diff("md5", 110), diff("small", changes=2),
    ]:
        yield CHAT, envelope(CHAT, protected), {}
    for changes in [{"n": 2}, {"model": "unknown"}, {"custom": "other"}, {"tools": []}]:
        yield CHAT, dict(envelope(CHAT, text), **changes), {}
    msg = envelope(MESSAGES, text)
    msg["messages"][0]["content"][0]["cache_control"] = {"type": "ephemeral"}
    yield MESSAGES, msg, {}
    yield RESPONSES, dict(envelope(RESPONSES, text), previous_response_id="id"), {}
    prompt = envelope(CHAT, text)
    prompt["messages"][0]["content"] = text
    yield CHAT, prompt, {}
    prompt = envelope(CHAT, text)
    prompt["messages"] = [dict(role="user", content=text)]
    yield CHAT, prompt, {}


def setup(candidate, server, home, port):
    archive = home / "archive"
    args = [candidate, "native-proxy", "--listen", f"{HOST}:{port}", "--upstream",
            f"http://{HOST}:{server.server_port}/only", "--graceful-shutdown-timeout", "1s",
            "--compression", "--compression-mode", "tool-text-046",
            "--tool-text-archive", archive]
    env = TOOLS["BASE"]["environment"](str(home))
    env["HEADROOM_PROXY_TOKEN"] = "listener-example"
    return args, env, archive


@contextmanager
def archived(candidate, server, home, disabled=""):
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    args, env, archive = setup(candidate, server, home, port)
    env["HEADROOM_LIVE_ZONE_DISABLE_ARMS"] = disabled
    with subprocess.Popen(args, env=env, cwd=home, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as proc:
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
            yield port, archive
        finally:
            if proc.poll() is None:
                proc.terminate()
            try:
                stdout, stderr = proc.communicate(timeout=6)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
            check(not any(s in stdout + stderr for s in (
                b"listener-example", b"worker #3", b"sk-fixture-secret",
                b"synthetic-provider-key", b"previous value")), "sensitive output")


def startup(candidate, server):
    tests = ["existing", "missing", "no-switch", "wrong-mode", "token", "short",
             "stateless", "relative", "symlink", "unsafe", "hostname"]
    for kind in tests:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            args, env, archive = setup(candidate, server, home, 0)
            if kind == "existing":
                archive.mkdir(mode=0o700)
            elif kind == "missing":
                args = args[:-2]
            elif kind == "no-switch":
                args.remove("--compression")
            elif kind == "wrong-mode":
                args[-3] = "off"
            elif kind == "token":
                env.pop("HEADROOM_PROXY_TOKEN")
            elif kind == "short":
                env["HEADROOM_PROXY_TOKEN"] = "weak"
            elif kind == "stateless":
                env["HEADROOM_STATELESS"] = "1"
            elif kind == "relative":
                args[-1] = "archive"
            elif kind == "symlink":
                archive.symlink_to(home, target_is_directory=True)
            elif kind == "unsafe":
                home.chmod(0o750)
            elif kind == "hostname":
                args[args.index("--upstream") + 1] = "http://localhost:8989"
            result = subprocess.run(args, env=env, cwd=home, capture_output=True, timeout=6)
            check(result.returncode != 0, "invalid setup accepted: " + kind)
            if kind not in ("existing", "symlink"):
                check(not archive.exists(), "invalid setup retained data")
    return len(tests)


def digest(data):
    return hashlib.sha256(data.encode()).hexdigest()


def restore(archive, pairs):
    check(stat.S_IMODE(archive.stat().st_mode) == 0o700, "archive not private")
    check(len(list(archive.iterdir())) == len(pairs), "unexpected retained records")
    for i, (preview, original) in enumerate(pairs.items()):
        item = archive / (digest(preview) + "." + digest(original) + ".txt")
        check(stat.S_IMODE(item.stat().st_mode) == 0o600, "original not private")
        check(item.read_bytes() == original.encode(), "archive contains extra data")
        output = archive.parent / f"out-{i}"
        RESTORER(archive, digest(preview), output)
        check(output.read_bytes() == original.encode(), "restoration mismatch")
        if i == 0:
            path = archive.parent / "preview"
            path.write_bytes(preview.encode())
            path.chmod(0o600)
            target = archive.parent / "restored"
            args = [sys.executable, RESTORE, "--archive", archive, "--preview", path,
                    "--output", target]

            def attempt(ok):
                p = subprocess.run(args, capture_output=True, timeout=5)
                check((p.returncode == 0) == ok and not p.stdout and b"worker" not in p.stderr,
                      "restore command failed or exposed original")

            attempt(True)
            check(target.read_bytes() == original.encode(), "restore CLI returned wrong record")
            attempt(False)
            args[-1] = target.with_name("other")
            item.chmod(0o640)
            attempt(False)
            item.chmod(0o600)
            alias = archive / (digest(preview) + "." + "0" * 64 + ".txt")
            alias.symlink_to(item)
            attempt(False)
            alias.unlink()


def post(port, data, headers):
    conn = http.client.HTTPConnection(HOST, port, timeout=20)
    try:
        conn.request("POST", CHAT, compact(data).encode(),
                     {"Content-Type": "application/json", **headers})
        response = conn.getresponse()
        response.read()
        return response.status
    finally:
        conn.close()


def simultaneous(candidate, server):
    with tempfile.TemporaryDirectory() as tmp, archived(candidate, server, Path(tmp)) as (port, archive):
        server.seen.clear()
        originals = {}
        payloads = []
        for i in range(4):
            text = log(280, tag=f" fixture-{i}")
            obj = envelope(CHAT, text)
            obj["messages"][-1]["tool_call_id"] = f"id{i}"
            originals[f"id{i}"] = text
            payloads.append(obj)
        start = threading.Barrier(len(payloads))

        def request(obj):
            start.wait(timeout=10)
            return post(port, obj, CONTROL)

        with ThreadPoolExecutor(max_workers=4) as pool:
            check(list(pool.map(request, payloads)) == [200] * 4, "concurrent request failed")
        check(len(server.seen) == 4, "simultaneous request lost")
        changes = []
        for _, wire in server.seen:
            tool = json.loads(wire)["messages"][-1]
            original = originals[tool["tool_call_id"]]
            if tool["content"] != original:
                changes.append((tool["content"], original))
        check(len(changes) == 1, "ambiguous preview served")
        restore(archive, dict(changes))


def verify(server, candidate, official):
    tests, negatives = list(cases()), list(controls())
    rejected = startup(candidate, server)
    with TOOLS["listener"](official, server, True, "live_zone") as port:
        native = {key: send(server, port, path, compact(obj).encode(), headers)
                  for key, path, obj, headers in tests}
        for name, text in inert():
            for route in (CHAT, RESPONSES, MESSAGES):
                raw = compact(envelope(route, text)).encode()
                native[name + route] = send(server, port, route, raw, {})
                check(field(route, json.loads(native[name + route])) == text,
                      "unexpected reference edit: " + name + route)
    with TOOLS["listener"](candidate, server, False, None) as port:
        for key, path, obj, headers in tests:
            original = compact(obj).encode()
            check(send(server, port, path, original, headers) == original, "default changed: " + key)
    with TOOLS["listener"](candidate, server, False, "off") as port:
        for key, path, obj, headers in tests:
            wire = send(server, port, path, compact(obj).encode(), headers)
            check(field(path, json.loads(wire)) == field(path, obj), "off changed tool: " + key)
    with tempfile.TemporaryDirectory() as tmp, archived(candidate, server, Path(tmp)) as (port, archive):
        server.seen.clear()
        check(post(port, envelope(CHAT, log(230)), {}) == 401, "listener token not required")
        check(not server.seen and not list(archive.iterdir()), "unauthorized request escaped")
        pairs = {}
        for key, path, obj, headers in tests:
            wire = send(server, port, path, compact(obj).encode(), headers)
            original = field(path, obj)
            preview = field(path, json.loads(wire))
            check(field(path, json.loads(native[key])) != original, "reference unmodified: " + key)
            check(wire == native[key], "wire mismatch: " + key)
            check(pairs.setdefault(preview, original) == original, "fixture collision: " + key)
        for name, text in inert():
            for route in (CHAT, RESPONSES, MESSAGES):
                raw = compact(envelope(route, text)).encode()
                check(send(server, port, route, raw, {}) == native[name + route],
                      "inert mismatch: " + name + route)
        for i, (path, obj, headers) in enumerate(negatives):
            wire = send(server, port, path, compact(obj).encode(), headers)
            check(field(path, json.loads(wire)) == field(path, obj), f"unsafe edit: {i}")
        collision = envelope(CHAT, log(250, tag=" other source"))
        wire = send(server, port, CHAT, compact(collision).encode(), {})
        check(field(CHAT, json.loads(wire)) == field(CHAT, collision), "wrong original reused")
        restore(archive, pairs)
        archive.chmod(0o750)
        io_case = envelope(CHAT, log(175))
        wire = send(server, port, CHAT, compact(io_case).encode(), {})
        check(field(CHAT, json.loads(wire)) == field(CHAT, io_case), "archive failure suppressed input")
        check(len(list(archive.iterdir())) == len(pairs), "archive failure retained data")
    for names in ("build,git_diff", " build_output, diff "):
        with tempfile.TemporaryDirectory() as tmp, archived(candidate, server, Path(tmp), names) as (port, archive):
            for obj in (envelope(CHAT, log(250)), envelope(CHAT, diff("alpha.rs"))):
                wire = send(server, port, CHAT, compact(obj).encode(), {})
                check(field(CHAT, json.loads(wire)) == field(CHAT, obj), "disabled arm active")
            check(not list(archive.iterdir()), "disabled arm persisted data")
    simultaneous(candidate, server)
    return {"changed_exact": len(tests), "inert_exact": len(native) - len(tests), "distinct_restored": len(pairs),
            "protected": len(negatives), "rejected_setups": rejected,
            "default_exact": len(tests), "off_original_slots": len(tests),
            "simultaneous_edits_of_four": 1, "full_live_zone": False}


def main():
    args = argparse.ArgumentParser(description=__doc__)
    for name in ("candidate", "native-proxy", "upstream"):
        args.add_argument("--" + name, type=Path, required=True)
    opts = args.parse_args()
    TOOLS["BASE"]["source_check"](opts.upstream.absolute())
    with ThreadingHTTPServer((HOST, 0), TOOLS["Capture"]) as server:
        server.seen = []
        worker = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        try:
            result = verify(server, opts.candidate.absolute(), opts.native_proxy.absolute())
            print(json.dumps(result, sort_keys=True))
        finally:
            server.shutdown()
            worker.join(timeout=3)


if __name__ == "__main__":
    main()
