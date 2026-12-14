"""Offline public SDK codec checks. Run native and pinned reference separately."""
from __future__ import annotations

import argparse
import hashlib
import inspect
import json
import os
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

FIXTURE = "0605811eeb3e36438feb816002300158c1adbb4a723d6d9c7163d25230fc0ba7"
PREFIX = b'{"format":"headroom.csv-schema/0.46.0:1","rows":'


def check(ok):
    if not ok:
        raise AssertionError("codec check failed")


def expect(error, fn, *args, **kwargs):
    try:
        fn(*args, **kwargs)
    except error:
        return
    raise AssertionError("missing codec error")


def same(a, b):
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        return list(a) == list(b) and all(same(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    if isinstance(a, float):
        return repr(a) == repr(b)
    return a == b


def public(decode, cases):
    check(str(inspect.signature(decode)) == "(text: 'str') -> 'list[dict[str, Any]] | None'")
    arrays = rejected = exact = 0
    for case in cases:
        actual = decode(text=case["render"])
        if case["expected"] is None:
            check(actual is None)
            rejected += 1
        else:
            check(same(actual, json.loads(case["expected"])))
            arrays += 1
        if case.get("lossless") and case["input"] is not None:
            check(same(actual, json.loads(case["input"])))
            exact += 1
    check((arrays, rejected, exact) == (109, 84, 43))

    for raw in (None, b"[]", "", "plain prose", "[]", "\ud800", "[1]{a:int}\n1",
                "[２]{a:int}\n1\n2\n", "[1]{a:int}\r\n1\r\n"):
        check(decode(raw) is None)
    for marker in ("<<ccr:", "__dropped:", "_ccr_dropped", "Retrieve more: hash="):
        check(decode("[1]{k:string}\n" + marker + "\n") is None)
    check(decode("[0]{a:int}\n") == [])
    raw = "[1]{z:float,a:int,b:float}\n1e+400,18446744073709551616,-0.0\n"
    expected = [{"z": float("inf"), "a": 18446744073709551616, "b": -0.0}]
    first = decode(raw)
    check(same(first, expected))
    first[0].clear()
    check(same(decode(json.dumps(raw)), expected))
    check(same(decode(raw), expected))
    return arrays, rejected, exact


def protocol(codec):
    empty = PREFIX + b"[]}\n"
    check(codec._rows(empty) == [])
    check(codec._rows(PREFIX + b"null}\n") is None)
    for bad in (b"", empty[:-1], empty + empty, empty + b"\n", empty.replace(b":1", b":2"),
                PREFIX + b"true}\n", PREFIX + b"[0]}\n", PREFIX + b"[{}],\"rows\":[]}\n",
                PREFIX + b'[{"a":1,"a":2}]}\n', PREFIX + b'[{"v":NaN}]}\n',
                PREFIX + b'[{"v":"\xff"}]}\n', PREFIX + b'[{"v":"\\ud800"}]}\n'):
        expect(codec.CodecTransport, codec._rows, bad)
    start, end = PREFIX + b'[{"v":"', b'"}]}\n'
    n = 4 * 1024 * 1024 - len(start) - len(end)
    check(len(codec._rows(start + b"x" * n + end)[0]["v"]) == n)
    expect(codec.CodecTransport, codec._rows, start + b"x" * (n + 1) + end)

    # Small anonymous pipe peers: no fault-injection executable, files or network.
    def exchange(status, stdout, stderr=b"", seconds=1):
        with ExitStack() as stack:
            def pipe(data):
                r, w = os.pipe()
                reader = stack.enter_context(os.fdopen(r, "rb", buffering=0))
                with os.fdopen(w, "wb", buffering=0) as writer:
                    writer.write(data)
                return reader

            child = SimpleNamespace(stdin=pipe(b""), stdout=pipe(stdout), stderr=pipe(stderr),
                                    wait=lambda timeout: status)
            return codec._exchange(child, b"", time.monotonic() + seconds)

    check(exchange(0, empty) == [])
    expect(codec.CodecLimit, exchange, 3, b"")
    expect(codec.CodecTransport, exchange, 3, empty)
    expect(codec.CodecTransport, exchange, 1, empty)
    expect(codec.CodecTransport, exchange, 0, empty, b"diagnostic")
    expect(codec.CodecTransport, exchange, 0, empty, b"", -1)


def native(args, cases):
    import headroom_codec as codec

    check("headroom" not in sys.modules)
    protocol(codec)
    with patch.object(codec.subprocess, "Popen", side_effect=AssertionError("unexpected exec")):
        for path in ("headroom", "/proc/self/exe", "/no/such/headroom", "/tmp"):
            expect(codec.CodecUnavailable, codec.bind_cli, executable=path, sha256=args.sha256)
        for flag in (0, os.ST_RDONLY | os.ST_NOEXEC):
            with patch.object(codec.os, "fstatvfs", return_value=SimpleNamespace(f_flag=flag)):
                expect(codec.CodecUnavailable, codec.bind_cli, executable=args.candidate, sha256=args.sha256)
        with patch.object(codec.os, "readlink", side_effect=OSError):
            expect(codec.CodecUnavailable, codec.bind_cli, executable=args.candidate, sha256=args.sha256)
        wrong = ("0" if args.sha256[:1] != "0" else "1") + args.sha256[1:]
        expect(codec.CodecUnavailable, codec.bind_cli, executable=args.candidate, sha256=wrong)

    sdk = codec.bind_cli(executable=args.candidate, sha256=args.sha256)
    measured = public(sdk.expand_compacted, cases)
    header = "[1]{v:string}\n"
    value = "x" * (65536 - len(header) - 1)
    check(sdk.expand_compacted(header + value + "\n") == [{"v": value}])
    with patch.object(codec.subprocess, "Popen", side_effect=AssertionError("unexpected exec")):
        expect(codec.CodecLimit, sdk.expand_compacted, header + value + "x\n")
        expect(codec.CodecLimit, sdk.expand_compacted, "界" * 21846)
        swapped = codec._Codec(sdk.path, sdk.pin, ())
        expect(codec.CodecUnavailable, swapped.expand_compacted, "")
    # A legitimate 18 KiB legend render whose JSON-escaped rows exceed 4 MiB.
    legend = json.dumps(["\x01" * 500, "x" * 12000])
    large = "[1600]{v:string} __dict:1\n@v=" + legend + "\n" + "0\n" * 1600
    expect(codec.CodecLimit, sdk.expand_compacted, large)
    check("headroom" not in sys.modules)
    if getattr(args, "factor", False):
        verify_factor(codec, sdk)
    return measured


# Projection of the sixteen synthetic FACTOR046 inputs: id, old JSON,
# exact render, strictly smaller replacement or None (meaning unchanged).
FACTOR_FIXTURE = "d6d02a79ba2a4f98400214f4f36d247452abb6100987ae2911fb52a68087a873"


def factor_cases():
    def pretty(data):
        return json.dumps(data, ensure_ascii=False, indent=2)

    cases = []
    for name, n in (("a10", 10), ("a11", 11), ("a19", 19), ("a20", 20),
                    ("quoted20", 20), ("quoted32", 32), ("cjk10", 10), ("cjk11", 11)):
        v = ("界" if name.startswith("cjk") else "x") * n
        raw = "[2]{k:string}\n" + (v + "\n") * 2
        factored = '[2]{k:string} __dict:1\n@k=["' + v + '"]\n0\n0\n'
        if name.startswith("quoted"):
            raw, factored = json.dumps(raw), json.dumps(factored)
        changed = name in ("a20", "quoted32", "cjk11")
        cases.append((name, pretty([dict(k=v)] * 2), raw, factored if changed else None))

    value = 'src/a,"repeat"\r\nmodule/main.py'
    header = "[3]{k:string,n:int,ok:bool,v:float}"
    fields = ["1,true,-0.0", "2,false,1.5", "3,true,2.5"]
    old = [dict(k=value, n=i, ok=i != 2, v=v) for i, v in enumerate((-0.0, 1.5, 2.5), 1)]
    cases.append(("quoted_cell", pretty(old),
                  header + "\n" + "".join('"' + value.replace('"', '""') + '",' + u + "\n" for u in fields),
                  header + " __dict:1\n@k=" + json.dumps([value]) + "\n" + "".join("0," + u + "\n" for u in fields)))
    v = "x" * 32
    cases.append(("nullable", pretty([dict(k=v), {}, dict(k=None), dict(k=""), dict(k="null")] + [dict(k=v)] * 3),
                  "[8]{k:string?}\n" + v + '\n\nnull\n""\n"null"\n' + (v + "\n") * 3,
                  '[8]{k:string?} __dict:1\n@k=["' + v + '","","null"]\n0\n\nnull\n1\n2\n0\n0\n0\n'))
    z, a, y, b = (c * 20 for c in "zayb")
    header = "[4]{z:string,a:string,step:int}"
    pairs = [(z, y), (a, y), (z, b), (a, b)]
    ordered = [dict(z=left, a=right, step=i) for i, (left, right) in enumerate(pairs)]
    cases.append(("order", pretty(ordered),
                  header + "\n" + "".join(f"{lft},{rgt},{i}\n" for i, (lft, rgt) in enumerate(pairs)),
                  header + f' __dict:2\n@z=["{z}","{a}"]\n@a=["{y}","{b}"]\n0,0,0\n1,0,1\n0,1,2\n1,1,3\n'))
    _, old, text, compact = cases[3]
    cases.extend([
        ("factored", old, compact, None),
        ("equals", pretty([{"k=part": v}] * 2), "[2]{k=part:string}\n" + (v + "\n") * 2, None),
        ("marker", old, text[:-1] + " __dropped:1\n", None),
        ("missing_lf", old, text[:-1], None),
        ("inflation", '[{"k":"x"}]', '[1]{k:string} __dict:1\n@k=["x"]\n0\n', None),
    ])
    raw = json.dumps(cases, ensure_ascii=False, separators=(",", ":")).encode()
    check(len(raw) == 4808 and hashlib.sha256(raw).hexdigest() == FACTOR_FIXTURE)
    return cases


def verify_factor(codec, sdk):
    factor = sdk.factor_if_smaller
    check(str(inspect.signature(factor)) == "(text: 'str') -> 'str'")
    cases = factor_cases()
    changed = valid = 0
    for i, (name, old, text, replacement) in enumerate(cases):
        result = factor(text=text)
        check(type(result) is str and result == (text if replacement is None else replacement))
        check(factor(result) == result)
        if result != text:
            changed |= 1 << i
            check(len(result.encode()) < len(text.encode()))
        before, after = sdk.expand_compacted(text), sdk.expand_compacted(result)
        if name in ("marker", "missing_lf"):
            check(before is None and after is None and text == result)
        else:
            check(same(before, json.loads(old)) and same(after, before))
            valid |= 1 << i
    check(len(cases) == 16 and changed == 0x07A8 and valid == 0x9FFF)

    for text in ("", "\x00" * 65536, 'not CSV\r\n', '<<ccr:broken>>', "[0]{k:string}\n"):
        check(factor(text) == text)
    with patch.object(codec.subprocess, "Popen", side_effect=AssertionError("unexpected exec")):
        expect(TypeError, factor, None)
        expect(UnicodeEncodeError, factor, "\ud800")
        expect(codec.CodecLimit, factor, "x" * 65537)
        expect(codec.CodecLimit, factor, "界" * 21846)
        swapped = codec._Codec(sdk.path, sdk.pin, ())
        expect(codec.CodecUnavailable, swapped.factor_if_smaller, "")

    prefix = b'{"format":"headroom.csv-schema.factor/0.46.0:1","render":'
    frame = prefix + b'"abc"}\n'
    check(codec._render(frame, b"abc") == "abc")
    for bad in (b"", frame[:-1], frame + frame, frame.replace(b":1", b":2"),
                PREFIX + b'[]}\n', prefix + b'null}\n', prefix + b'""}\n',
                prefix + b'"\\ud800"}\n', prefix + b'"\xff"}\n',
                prefix + b'"ab","render":"abc"}\n', prefix + b'"cab"}\n', prefix + b'"abcd"}\n'):
        expect(codec.CodecTransport, codec._render, bad, b"abc")
    check("headroom" not in sys.modules)
    print("factor", FACTOR_FIXTURE, f"cases={len(cases)} changed={changed:04x} valid={valid:04x}")


def main():
    check(sys.flags.isolated and sys.dont_write_bytecode)
    parser = argparse.ArgumentParser()
    parser.add_argument("cases", type=Path)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--reference", action="store_true")
    mode.add_argument("--candidate")
    parser.add_argument("--sha256")
    parser.add_argument("--factor", action="store_true", help="also test native byte savings")
    args = parser.parse_args()
    check(not args.factor or args.candidate)
    check(args.reference == (args.sha256 is None))
    with args.cases.open("rb") as source:
        sealed = source.read(498469)
    check(len(sealed) == 498468 and hashlib.sha256(sealed).hexdigest() == FIXTURE)
    cases = json.loads(sealed)
    check(len(cases) == len({c["name"] for c in cases}) == 193)
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    if args.reference:
        from headroom_reference import isolate_worker, verify_runtime

        with tempfile.TemporaryDirectory() as tmp:
            blocked = isolate_worker(tmp)
            check(verify_runtime() == 611)
            import headroom
            measured = public(headroom.expand_compacted, cases)
            check(not blocked)
    else:
        measured = native(args, cases)
    arrays, rejected, exact = measured
    print("reference" if args.reference else "native", FIXTURE,
          f"cases={len(cases)} arrays={arrays} null={rejected} exact={exact}")


if __name__ == "__main__":
    try:
        main()
    except Exception:
        raise SystemExit("codec verification failed") from None
