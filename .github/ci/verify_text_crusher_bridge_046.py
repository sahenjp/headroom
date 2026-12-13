"""Offline, trial-only differential for a trusted prebuilt TextCrusher bridge.

Arguments: native bridge, projected bridge, native worker, projected worker,
compiler version and the existing headroom CLI. Only local proxy endpoints.
No package installation, reference build, provider request or external account.
"""
import contextlib
import hashlib
import json
from pathlib import Path
import runpy
import sqlite3
import struct
import subprocess
import sys


ADAPTER = Path("adapters/text-crusher-046")
REVISION = "af9f752c802aa9f249aa5be89e10f3f6bccb5623"
# Headroom v0.46.0 tests/parity/fixtures/text_crusher; pin the *whole*
# capture, not just the original input or the expected body.
CAPTURES = {
    "plain_prose_197195471bb9": "3ac56db7871b0c0e74b30db5fa3d9f85a39000fd81f970a5968323db94f3c3e2",
    "plain_prose_no_query_197195471bb9": "0051865b71d68f7ecb444c7462f80e05c54a18dc48b684bd3fdb0b5dae825ff7",
    "redundant_2eaa453c4719": "e969c5b070ec2d4ab6ba4cd049696e3f7bacdafa9a9a7860ddfccf4f952aef64",
    "salient_heavy_57cb8ef778b5": "37228221bcfe55252e49de4340649fafe629ebae62a38a3db96f03f3680dfa9c",
    "short_passthrough_d30100c6f67f": "58d609159fcdc19b11dae02c703e431d96010446907cc4173d02a864505f793a",
    "unicode_d46b3fb761b1": "9407416a13dc3c544e607bfbe84973b2a14a8f634e07cf9e536d3b8fb28e2301",
}
# Pin the reviewed scoring overlay and the unchanged fixtures separately.
PINS = {
    "src/main.rs": "ba820c31eecae6ccb3c0a260763bb1c6a21cde57272f99a15c3d744bebdaddb1",
    "src/reference_unicode.rs": "9a4888252b8b061271947f92d3b1d879f786fe62f8a2ff055199fb7965e94a5e",
    "src/unicode_delta.rs": "5c8e93af45b99d26abe6aa324c327a305adb1d8af08a69b11733ad7349d53d59",
    "NOTICE": "e977d543adb31ce6d18871bbaf1e63c2fce1dd2f4c9021ba78caf2e741bd8b0c",
    "LICENSE-UNICODE-RUST": "f5062c9a188d81dfe66b56db4182dcf9e4b17c0d9b0d311a8e20b3a1b075c443",
    "src/config.rs": "89adab735d0f632680f9048f5609f2705a06ea7ea9e0337171d984adf009165f",
    "src/crusher.rs": "29ffdee76b323301cb62a350cbfe9121339af9cac9154bb3b3ab12c6df2d18d8",
    "src/relevance/base.rs": "f66a7472c356fec570c6dc84d60cc10193de6c7cef185ef18197228bc8bf27fa",
    "src/relevance/bm25.rs": "82fcf6907e261f1db0aa0dbaa5c5c29b8cdc13760dd97cc9740d9af05a1f10e4",
    "src/lib.rs": "5d1ef833d0481c3186d12b0521140c1a50c6f005ba840c8407d3b5aab11b7903",
    "Cargo.toml": "b0d0513b988406044be91beb4a95b9b99bcd6337d532cbea11d0fb881bf788e9",
    "Cargo.lock": "9309602a5b4e6d55a8062a3befca5276a3e75aea5f3acd594f6c3e75a79fcaf3",
}
FIELDS = ("compressed", "original_tokens", "compressed_tokens",
          "compression_ratio", "kept_segments", "total_segments")


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def pinned(path, expected):
    require(path.is_file() and not path.is_symlink(), f"Missing or linked: {path}")
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == expected, f"Digest mismatch: {path}")
    return data


