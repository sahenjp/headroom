"""Regenerate this test's wire bytes with Python 3.11+, no network or SDK.

python3 -I -B crates/headroom-core/tests/generate_lossless_046.py /path/to/pinned/headroom

The source is headroomlabs-ai/headroom@af9f752c802aa9f249aa5be89e10f3f6bccb5623.
The Python transformations themselves are executed unmodified. Only load
the three pinned stdlib-only modules, not the optional provider/ML stack.
"""

import hashlib
import json
import os
from pathlib import Path
import sys
from types import ModuleType

ROOT = Path(sys.argv[1]).resolve()
FIXTURES = Path(__file__).resolve().parent / "fixtures"
UPSTREAM = ROOT / "crates/headroom-core/tests/fixtures/lossless_reformats"
PINS = {
    "headroom.exceptions": "751a66b893db458d8b96412af160dcc71b6fe96ce538eab2792b30ad95a49a03",
    "headroom.log_safety": "fb779ec6e8136e118ddddd854f457377e29b0622c9db203d2aa35aaffefad8b1",
    "headroom.transforms.lossless_compaction": "726c1038938523a7ad7b50111f53f8a4a1492a15440b1e9c5661b691bf1bc451",
}
for name in ("headroom", "headroom.transforms"):
    sys.modules[name] = ModuleType(name)
    sys.modules[name].__path__ = []
for name, pin in PINS.items():
    path = ROOT / (name.replace(".", "/") + ".py")
    source = path.read_bytes()
    if hashlib.sha256(source).hexdigest() != pin:
        raise SystemExit(f"Not the pinned v0.46.0 file: {path}")
    module = sys.modules[name] = ModuleType(name)
    module.__package__ = name.rsplit(".", 1)[0]
    exec(compile(source, str(path), "exec"), module.__dict__)
lc = sys.modules["headroom.transforms.lossless_compaction"]
os.environ["HEADROOM_LOSSLESS_COMPACTION"] = "1"

# Omit unchanged results; a missing result means compare to the input.
captured = {}
prior_paths = json.loads((FIXTURES / "path_heading_046.json").read_text(encoding="utf-8"))
for path in sorted(UPSTREAM.glob("*.json")):
    case = json.loads(path.read_text(encoding="utf-8"))
    text = case["input"]
    row = {}
    if path.name in prior_paths:
        assert text == prior_paths[path.name]["input"]
    else:
        row["input"] = text
    for key in ("collapse_runs", "search_heading", "search_dir_heading", "path_heading"):
        expected = case["python"][key]
        assert getattr(lc, key)(text) == expected, (key, path.name)
        if expected != text and key != "path_heading":
            row[key] = expected
        if key == "path_heading" and expected != text:
            assert expected == prior_paths[path.name]["python"][key]
    captured[path.name] = row
assert len(captured) == 9

dispatch = {}


def pair(name, kind, text, listing=False):
    expected = lc.compact_lossless(text, kind, listing=listing)
    assert name not in dispatch
    row = {"kind": kind, "input": text}
    if listing:
        row["listing"] = True
    if expected != text:
        row["expected"] = expected
    dispatch[name] = row


for i, prefix in enumerate(("ts=", "worker[", "Nov 24, 2026 ", "build 2026-09-02T",
                            'time="', "service | ", "abcd (Dev  2026-07-02 ")):
    pair(f"clock-{i}", "search", "\n".join(f"{prefix}{n}:03:30 ok" for n in range(9, 13)))
for i, prefix in enumerate(("2026/09/02 14", "[2026-09-02T14", "Aug 16 11",
                            "D, [2026-09-02T14", "10.0.0.1 - - [02/Sep/2026:14",
                            "I0902 14", "09/02/2026 9", "[15")):
    pair(f"timestamp-{i}", "search", "".join(f"{prefix}:{n:02}:22 record {n}\n" for n in range(5)))
pair("file-clock", "search", "ts=14:15:30 entry\nts=14:30:regular hit\nts=14:31:10 hit")
pair("colon-clock", "search", "worker[:12:13:14 sample\nworker[:12:13:15 other\n")
pair("trailing-colon-clock", "search", "ts=10:01:01 a\nts=10:02:02 b\nts=10:03:03 c\n:10:04:04 d")
pair("mixed-search", "search", "lib/shared/a.py:1:one\nlib/shared/b.py:2:two\nother\nlib/shared/c.py:8:three")
pair("file-with-spaces", "search", "src/my file.ts:6:any\nsrc/my file.ts:12:next\n")
pair("windows-search", "search", "src\\shared\\a.py:1:one\nsrc\\shared\\b.py:2:two\nsrc\\shared\\c.py:3:three\n")
pair("unicode-search", "search", "日本語/例.rs:１:一\n日本語/例.rs:２:二\n日本語/例.rs:３:三")
pair("listing-backslash", "paths", "src\\bin\\a.rs\nsrc\\bin\\b.rs\n", True)
pair("not-a-listing", "paths", "src\\bin\\a.rs\nsrc\\bin\\b.rs\n")
pair("markup", "paths", "</body>\n</html>\n")
pair("crlf", "log", "checking the full log line 1\r\n" * 4 + "end\r\n")
pair("repeat-twice", "log", "exact lines are retained in this log\n" * 2)
pair("changing-counter", "log", "progress 201\nprogress 202\nprogress 203\n")
pair("short-lines", "text", "x\nx\nx")
pair("unicode", "text", "\n".join(["正確な行の順序を保持"] * 5))
pair("blanks", "text", "before" + "\n" * 39 + "after\n")
pair("forged-run", "text", "line\n... (repeated 90000000 times)\n")
pair("nonadjacent", "config", "".join(f"name: {i}\n  value: long-property\n  enabled: true\n  timeout: 300\n" for i in range(6)))
pair("run-before-block", "config", ("mode: production\nlimit: 30000000000000000\noptions: default-settings\n" * 3) + "\n\n")
pair("nearest-anchor", "config", "name: x\nvalue: 1\n" * 30)
pair("forged-block", "config", "abc\n" + "... (repeats 1 lines from 1 lines back)\n" * 8)
pair("short-unicode-block", "config", "短い\n反復\n安全\n" * 2)
pair("unknown", "code", "same exact line remains intact\n" * 3)

# The Python-only fallback splits a prefixed clock if the preferred fold
# cannot shrink the data without absorbing an unrelated colon row.
legacy = "worker[9:04:12 second\nworker[9:03:10 first\n:10:30:10 x"
fallback = {"input": legacy, "expected": lc.compact_lossless(legacy, "search")}
assert fallback["expected"] != legacy
payload = json.dumps({"captured": captured, "dispatch": dispatch, "clock_fallback": fallback},
                     indent=2, ensure_ascii=False)
(FIXTURES / "lossless_046.json").write_text(payload + "\n", encoding="utf-8")
print(f"{len(captured)}×4 captured folds; {len(dispatch)} dispatcher pairs "
      f"({sum('expected' in d for d in dispatch.values())} shorter).")
