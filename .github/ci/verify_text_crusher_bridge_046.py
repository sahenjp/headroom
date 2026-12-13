"""Offline, trial-only differential for a trusted prebuilt TextCrusher bridge.

Run once from the checkout: python3 -IBS <this file> /path/to/bridge
No package installation, reference build, live proxy or external account.
"""
import hashlib
import json
from pathlib import Path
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
# Four pristine release modules plus the port's bounded adapter and locked inputs.
PINS = {
    "src/config.rs": "89adab735d0f632680f9048f5609f2705a06ea7ea9e0337171d984adf009165f",
    "src/crusher.rs": "afadf996bc023782c6f9852700bc1f5c51bd7422403b3deb0b3fce9411470556",
    "src/relevance/base.rs": "f66a7472c356fec570c6dc84d60cc10193de6c7cef185ef18197228bc8bf27fa",
    "src/relevance/bm25.rs": "0256f87ee38ef4d52d67a0e33546af2a04d9eed76cce16c20809c88350ef0eb9",
    "src/lib.rs": "4e032a4d68317fe9781f7795f7b234d13908dbd4e0e3b1057865ffd48bad70bd",
    "Cargo.toml": "507a91b8ee5c23cb46ddac23d8291aacf316c8b2decb23d8903e690ed9cdbf88",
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
    pinned(Path("Cargo.lock"), "be4ecedbade207443e703af48b30aa6a43ba341c3e82fee18ff33b8903905804")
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


def run(exe):
    cases = [*captures(), *controls()]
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
    for name, req, expected, route in cases:
        require(next(result) == route, f"Wrong dispatch: {name}")
        baseline = {k: next(result) for k in FIELDS}
        actual = {k: next(result) for k in FIELDS}
        # Compare raw UTF-8 (including CRLF), exact integer text and IEEE-754 bits.
        want = {k: str(v) for k, v in expected.items()}
        want["compression_ratio"] = struct.pack(">d", expected["compression_ratio"]).hex()
        require(actual == want, f"{name}: changed {[k for k in FIELDS if actual[k] != want[k]]}")
        source, selected = req["content"], expected["compressed"]
        if route == "core":
            require(baseline == want, f"Default non-CJK drift: {name}")
        elif name in CAPTURES:
            require(baseline == dict(want, original_tokens="72", compressed_tokens="30"),
                    "Re-evaluate the default Unicode difference")
        else:
            require(baseline["compressed"] == source and
                    baseline["original_tokens"] == str(len(source) // 4),
                    f"Re-evaluate the dense fallback: {name}")
        marked, original = next(result), next(result)
        if selected == source:
            require(not marked and not original, f"Unexpected recovery entry: {name}")
            continue
        key = hashlib.sha256(source.encode()).hexdigest()[:24]
        require(marked == f"{selected}\n<<ccr:{key}>>" and original == source,
                f"Changed pointer or recovered bytes: {name}")
        recovered += 1
    require(next(result, None) is None and len(cases) == 11 and recovered == 8,
            "Unexpected record or recovery count")
    print("TextCrusher release captures (all six fields): default 5/6, isolated bridge 6/6")
    print("Unicode: default 72 -> 30; bridge 144 -> 60, 5/12 segments")
    print("Synthetic controls 5/5; CCR restores 8/8; unchanged 3/3; refusals 21/21; invalid spans 8/8")


if __name__ == "__main__":
    require(len(sys.argv) == 2, "Expected one trusted bridge executable")
    run(Path(sys.argv[1]).resolve(strict=True))
