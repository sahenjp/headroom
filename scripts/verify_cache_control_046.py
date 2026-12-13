"""Compare v0.46.0 frozen prefixes, CLI settings and bounded diagnostics.

Use trusted local binaries built from the supplied sources. All HTTP probes
use synthetic loopback listeners. The comparison is not full live_zone parity.
"""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
BASE = runpy.run_path(str(HERE / "compat_046.py"))
check, HOST, CONTROL = (BASE[k] for k in ("check", "HOST", "CONTROL"))
MESSAGES = "/v1/messages"
FLAG = "--cache-control-auto-frozen"
ENV = "HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN"
CORE = "headroom_core::cache_control"
PROXY = "headroom_proxy::compression::anthropic"
RULE = "anthropic_prompt_caching_guide_2_19"
HEADERS = {**CONTROL, "Content-Type": "application/json",
           "Authorization": "Bearer sk-ant-oat-cache-fixture"}


def vectors(compiler, core):
    # Cargo may have built more than one serde_json feature set. Select by
    # rustc type compatibility with the supplied crate, not by filename order.
    core = core.resolve(strict=True)
    check(core.name == "libheadroom_core.rlib" and core.parent.name in ("debug", "release"),
          "expected a top-level Rust headroom-core archive")
    root = core.parent
    dirs = [p for p in [root / "deps", *sorted((root / "build").glob("*/*/out"))] if p.is_dir()]
    with tempfile.TemporaryDirectory() as tmp:
        exe = Path(tmp) / "frozen"
        env = BASE["environment"](tmp)
        cmd = [compiler, "--edition=2021", HERE / "cache_control_vectors_046.rs",
               "--extern", f"headroom_core={core}"]
        for folder in dirs:
            cmd.extend(["-L", f"dependency={folder}"])
        for library in sorted(p for folder in dirs for p in folder.glob("libserde_json-*.rlib")):
            trial = [*cmd, "--extern", f"serde_json={library}"]
            result = subprocess.run([*trial, "--emit=metadata", "-o", exe.with_suffix(".rmeta")],
                                    capture_output=True, timeout=60, env=env, cwd=tmp)
            if result.returncode == 0:
                subprocess.run([*trial, "-o", exe], check=True, timeout=180, env=env, cwd=tmp)
                return subprocess.check_output([exe], timeout=60, env=env, cwd=tmp)
    raise ValueError("no compatible serde_json: use a matching Rust compiler and Cargo target")


def compare_vectors(compiler, native, candidate):
    rustc = compiler.resolve(strict=True)
    oracle = vectors(rustc, native)
    actual = vectors(rustc, candidate)
    counts = Counter(oracle.decode("ascii"))
    check(counts == {"0": 2500, "1": 1500, "2": 2400, "3": 3840, "4": 6144},
          "unexpected numeric oracle distribution")
    check(actual == oracle, "frozen boundary differs")
    return {"exact": len(actual), "counts": counts, "sha256": hashlib.sha256(actual).hexdigest()}


def body(*contents, **extras):
    return dict(model="claude-3-5-sonnet-20241022", max_tokens=16,
                messages=[dict(role="assistant" if i % 2 else "user", content=value)
                          for i, value in enumerate(contents)], **extras)


def marked(*ttls):
    return [dict(type="text", text="fixture-private-text", cache_control=(
        {"type": "ephemeral"} if ttl is None else {"type": "ephemeral", "ttl": ttl}
    )) for ttl in ttls]


def tools(*ttls):
    return [dict(name=f"fixture{i}", cache_control=b["cache_control"],
                 input_schema={"type": "object", "properties": {}})
            for i, b in enumerate(marked(*ttls))]


def cases():
    # (body, exclusive frozen prefix, ordered warning regions).
    yield body("tail"), 0, []
    yield body("a", "b", "c", marked("1h")), 4, []
    yield body(marked("1h"), marked(None), "still live"), 2, []
    yield body(marked("5m"), "skip", marked("1h", "1h")), 3, ["messages"]
    yield body(marked("fixture-private-ttl", "1h")), 1, []
    yield body(marked(False, "1h")), 1, ["messages"]
    yield body([{"type": "text", "text": "x", "cache_control": None}], "tail"), 1, []
    yield body([{"type": "text", "text": "x", "input": {"cache_control": {}}}]), 0, []
    yield body("tail", system=marked(None, "1h")), 0, ["system"]
    yield body("tail", tools=tools("5m", "1h", "1h")), 0, ["tools"]
    yield body(marked("5m"), system=marked("1h"), tools=tools("1h", "5m")), 1, []
    yield (body(marked(None), marked("1h"), system=marked(None, "1h"), tools=tools(None, "1h")),
           2, ["messages", "system", "tools"])