def captures():
    pinned(Path("Cargo.lock"), "31c32efac1caee76559c0ae449d41cfc5c6bc10d84ce837e30c4c6fb3a7e2a81")
    for name, digest in PINS.items():
        pinned(ADAPTER / name, digest)
    folder = ADAPTER / "tests/fixtures"
    require({p.stem for p in folder.glob("*.json")} == CAPTURES.keys(), "Capture set changed")
    for name, digest in CAPTURES.items():
        row = json.loads(pinned(folder / (name + ".json"), digest))
        raw = row["input"]["content"].encode()
        require(hashlib.sha256(raw).hexdigest() == row["input_sha256"], f"Input drift: {name}")
        route = "icu" if name.startswith("unicode_") else "core"
        yield name, row["input"], row["output"], route


def controls():
    # Not additional release captures. Same-length terms defeat a constant
    # multiplier; CRLF and the query pair distinguish actual body selection.
    mixed = "東京 API。\r\n福岡 cloud。\r\n京都 river。\r\n大阪 train。\r\n千葉 sea。\r\n奈良 temple。\r\n"
    for name, text, query, target, selected, before, after, total in [
        ("university", "東京大学東京大学", "", None, "東京大学東京大学", 4, 4, 1),
        ("database", "データベース接続", "", None, "データベース接続", 2, 2, 1),
        ("repetition", "東京大学。\r\n" * 8, "", None, "東京大学。", 16, 2, 8),
        ("query", mixed, "東京", 0.15, "東京 API。", 12, 2, 6),
        ("recency", mixed, "", 0.15, "奈良 temple。", 12, 2, 6),
    ]:
        request = dict(content=text, context=query, target_ratio=target)
        expected = dict(zip(FIELDS, (selected, before, after, after / before, 1, total), strict=True))
        yield name, request, expected, "icu"


SCALAR = "\U00016ea0"
TOKYO = f"東京 {SCALAR}。"
NARA = "奈良 temple。"
SHORT = "\r\n".join([TOKYO, "福岡 cloud。", "京都 river。", "大阪 train。", "千葉 sea。", NARA, ""])


def supplementary(legacy):
    # A newer letter affects classification, relevance and even the selected
    # sentence. These are synthetic controls, not additional release captures.
    require(len(SHORT.encode()) == 100 and hashlib.sha256(SHORT.encode()).hexdigest()
            == "3c1a012b6760ae7265fc3d074bfc2a5d6ffcf6a13d2a40b013ad9013a2046233",
            "Changed 100-byte input")
    for query in (SCALAR, "", "東京", "奈良"):
        first = query == "東京" or (not legacy and query == SCALAR)
        before, after = (11 if legacy else 12), (1 if first and legacy else 2)
        request = dict(content=SHORT, context=query, target_ratio=0.1)
        expected = dict(compressed=TOKYO if first else NARA, original_tokens=before,
                        compressed_tokens=after, compression_ratio=after / before,
                        kept_segments=1, total_segments=6)
        yield "scalar/" + ascii(query), request, expected, "icu"


