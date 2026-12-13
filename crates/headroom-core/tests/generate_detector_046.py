"""Regenerate v0.46.0 detector and JSON-span verdicts with Python 3.11+, no network or SDK.

python3 -I -B crates/headroom-core/tests/generate_detector_046.py /path/to/pinned/headroom

The source is headroomlabs-ai/headroom@af9f752c802aa9f249aa5be89e10f3f6bccb5623.
The Python transformations themselves are executed unmodified. Only load
the five pinned stdlib-only modules, not the optional provider/ML stack.
"""

import hashlib
import json
from pathlib import Path
import sys
from types import ModuleType

ROOT = Path(sys.argv[1]).resolve()
FIXTURES = Path(__file__).resolve().parent / "fixtures"
UPSTREAM = ROOT / "tests/parity/fixtures/content_detector"
PINS = {
    "headroom.exceptions": "751a66b893db458d8b96412af160dcc71b6fe96ce538eab2792b30ad95a49a03",
    "headroom.log_safety": "fb779ec6e8136e118ddddd854f457377e29b0622c9db203d2aa35aaffefad8b1",
    "headroom.transforms.lossless_compaction": "726c1038938523a7ad7b50111f53f8a4a1492a15440b1e9c5661b691bf1bc451",
    "headroom.transforms.content_detector": "e8a589103c152c16a7e25b538324713c6a467db980fe2b98eda729e813744471",
    "headroom.transforms.recursive_json": "a668f52036029c2e9c7341eca923e1f23445407e84cf98fcc2ab5f70aeba8240",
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
detector = sys.modules["headroom.transforms.content_detector"]
recursive = sys.modules["headroom.transforms.recursive_json"]


def evaluate(text):
    result = detector.detect_content_type(text)
    return {
        "content_type": result.content_type.value,
        "confidence": result.confidence,
        "metadata": result.metadata,
    }


# The April captures predate lone-object and semicolon-table routing.
# Regenerate from the release, never from the Rust classifier.
cases = {}
stale = []
for path in sorted(UPSTREAM.glob("*.json")):
    case = json.loads(path.read_text(encoding="utf-8"))
    text = case["input"]
    source = {
        "transform": "content_detector",
        "input": text,
        "config": {},
        "fn": "headroom.transforms.content_detector.detect_content_type",
    }
    assert hashlib.sha256(json.dumps(source, sort_keys=True).encode()).hexdigest() == case["input_sha256"]
    if case["output"] != evaluate(text):
        stale.append(path.stem)
    cases["capture-" + path.stem] = text
assert len(cases) == 21 and stale == ["53400da2b7dd2428", "9fb76321d31ed64c"], stale

# Exercise priority conflicts and boundary values, not only positive matches.
records = json.dumps([{"id": 1}, {"id": 2}])
document = json.dumps({"domains": [{"name": "左"}, {"name": "右"}]}, ensure_ascii=False)
table = "| col | name |\n|:---|--:|\n| 1 | apple |"
hits = "src/app.py:10:def main():\nsrc/app.py:20:print('hello')\nREADME.md:5:usage\n"
code = "import os\nfrom pathlib import Path\n@cached\n"
cases.update({
    "blank": "\t  \r\n",
    "list-empty": "[]",
    "list-dictionaries": records,
    "list-scalar": "[1, 2, 3]",
    "list-mixed": '[{},2,{"x": 1}]',
    "object": document,
    "object-duplicate": '{"a": 1, "a": 2}',
    "object-spaces": " \n " + document + " \r\n",
    "join": '{"id":1} {"id":2} {"id":3}',
    "jsonl": '{"id":1}\n{"id":2}\r\n',
    "compact-join": '{"id":1}{"id":2}',
    "mixed-join": '{"id":1} "loose string"',
    "minority": '{"id":1} prose between {"id":2}',
    "prefix": "Exit code: 0\n" + document,
    "escape": '出力: {"data":[{"a":"} \\\\"},{"b":"\\\""}]} 終',
    "bulk-exact": "前後[1]",
    "bulk-under": "説明文[1]",
    "truncated": '[{"time":"2026-12-03 10:20:30","message":"error"},',
    "embedded": "Tool result: " + document + " and a list [1, 2, 3] done",
    "invalid-shell": "before {unquoted: " + records + ", extra: [1]} after",
    "dangling-shell": "before [dangling " + records + " after",
    "prose-braces": "prose with a [note] and {braces} but no JSON",
    "quoted-bracket": '"just a quoted sentence"',
    "nested-order": "前 [[],{}] 後 " + document + "!",
    "four-fifths": "test [{},{},{},{},2] done",
    "below-four-fifths": "test [{},{},{},2] done",
    "single-record": "test [{}] done",
    "scalar": "42",
    "diff-search": "diff --git a/app b/app\n" + hits,
    "diff-log": "diff --git a/app b/app\n+INFO hello\n-WARN old",
    "html-log": "<!DOCTYPE html><html><body>INFO</body></html>",
    "html-search": "<!DOCTYPE html><html>\n" + hits + "</html>",
    "sparse-html": "<html><title>too sparse</title></html>",
    "git-log": "On branch v1\nUntracked files:\n\told/INFO.md\n\tnew/ERROR.md",
    "grep-context": "a/b-1-line\na/b-2-hit",
    "grep-colon-dash": "a/b:1-line\na/b:2-hit",
    "grep-single": "src/app.py:42:def main():",
    "grep-equals": "key=value:1:text\nother=value:2:more",
    "ts-slash": "2026/10/11T01:05:01 hello\n2026/10/12T01:05:04 bye",
    "ts-clock": "13:08:10.001 sent\n13:08:10.002 received",
    "go-panic": "panic: boom\ngoroutine 1 [running]:\n\tmain.go:2 +0x20",
    "rust-panic": "thread 'main' panicked at\nstack backtrace:\n    1: call",
    "cmtrace": "<![LOG[message]LOG]!><time=\"12:00\" date=\"2026\">",
    "table": table,
    "table-loose": "name|value\n---|---\na|b",
    "table-prefix": "note\n" + table,
    "table-list": table + "\n- n | b",
    "table-suffix": table + "\nactual answer",
    "table-escaped": table + "\n| a\\|b | pear |",
    "table-tail": table + "\n\n" + table,
    "table-first": "a,b;c\nv,w;x\nk,m;l",
    "fixed": "PID    USER   DLL\n101    sam    lib\n102    sky    api\n103    one    app",
    "yaml": "environment:\n  name: test\n  zone: west\n  tags:\n    - quiet",
    "ini": "[service]\nname=server\nmode: fast",
    "toml-multiline": '[a]\ntext = """\n# not a comment\n"""\nx = "1"\ny = "2"\n',
    "toml": '[service]\nname="server"\nenabled=true',
    "markdown-frontmatter": "---\nname: foo\ntitle: bar\nkey: item\n---\n# Title\nSome text",
    "python": code + "class App:\n    pass\ndef main():\n    \"\"\"Run.\"\"\"",
    "python-tie": "import one\nimport two\nimport three",
    "go": "package main\nfunc x() {}\nfunc y() {}",
    "php": "<?php\nnamespace Demo;\nuse Models\\App;\nfunction app() {}",
    "rust": "fn main() {}\nstruct Item;\nimpl Item {}",
    "csharp": "using App;\nnamespace Demo;\npublic record A;",
    "java": "package com;\npublic class Foo\npublic class Bar",
    "typescript": "interface Item {}\ninterface Node {}\ntype User = string",
    "javascript": "const x=1;\nlet y=2;\nfunction f() {}",
    "code-two": "import os\ndef main():",
})
for footer in (1, 6, 7):
    cases[f"search-footer-{footer}"] = hits + "plain\n" * footer
for footer in (27, 28):
    cases[f"code-footer-{footer}"] = code + "plain\n" * footer
for delimiter in (",", "\t", "|", ";"):
    name = "tab" if delimiter == "\t" else delimiter
    for good in (7, 8, 9):
        cases[f"delimiter-{name}-{good}"] = ("foo" + delimiter + "bar\n") * good + "n\n" * (10 - good)

output = {}
for name, text in cases.items():
    spans, complete = recursive.scan_json_documents(text)
    assert complete
    # Convert Python code point indices to UTF-8 byte ranges for Rust.
    documents = [
        [len(text[:a].encode()), len(text[:b].encode()), recursive.carries_record_array(text[a:b])]
        for a, b in spans
    ]
    output[name] = {"input": text, "expected": evaluate(text), "documents": documents}
(FIXTURES / "detector_046.json").write_text(
    json.dumps(output, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
)
print(f"{len(output)} cases; historical capture updated from the v0.46.0 code: {stale}")