def diagnostics(logs, reference):
    # Only compare finite fields: no timestamps, request IDs, raw TTLs
    # or per-marker details. Those are intentionally absent from the port.
    if not reference:
        for token in (b"fixture-private", b"sk-ant-oat-cache-fixture", b"listener-example"):
            check(token not in logs, "sensitive fixture reached logs")
    events = []
    for line in logs.splitlines():
        try:
            record = json.loads(line)
        except (ValueError, UnicodeError):
            continue
        fields = record.get("fields", {})
        if "cache_control_auto_frozen" in fields:
            check(record.get("level") == "DEBUG" and record.get("target") == PROXY,
                  "wrong auto-frozen log scope")
            events.append(("floor", fields["cache_control_auto_frozen"],
                           fields.get("frozen_count"), fields["message"]))
        elif fields.get("rule") == RULE:
            check(record.get("level") == "WARN" and record.get("target") == CORE,
                  "wrong TTL warning scope")
            events.append(("warning", fields["field"], fields["message"]))
    return events


def run(command, reference, samples, *, cli=None, env=None, level="debug", mode="active",
        read_events=diagnostics):
    with BASE["peer"]() as mock, tempfile.TemporaryDirectory() as home:
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            port = sock.getsockname()[1]
        settings = BASE["environment"](home)
        settings.update(HEADROOM_PROXY_TOKEN="listener-example", HEADROOM_PROXY_STATS="false")
        if env is not None:
            settings[ENV] = env
        args = [*command, "--listen", f"{HOST}:{port}", "--upstream", f"http://{HOST}:{mock.server_port}",
                "--enable-bedrock-native", "false", "--enable-vertex-native", "false",
                "--log-level", level, "--graceful-shutdown-timeout", "1s"]
        if cli is not None:
            args.extend([FLAG, cli])
        if mode != "default":
            profile = ("live_zone" if reference else "tables-046") if mode == "active" else mode
            args.extend(["--compression", "--compression-mode", profile])
        archive = Path(home) / "archive"
        if mode == "tool-text-046":
            args.extend(["--tool-text-archive", archive])
        with tempfile.TemporaryFile() as out, subprocess.Popen(
                args, env=settings, cwd=home, stdout=out, stderr=out) as child:
            try:
                for _ in range(400):
                    check(child.poll() is None, "listener failed to start")
                    try:
                        if BASE["request"](port, "/healthz")[0] == 200:
                            break
                    except ConnectionRefusedError:
                        pass
                    time.sleep(0.025)
                else:
                    raise TimeoutError("listener startup")
                wire = []
                for path, raw, headers in samples:
                    code, _, reply = BASE["request"](port, path, "POST", raw, {**HEADERS, **headers})
                    check(code == 200 and reply == BASE["EVENTS"][path.partition("?")[0]],
                          "fixed upstream response changed")
                    check(len(mock.observed) == len(wire) + 1 and mock.observed[-1][1] == path,
                          "unexpected upstream request")
                    check("x-headroom-proxy-token" not in mock.observed[-1][2], "token forwarded")
                    wire.append(mock.observed[-1][-1])
            finally:
                child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                    raise
            if mode == "tool-text-046":
                check(archive.is_dir() and not any(archive.iterdir()), "marked output was archived")
            out.seek(0)
            return wire, read_events(out.read(), reference)


def expected(examples, enabled, debug, warnings):
    events = []
    for _, count, fields in examples:
        if enabled and warnings:
            events.extend(("warning", field) for field in fields)
        if debug:
            events.append(("floor", "enabled", count) if enabled else ("floor", "disabled", None))
    return events


