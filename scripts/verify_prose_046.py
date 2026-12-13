"""Loopback-only v0.46.0 prose checks, with no model or external worker.

Use trusted builds from the supplied trees and the same rustc for both
rlibs. Library selection, ordinary proxy + local CCR and fixed-origin
native proxy are separate contracts. This does not replace the strict
53-case comparator or claim dictionary-based CJK parity.
"""

import argparse
from collections import Counter
import contextlib
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import sqlite3
import tempfile
import threading

HERE = Path(__file__).resolve().parent
ARCHIVE = runpy.run_path(str(HERE / "verify_tool_text_046.py"))
NATIVE = ARCHIVE["TOOLS"]
WORKER = runpy.run_path(str(HERE.parent / "adapters/text-crusher-046/verify_proxy.py"))
WIRE, CHECK = WORKER["WIRE"], WORKER["CHECK"]
PROBE = CHECK["PROBE"]
CHAT, MESSAGES, RESPONSES = (NATIVE[k] for k in ("CHAT", "MESSAGES", "RESPONSES"))
NON_CJK = ("english/", "technical/", "repeated/")


@contextlib.contextmanager
def loopback(handler):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        server.seen = []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join(timeout=5)


def additional():
    # Decimal points, email, whitespace, case mapping, repeated terms,
    # salt-free duplicates, full-width query on a non-CJK document.
    phrases = [
        "Check queue.check v3.14 with report_7 now.", "OK!", "OK!",
        "New record in RÉSUMÉ at 12.35 for staff@example.test!",
        "Café №147 in a second district", "ΟΣ ΟΣ ΑΒΓ.", "Warning: FIXME!",
        "Place 550E8400-E29B-41D4-A716-000000000003 before the next task.",
        "A distinct record in the second district.", "Hello?   End!",
        "Русский язык для заметки номер ٣٤٥٦.", "🧭 🛫", "...",
    ]
    for n in (5, 6, 13, 29):
        for i, query in enumerate(("", "queue report_7 report_7", "東京 ＡＰＩ", "٣٤٥٦")):
            for ratio in (None, 0, 0.2, 0.5, 0.95, 1.7):
                content = ("  ", "\r\n", "\n", " ")[i].join(
                    phrases[j % len(phrases)] for j in range(n))
                yield f"extra/{n}/{i}/{ratio}", {
                    "content": content, "target_ratio": ratio, "context": query,
                }


def library(reference, candidate, fixtures):
    def compare(label, payload, family, capture=None):
        expected = PROBE["invoke"](reference, "text_crusher", payload)[0]
        if capture is not None:
            assert expected == capture, f"release capture drift: {label}"
        actual = PROBE["invoke"](candidate, "text_crusher", payload)[0]
        bad = PROBE["mismatch"](expected, actual)
        stats[family]["total"] += 1
        stats[family]["body"] += "compressed" not in bad
        stats[family]["fields"] += not bad
        if capture is not None and bad:
            print(f"{label}: differing fields {', '.join(bad)}")
        if bad and family in ("non-CJK", "extra"):
            failures.append(f"{label}: {', '.join(bad)}")
        if capture is not None and "compressed" in bad:
            failures.append(f"{label}: captured body")
        if label.startswith(NON_CJK) and label.endswith(("/31/0.5", "/48/0.5")):
            samples[label] = (payload, expected["compressed"])

    stats = {k: Counter() for k in ("non-CJK", "extra", "CJK diagnostics")}
    failures, samples = [], {}
    for label, case in fixtures.items():
        group = "CJK diagnostics" if label.startswith("unicode_") else "non-CJK"
        compare(label, case["input"], group, case["output"])
    for label, data in CHECK["generated"]():
        group = "non-CJK" if label.startswith(NON_CJK) else "CJK diagnostics"
        compare(label, data, group)
    for label, data in additional():
        compare(label, data, "extra")
    for (group, counts), total in zip(stats.items(), (197, 96, 321), strict=True):
        assert counts["total"] == total
        print(f"{group}: {counts['body']}/{total} bodies, {counts['fields']}/{total} all fields")
    assert len(samples) == 6
    assert not failures, f"{len(failures)} prose mismatches; first: {failures[:3]}"
    return samples


