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
    return measured


def main():
    check(sys.flags.isolated and sys.dont_write_bytecode)
    parser = argparse.ArgumentParser()
    parser.add_argument("cases", type=Path)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--reference", action="store_true")
    mode.add_argument("--candidate")
    parser.add_argument("--sha256")
    args = parser.parse_args()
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