def bridge(exe, cases, target):
    vectors = bytearray()
    for _, req, _, _ in cases:
        ratio = req["target_ratio"]
        for val in ("-" if ratio is None else str(ratio), req["context"], req["content"]):
            require("\0" not in val, "Unexpected NUL in test input")
            vectors.extend(val.encode() + b"\0")
    # Exactly one process for every vector, with no inherited configuration.
    output = subprocess.run([exe], input=vectors, capture_output=True, check=True,
                            env={"PATH": "/usr/bin:/bin"}, timeout=60)
    require(not output.stderr and output.stdout.endswith(b"\0"), "Unexpected bridge framing")
    result = iter(output.stdout[:-1].decode("utf-8").split("\0"))
    require(next(result) == REVISION, "Wrong adapter revision")
    require((next(result), next(result)) == ("21", "8"), "Incomplete guard checks")
    recovered = 0
    for (name, req, expected, route), frozen in zip(cases, target, strict=True):
        tag, entered, golden, kind = frozen
        require((name, req, route) == (tag, entered, kind), "Crossed bridge test records")
        require(next(result) == route, f"Wrong dispatch: {name}")
        baseline = {k: next(result) for k in FIELDS}
        actual = {k: next(result) for k in FIELDS}
        # Compare raw UTF-8 (including CRLF), exact integer text and IEEE-754 bits.
        want = {k: str(v) for k, v in expected.items()}
        want["compression_ratio"] = struct.pack(">d", expected["compression_ratio"]).hex()
        require(actual == want, f"{name}: changed {[k for k in FIELDS if actual[k] != want[k]]}")
        source, selected = req["content"], expected["compressed"]
        # This comes from the actual default core. Its reference profile is
        # fixed, even when the separately measured worker uses Unicode 16.
        standard = {k: str(v) for k, v in golden.items()}
        standard["compression_ratio"] = struct.pack(">d", golden["compression_ratio"]).hex()
        require(baseline == standard,
                f"Default {name}: changed {[k for k in FIELDS if baseline[k] != standard[k]]}")
        marked, original = next(result), next(result)
        if selected == source:
            require(not marked and not original, f"Unexpected recovery entry: {name}")
            continue
        key = hashlib.sha256(source.encode()).hexdigest()[:24]
        require(marked == f"{selected}\n<<ccr:{key}>>" and original == source,
                f"Changed pointer or recovered bytes: {name}")
        recovered += 1
    require(next(result, None) is None and len(cases) == 15 and recovered == 12,
            "Unexpected record or recovery count")


def worker(exe, cases):
    frames = bytearray()
    measured = []
    selections = []
    for name, req, want, _ in cases:
        raw = json.dumps(req, ensure_ascii=False, separators=(",", ":")).encode()
        run = subprocess.run([exe, "--preview"], input=raw, env={}, capture_output=True,
                             timeout=10, check=True)
        got = json.loads(run.stdout)
        require(not run.stderr and got == want and
                all(type(got[k]) is type(want[k]) for k in FIELDS), f"Worker drift: {name}")
        measured.append(got)
        frames.extend(raw + b"\n")
        selections.append(dict(sequence=len(selections) + 1, compressed=want["compressed"]))
    require(hashlib.sha256(frames).hexdigest()
            == "306750e892a8e9674aecf9683c832e9d539d347a4bc595d30f8e78eead171c37",
            "Input corpus drift")
    run = subprocess.run([exe, "--stdio"], input=frames, env={}, capture_output=True,
                         timeout=30, check=True)
    require(not run.stderr and run.stdout.endswith(b"\n")
            and [json.loads(s) for s in run.stdout.splitlines()] == selections,
            "Out-of-order or altered worker response")
    bad = json.dumps({"content": SHORT + "<<ccr:123456789abc>>"}).encode()
    for mode, data in [("--preview", bad), ("--stdio", bad + b"\n" + frames)]:
        run = subprocess.run([exe, mode], input=data, env={}, capture_output=True, timeout=10)
        require(run.returncode == 2 and not run.stdout and SCALAR.encode() not in run.stderr,
                "Worker accepted or echoed a protected frame")
    return measured


