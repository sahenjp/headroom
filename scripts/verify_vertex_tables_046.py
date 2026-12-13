"""Local reversible Vertex table checks against the v0.46.0 static-token runner.

Use only trusted local builds. No ADC, credential file, public host or model
download is needed. The pinned checkout supplies the independent Python decoder.
"""
import argparse
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import threading

V = runpy.run_path(str(Path(__file__).with_name("verify_vertex_046.py")))
BASE, check, request = V["BASE"], V["check"], V["request"]
HOST, RAW, STREAM = V["HOST"], V["RAW"], V["STREAM"]
LIMIT = 192 * 1024


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def rows(n):
    return [dict(id=i, kind="row", value=f"repeat-{i % 5}", status="ok") for i in range(n)]


def envelope(text, pair=False, prompt=None, **fields):
    output = dict(type="tool_result", tool_use_id="t1", content=text, **fields)
    messages = [dict(role="user", content=[output])]
    if pair:
        call = dict(type="tool_use", id="t1", name="lookup", input={})
        messages.insert(0, dict(role="assistant", content=[call]))
        if prompt is not None:
            messages.insert(0, dict(role="user", content=prompt))
    return dict(anthropic_version="vertex-2023-10-16", max_tokens=128, messages=messages)


def cases():
    # Wire matches must include real edits, not just pass-throughs.
    for n in (2, 9, 10, 16, 50, 65, 100, 500, 1500, 2048):
        yield f"rows-{n}", RAW, compact(envelope(compact(rows(n)))).encode()
    text = compact(rows(65))
    for path, alt in [(RAW, "json"), (STREAM, "sse")]:
        obj = envelope(text, pair=True, prompt="table-private-046")
        obj["stream"] = path == STREAM
        yield "paired", path, compact(obj).encode()
        data = json.dumps(obj, ensure_ascii=False, indent=2).encode()
        data = data.replace(b"vertex-2023", b"v\\u0065rtex-2023")
        yield "spaced", path + "?alt=" + alt, data
        model = path.replace("20240620", "20241022")
        labels = [dict(i=i, signed=-i, label=f'日本語{i % 3}, "sample"') for i in range(75)]
        yield "unicode", model, compact(envelope(compact(labels), pair=True)).encode()
        frozen = envelope(text, cache_control={"type": "ephemeral"})
        yield "frozen", path, compact(frozen).encode()
        yield "signed", path, V["RICH"]


def send(port, server, path, data, *, oracle=False, extra=None):
    server.seen.clear()
    headers = dict(V["HEADERS"])
    if oracle:
        headers["Authorization"] = "Bearer ignored.synthetic"
    headers.update(extra or {})
    code, reply, wire = request(port, path, "POST", data, headers)
    expected = V["SSE"] if ":streamRawPredict" in path else V["RESPONSE"]
    check(code == 200 and wire == expected, "wrong response status or bytes")
    check(len(server.seen) == 1 and reply.get("X-Request-Id") == "request-046",
          "dispatch count or ID differs")
    body = server.seen[0][1]
    check(server.seen == [(path, body, True, "application/json", "request-046", True)],
          "scope, header isolation or authentication changed")
    return body


def recover(original, edited, expand):
    before = json.loads(original)["messages"][-1]["content"][0]["content"]
    dense = json.loads(edited)["messages"][-1]["content"][0]["content"]
    recovered = expand(dense)
    check(recovered is not None and compact(recovered) == before,
          "upstream decoder could not recover exact tool output")
    field = compact(dense).encode()
    check(edited.count(field) == 1 and len(edited) < len(original)
          and edited.replace(field, compact(compact(recovered)).encode(), 1) == original,
          "edited other bytes or failed to shrink")


def protected():
    text = compact(rows(65))
    plain = compact(envelope(text)).encode()
    for name in ("X-Headroom-Bypass", "X-Headroom-No-Store", "Content-Digest", "X-Signature",
                 "Cookie", "Signature-Input", "X-Amz-Date", "Cache-Control", "X-Private"):
        yield RAW, plain, {name: "true"}
    yield RAW.replace("20240620", "20300101"), plain, {}
    yield RAW, plain.replace(b"vertex-2023", b"unknown-2023"), {}
    yield STREAM, compact(dict(envelope(text), stream=False)).encode(), {}
    yield RAW, compact(dict(envelope(text), tools=[])).encode(), {}
    yield RAW, compact(envelope(text, is_error=True)).encode(), {}
    yield STREAM, compact(envelope(text, pair=True, prompt=text)).encode(), {}
    call = compact(envelope(text, pair=True)).encode()
    yield RAW, call.replace(b'"id":"t1"', b'"id":"t2"'), {}
    yield RAW, call.replace(b"lookup", b"mcp_headroom_retrieve"), {}
    for value in (json.dumps(rows(65), indent=2), compact(list(range(280))),
                  compact([dict(row, nested={}) for row in rows(65)]),
                  text.replace('{"id":0', '{"id":7,"id":0'),
                  text.replace("repeat-1", "<<ccr:fixture>>"),
                  "[INFO] synthetic line\n" * 50):
        yield STREAM, compact(envelope(value)).encode(), {}