def native(reference, candidate, plain, oracle):
    # Check the actual CLI separately: on these plain tools live_zone
    # without a cached neural model is not the TextCrusher library API.
    row = "The sun rises and falls. Daily reports reflect changes in climate and sports. "
    texts = [plain, *((row * (n // len(row) + 1))[:n] for n in (5119, 5120, 5121)),
             "\n".join([plain] * 3)]
    cases = [(path, text, NATIVE["compact"](ARCHIVE["envelope"](path, text)).encode())
             for path in (CHAT, MESSAGES, RESPONSES) for text in texts]
    results = {}
    with loopback(NATIVE["Capture"]) as server:
        for label, exe, official, mode in [
            ("live", reference, True, "live_zone"), ("metadata", reference, True, "off"),
            ("off", candidate, False, "off"), ("default", candidate, False, None),
        ]:
            with NATIVE["listener"](exe, server, official, mode) as port:
                results[label] = []
                for path, text, raw in cases:
                    got = NATIVE["send"](server, port, path, raw, {})
                    assert ARCHIVE["field"](path, json.loads(got)) == text, (label, path, len(text))
                    results[label].append(got)
    assert results["live"] == results["metadata"] == results["off"]
    assert results["default"] == [raw for _, _, raw in cases]
    changed = sum(PROBE["invoke"](oracle, "text_crusher",
                  dict(context="", target_ratio=0.5, content=s))[0]["compressed"] != s for s in texts)
    assert changed == len(texts)
    print("Native: 15/15 complete wires match live_zone, upstream off and port off; "
          "15/15 port defaults byte-exact. 5/5 library inputs shortened; no tool text cut by native.")


def verify_saved(port, db, original, selected):
    assert selected != original
    key = hashlib.sha256(original.encode()).hexdigest()[:24]
    lines = original.count("\n") + 1
    pointer = (f"\n[{len(original.split())} words compressed to {len(selected.split())} "
               f"(from {lines} source {'line' if lines == 1 else 'lines'}). "
               f"Original content preserved. Retrieve more: hash={key}]")
    retrieved = json.loads(WIRE["post"](port, "/v1/retrieve", key.encode()))
    assert retrieved["found"] and retrieved["original_content"] == original
    with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as store:
        row, = store.execute("SELECT entry_json FROM ccr_entries WHERE hash=?", (key,)).fetchone()
        saved = json.loads(row)
        assert saved["compression_strategy"] == "text_crusher"
        assert saved["compressed_content"] == selected
        assert saved["retrieval_count"] == 1, "internal verification counted as retrieval"
    return selected + pointer


def ordinary(binary, samples):
    chat, anthropic, post = WORKER["chat"], WORKER["anthropic"], WIRE["post"]
    plain = samples["pinned"][0]["content"]
    with loopback(WIRE["Echo"]) as server:
        endpoint = f"http://127.0.0.1:{server.server_port}"
        with WIRE["proxy"](binary, endpoint, {}) as (port, db):
            payload = chat(plain)
            for key, value in [("is_error", True), ("is_error", "false"),
                               ("error", {"message": "incomplete"}), ("status", "failed")]:
                denied, failed, nested = anthropic(plain), chat(plain), anthropic(plain)
                denied["messages"][1]["content"][0][key] = value
                failed["messages"][1][key] = value
                nested["messages"][1]["content"][0]["content"][0][key] = value
                for path, item in [(MESSAGES, denied), (CHAT, failed), (MESSAGES, nested)]:
                    WORKER["passthrough"](port, path, item)
            for label, data in [
                ("recent", dict(messages=payload["messages"][:-1])), ("read", chat(plain, name="Read")),
                ("error", chat("Error: " + plain)), ("marked", chat("<<ccr:123456789abc>> " + plain)),
                ("oversized query", chat(plain, "x" * 1025)),
                ("marked query", chat(plain, "<<ccr:123456789abc>>")),
                ("object", chat(json.dumps({"result": plain}))),
                ("embedded", chat(plain + ' {"id": 123}')),
                ("tag", chat(plain + " <hidden>opaque</hidden>")),
                ("malformed", chat(plain + ' {"id": 123')),
            ]:
                raw = json.dumps(data, indent=1).encode()
                assert post(port, CHAT, raw) == raw, f"protected input changed: {label}"
            WORKER["passthrough"](port, CHAT, payload, {"X-Headroom-Bypass": "1"})
            oversized = (plain * 53)[:128 * 1024 + 1]
            assert len(oversized.encode()) == 128 * 1024 + 1
            for req in [{**payload, "mode": "lossless"}, chat(oversized)]:
                small = json.loads(post(port, "/v1/compress", req))
                assert not small["transforms"] and req["messages"] == small["messages"]
            assert WIRE["local_status"](port, "/v1/retrieve/stats")["entries"] == 0
            for label, (data, selected) in samples.items():
                original, query = data["content"], data["context"]
                for path, build in [(CHAT, chat), (MESSAGES, anthropic)]:
                    observed = json.loads(post(port, path, build(original, query)))
                    expected = verify_saved(port, db, original, selected)
                    assert observed == build(expected, query), (label, path)
        with WIRE["proxy"](binary, endpoint, {}, "--stateless") as (port, _):
            WORKER["passthrough"](port, CHAT, chat(plain))
    print(f"Ordinary: {len(samples)} oracle selections x 2 HTTP paths + exact SQLite/CCR "
          "recovery; recent/error/record/bypass/oversize/lossless/stateless guards passed.")


def main():
    if not __debug__:
        raise RuntimeError("verification requires assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("upstream", "reference-rlib", "candidate-core", "candidate", "native-proxy"):
        parser.add_argument("--" + name, required=True, type=Path)
    args = parser.parse_args()
    source = args.upstream.resolve(strict=True)
    NATIVE["BASE"]["source_check"](source)
    fixtures = dict(CHECK["verify_source"](source))
    pinned = fixtures["plain_prose_no_query_197195471bb9"]
    candidate = args.candidate.resolve(strict=True)
    official = args.native_proxy.resolve(strict=True)
    print("native upstream SHA256", CHECK["digest"](official))
    print("port CLI SHA256", CHECK["digest"](candidate))
    with tempfile.TemporaryDirectory() as tmp:
        reference, port = Path(tmp) / "reference", Path(tmp) / "port"
        PROBE["compile_probe"](args.reference_rlib, reference, True)
        PROBE["compile_probe"](args.candidate_core, port, False)
        native(official, candidate, pinned["input"]["content"], reference)
        samples = library(reference, port, fixtures)
        samples["pinned"] = pinned["input"], pinned["output"]["compressed"]
        ordinary(candidate, samples)


if __name__ == "__main__":
    main()