def proxy(cli, exe, legacy):
    # The 100-byte input is under the HTTP threshold. Use related eligible
    # prose as a separate check through the ordinary CLI and real SQLite CCR.
    harness = Path("scripts/verify_proxy_046.py")
    pinned(harness, "fc7b17da5a107eb93441f276d22c417dc062f68b563a4a0b32580b8bf6bea84b")
    wire = runpy.run_path(str(harness))
    lines = [f"東京 {SCALAR} transit report for route zero。"] + [
        f"記録 {i:02d} from area sector_{i:02d} confirms train status for line_{i:02d}。"
        for i in range(1, 29)]
    text = " ".join(lines) + "\r\n"
    key = hashlib.sha256(text.encode()).hexdigest()
    require(key == "1630b1a788400bdd040daa84c9a62a67b65f05d06307204996162d14d6fff988",
            "HTTP corpus drift")
    selected = "\n".join([lines[14 if legacy else 0], *lines[15:]])
    marker = f"<<ccr:{key[:24]}>>"

    def payload(body, name="lookup"):
        return {"messages": [
            {"role": "assistant", "tool_calls": [{"type": "function", "id": "a",
             "function": {"name": name, "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "a", "content": body},
            *wire["TAIL"][:3], {"role": "user", "content": SCALAR},
        ]}

    flag = "HEADROOM_TEXT_CRUSHER_046"
    env = {flag: "1", flag + "_BIN": str(exe), "HEADROOM_OFFLINE": "1",
           flag + "_BIN_SHA256": hashlib.sha256(exe.read_bytes()).hexdigest()}
    with wire["proxy"](cli, "http://127.0.0.1:9", env) as (port, db):
        wire["local_status"](port, authorized=False)
        for req in [payload(SHORT), payload(text, "Read"), payload(text + marker),
                    payload("\r\n".join(lines) + "\r\n")]:
            result = json.loads(wire["post"](port, "/v1/compress", req))
            require(result["transforms"] == [] and result["messages"] == req["messages"],
                    "Protected, short or tabular input was modified")
        stats = wire["local_status"]
        require(stats(port, "/v1/retrieve/stats")["entries"] == 0, "Unexpected stored entry")
        result = json.loads(wire["post"](port, "/v1/compress", payload(text)))
        require(result["transforms"] == ["text_crusher_046"] and result["tokens_saved"] > 0
                and result["messages"] == payload(selected + "\n" + marker)["messages"],
                "Wrong actual CLI selection")
        restored = json.loads(wire["post"](port, "/v1/retrieve", marker.encode()))
        require(restored["found"] is True and restored["original_content"] == text
                and stats(port, "/v1/retrieve/stats")["entries"] == 1, "CLI recovery failed")
        with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            row, = conn.execute("SELECT entry_json FROM ccr_entries WHERE hash=?", (key[:24],)).fetchone()
            entry = json.loads(row)
            require(entry["compression_strategy"] == "text_crusher_046"
                    and entry["original_content"] == text and entry["compressed_content"] == selected,
                    "Stored result differs from HTTP selection")
    return hashlib.sha256(selected.encode()).hexdigest()


def run(native_bridge, projected_bridge, native_worker, projected_worker, compiler, cli):
    require(__debug__ and compiler in ("1.89.0", "1.100.1"), "Unexpected test profile")
    common = [*captures(), *controls()]
    target = [*common, *supplementary(False)]
    for name, test, exe in [("native", native_bridge, native_worker),
                            ("projected", projected_bridge, projected_worker)]:
        legacy = compiler == "1.89.0" and name == "native"
        cases = [*common, *supplementary(legacy)]
        bridge(test, cases, target)
        measured = worker(exe, cases)
        selected = proxy(cli, exe, legacy)
        fields = sum(row == ref[2] for row, ref in zip(measured, target, strict=True))
        bodies = sum(row["compressed"] == ref[2]["compressed"]
                     for row, ref in zip(measured, target, strict=True))
        require((fields, bodies) == ((11, 14) if legacy else (15, 15)), "Inactive regression")
        print(f"{compiler} {name} worker: vs target fields {fields}/15, bodies {bodies}/15; "
              f"ordered 15/15; CCR 12/12; unchanged 3/3; refusal 21/21; invalid spans 8/8; "
              f"worker refusals 2/2; HTTP guards 4/4; HTTP+SQLite restore 1/1; selected {selected}")
    print("Release captures: default core 6/6, isolated bridge 6/6, both worker builds 6/6")
    print("Unicode: default and bridge 144 -> 60, 5/12 segments")
    print("Default core: 15/15 six fields incl 5 synthetic and 4 supplementary letter controls")


if __name__ == "__main__":
    require(len(sys.argv) == 7, "Expected four test binaries, compiler version and headroom")
    files = [Path(x).resolve(strict=True) for x in [*sys.argv[1:5], sys.argv[6]]]
    require(len(set(files)) == 5 and all(p.is_file() for p in files), "Invalid test binaries")
    run(*files[:4], sys.argv[5], files[4])