def startup(exe):
    common = [exe, "native-proxy", "--listen", HOST + ":0", "--upstream", "http://" + HOST + ":1",
              "--vertex-caller-project", V["PROJECT"], "--vertex-region", V["REGION"]]
    fixture = ["--vertex-loopback-fixture"]
    tables = ["--compression", "--compression-mode", "tables-046"]
    token = "listener-example"
    cases = [(None, fixture + tables), ("short", fixture + tables),
             (token, tables), (token, fixture + tables[1:]),
             (token, fixture + tables + ["--no-rewrite-host"]),
             (token, fixture + ["--compression"]),
             (token, fixture + tables + ["--tool-text-archive", "never-create"])]
    for key, args in cases:
        with tempfile.TemporaryDirectory() as home:
            env = BASE["environment"](home)
            if key is not None:
                env["HEADROOM_PROXY_TOKEN"] = key
            p = subprocess.run(common + args, cwd=home, env=env, capture_output=True, timeout=6)
            check(p.returncode in (1, 2) and not (Path(home) / "never-create").exists(),
                  "unsafe table fixture started or created an archive")
    return len(cases)


def verify(server, oracle, candidate, expand):
    tests = list(cases())
    controls = list(protected())
    with V["launch"](oracle, "oracle", server, tables=True) as port:
        reference = [send(port, server, path, data, oracle=True) for _, path, data in tests]
    with V["launch"](candidate, "candidate", server, wide=True) as port:
        for _, path, data in tests:
            check(send(port, server, path, data) == data, "default profile changed")
    changed = 0
    with V["launch"](candidate, "candidate", server, tables=True) as port:
        for (name, path, data), expected in zip(tests, reference):
            edited = send(port, server, path, data)
            check(edited == expected, "native table mismatch: " + name)
            if edited != data:
                recover(data, edited, expand)
                changed += 1
            else:
                check(name in ("rows-2", "rows-9", "signed", "frozen"), "missing edit: " + name)
        for path, data, headers in controls:
            check(send(port, server, path, data, extra=headers) == data, "unsafe table rewrite")
        # Two different sessions reuse the same tool ID. Each wire must
        # remain independently recoverable, without an archive or lookup.
        pairs = []
        for label in ("one", "two"):
            source = compact(envelope(compact([dict(i=i, tag=label) for i in range(64)]))).encode()
            result = send(port, server, STREAM, source, extra={"X-Headroom-Session-Id": label})
            pairs.append((source, result))
        check(pairs[0][1] != pairs[1][1], "cross-session reuse")
        for source, result in reversed(pairs):
            recover(source, result, expand)
        server.seen.clear()
        for headers, data, status in [
            ({"Authorization": "Bearer not-a-fixture"}, V["BODY"], 401),
            ({"X-Headroom-Proxy-Token": "wrong"}, V["BODY"], 401),
            ({}, V["BODY"] + b" " * LIMIT, 413),
            ({}, b'{"anthropic_version":"v","anthropic_version":"v"}', 400),
        ]:
            code, _, _ = request(port, RAW, "POST", data, {**V["HEADERS"], **headers})
            check(code == status and not server.seen, "admission changed")
        status, _, stats = request(port, "/stats")
        check(status == 200 and b"table-private-046" not in stats, "live statistics leak")
    check(changed == 14, "unexpected edit count")
    return dict(wire_exact=len(tests), default_untouched=len(tests), recovered=changed,
                protected=len(controls), isolated_recoveries=len(pairs), denied=4,
                startup_guards=startup(candidate))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("checkout", "oracle", "candidate"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    checkout = args.checkout.resolve(strict=True)
    check(BASE["source_tree"](checkout) == (BASE["TREE"], 2973), "unrecognized upstream")
    expand = runpy.run_path(str(checkout / "headroom/transforms/compaction_codec.py"))["expand_compacted"]
    oracle, candidate = args.oracle.resolve(strict=True), args.candidate.resolve(strict=True)
    with ThreadingHTTPServer((HOST, 0), V["Capture"]) as server:
        server.body_limit = LIMIT
        server.seen, server.reply, server.sse = [], 200, V["SSE"]
        worker = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        worker.start()
        try:
            results = verify(server, oracle, candidate, expand)
        finally:
            server.shutdown()
            worker.join(timeout=3)
    results.update(release=BASE["RELEASE"], full_live_zone=False, adc_or_live_vertex_verified=False,
                   sha256={"oracle": BASE["sha256"](oracle), "candidate": BASE["sha256"](candidate)})
    print(json.dumps(results, sort_keys=True))


if __name__ == "__main__":
    main()