def matrix(candidate, native):
    examples = list(cases())
    samples = [(MESSAGES, json.dumps(data).encode(), {}) for data, *_ in examples]
    inputs = [raw for _, raw, _ in samples]
    bodies = floors = warnings = 0
    for args, enabled, debug, warn in [
        ({}, True, True, True),
        (dict(env="disabled"), False, True, False),
        (dict(env="disabled", cli="enabled"), True, True, True),
        (dict(env="enabled", cli="disabled"), False, True, False),
        (dict(level="info"), True, False, True),
        (dict(level="error"), True, False, False),
        (dict(level=f"error,{PROXY}=debug"), True, True, False),
        (dict(mode="off"), True, False, False),
        (dict(mode="default"), True, False, False),
    ]:
        reference, observed = run(native, True, samples, **args)
        actual, events = run(candidate, False, samples, **args)
        check(reference == inputs == actual, f"unexpected wire mutation: {args}")
        check([row[:-1] for row in observed] == expected(examples, enabled, debug, warn),
              f"unexpected reference events: {args}")
        check(events == observed, f"diagnostic mismatch: {args}")
        bodies += len(actual)
        floors += sum(row[0] == "floor" for row in events)
        warnings += sum(row[0] == "warning" for row in events)
    return {"body_pairs": bodies, "floor_events": floors, "ttl_warnings": warnings}


def guards(command):
    raw = json.dumps(body(marked(None, "1h"))).encode()
    samples = [(MESSAGES, raw, h) for h in [
        {"content-digest": "protected"}, {"x-headroom-bypass": "true"},
        {"x-signature": "protected"}, {"Authorization": "Bearer opaque"},
        {"Content-Type": "text/plain"},
    ]]
    samples.extend([(MESSAGES + "?signature=fixture", raw, {}),
                    (MESSAGES, raw.replace(b'"messages":', b'"messages":[],"messages":'), {})])
    actual, events = run(command, False, samples)
    check(not events and actual == [data for _, data, _ in samples], "protected request inspected")
    return len(samples)


def transforms(candidate, native):
    # Do not hide the disabled-policy differences inside an aggregate pass.
    table = runpy.run_path(str(HERE / "verify_tables_046.py"))
    compact = table["compact"]
    rows = compact(table["rows"](75))
    log = "".join(f"2024-01-01 12:00:01 INFO worker #3: record {i} complete, run {i % 5}\n"
                  for i in range(250))

    def tool(text, frozen):
        output = dict(type="tool_result", tool_use_id="a", content=text)
        if frozen:
            output["cache_control"] = {"type": "ephemeral"}
        return MESSAGES, compact(body([output])).encode(), {}

    samples = [tool(rows, False), tool(rows, True), tool(log, True)]
    result = {}
    for setting in ("enabled", "disabled"):
        oracle, events = run(native, True, samples, cli=setting)
        actual, table_events = run(candidate, False, samples[:2], cli=setting)
        archived, log_events = run(candidate, False, samples[2:], mode="tool-text-046", cli=setting)
        actual.extend(archived)
        check(table_events + log_events == events and len(events) == len(samples),
              "wrong protected-output diagnostics")
        check(actual[0] == oracle[0] != samples[0][1], "eligible live table not compressed")
        check(all(actual[i] == samples[i][1] for i in (1, 2)), "marked output edited")
        diff = [label for label, a, b in zip(("plain", "marked_table", "marked_log"), actual, oracle)
                if a != b]
        check(diff == ([] if setting == "enabled" else ["marked_table", "marked_log"]),
              "unexpected reference behavior on marked output")
        result[setting] = {"exact": len(samples) - len(diff), "differences": diff}
    return result


def invalid(command):
    with tempfile.TemporaryDirectory() as home:
        settings = BASE["environment"](home)
        args = [*command, "--listen", f"{HOST}:0", "--upstream", f"http://{HOST}:9"]
        for extra, fields in [([FLAG, "true"], {}), ([FLAG, "unknown"], {}), ([], {ENV: "no"})]:
            result = subprocess.run([*args, *extra], cwd=home, env={**settings, **fields},
                                    capture_output=True, timeout=8)
            check(result.returncode == 2, "unknown setting accepted")
    return 3


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("candidate", "native-proxy", "upstream"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--standalone", action="store_true", help="candidate is the fixed executable")
    for name in ("rustc", "native-core", "candidate-core"):
        parser.add_argument("--" + name, type=Path)
    args = parser.parse_args()
    inputs = [args.rustc, args.native_core, args.candidate_core]
    if any(inputs) and not all(inputs):
        parser.error("supply --rustc, --native-core and --candidate-core together")
    BASE["source_check"](args.upstream.resolve(strict=True))
    candidate = [args.candidate.resolve(strict=True)] + ([] if args.standalone else ["native-proxy"])
    native = [args.native_proxy.resolve(strict=True)]
    result = matrix(candidate, native)
    result.update(invalid_configs=invalid(candidate) + invalid(native), protected=guards(candidate),
                  transforms=transforms(candidate, native), full_live_zone=False, account_checks=False)
    if all(inputs):
        result["rust"] = compare_vectors(*inputs)
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
