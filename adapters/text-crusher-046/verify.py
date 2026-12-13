"""Offline differential comparison against a trusted v0.46.0 headroom-core build.

Run from the port checkout with the Rust compiler used for the oracle on PATH.
This compiles a temporary, local oracle driver and executes native code; use
only your own trusted binaries. The separate default-core gate is not changed.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import tomllib

HERE = Path(__file__).resolve().parent
PROBE = runpy.run_path(str(HERE.parents[1] / "scripts" / "compare_native_046.py"))
REVISION = "af9f752c802aa9f249aa5be89e10f3f6bccb5623"
MODULES = {
    "config.rs": "89adab735d0f632680f9048f5609f2705a06ea7ea9e0337171d984adf009165f",
    "crusher.rs": "afadf996bc023782c6f9852700bc1f5c51bd7422403b3deb0b3fce9411470556",
    "relevance/base.rs": "f66a7472c356fec570c6dc84d60cc10193de6c7cef185ef18197228bc8bf27fa",
    "relevance/bm25.rs": "0256f87ee38ef4d52d67a0e33546af2a04d9eed76cce16c20809c88350ef0eb9",
}


# A pinned mechanical overlay changes only scoring method dispatch. Check
# both the original source and the installed files, not a relaxed digest.
OVERLAY = {
    "crusher.rs": "29ffdee76b323301cb62a350cbfe9121339af9cac9154bb3b3ab12c6df2d18d8",
    "relevance/bm25.rs": "82fcf6907e261f1db0aa0dbaa5c5c29b8cdc13760dd97cc9740d9af05a1f10e4",
    "reference_unicode.rs": "9a4888252b8b061271947f92d3b1d879f786fe62f8a2ff055199fb7965e94a5e",
    "unicode_delta.rs": "5c8e93af45b99d26abe6aa324c327a305adb1d8af08a69b11733ad7349d53d59",
}


def scoring_overlay(path, original):
    if path not in ("crusher.rs", "relevance/bm25.rs"):
        return original
    anchor, items = (
        (b"use super::config::TextCrusherConfig;", b"{ReferenceChar, ReferenceStr}")
        if path == "crusher.rs" else
        (b"use super::base::{RelevanceScore, RelevanceScorer};", b"ReferenceStr")
    )
    data = original.replace(
        anchor, anchor + b"\n// Local modification: versioned scoring properties, not content."
        + b"\nuse crate::reference_unicode::" + items + b";"
    )
    for name in (b"is_alphabetic", b"is_alphanumeric", b"is_uppercase", b"to_lowercase"):
        target = b"lower" if name == b"to_lowercase" else name
        data = data.replace(b"." + name + b"()", b"." + target + b"_046()")
    return data


def require(value, message):
    if not value:
        raise SystemExit(message)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify_source(root):
    # The shared reader pins the official lock and all 53 input/output files.
    cases = [(name, case) for kind, name, case in PROBE["fixtures"](root)
             if kind == "text_crusher"]
    require(len(cases) == 6, "incomplete upstream corpus")
    source = root / "crates/headroom-core/src"
    for path, sha in MODULES.items():
        folder = source if "/" in path else source / "transforms/text_crusher"
        require(digest(folder / path) == sha, f"not the pinned upstream module: {path}")
        require((HERE / "src" / path).read_bytes() ==
                scoring_overlay(path, (folder / path).read_bytes()),
                f"unexpected source changes: {path}")
    for path, sha in OVERLAY.items():
        require(digest(HERE / "src" / path) == sha, f"unexpected scoring overlay: {path}")
    for name, _ in cases:
        relative = f"fixtures/{name}.json"
        require(digest(HERE / "tests" / relative)
                == digest(root / "tests/parity/fixtures/text_crusher" / f"{name}.json"),
                f"fixture drift: {name}")

    def packages(lock):
        data = tomllib.loads(lock.read_text(encoding="utf-8"))
        return {(p["name"], p["version"], p["source"], p["checksum"])
                for p in data["package"] if "source" in p}

    dependencies = packages(HERE / "Cargo.lock")
    require(len(dependencies) == 38 and dependencies <= packages(root / "Cargo.lock"),
            "unexpected dependency version, source or digest")
    return cases


def generated():
    """Eight families × eight lengths × eight target settings."""
    def english(i):
        return f"Record {i} describes topic {i % 7} and the fallback route for the delivery."

    def technical(i):
        return (f"Task report_{i} for 550e8400-e29b-41d4-a716-{i:012d} "
                f"returned v3.14 in queue.check with code {i * 97}!")

    def repeated(i):
        return ("The forecast is ready for the next station."
                if i % 5 else f"Station {i} expects a separate bulletin.")

    def japanese(i):
        return f"出荷番号{i}の内容を調べます。次の配送は第{i % 5}倉庫で確認してください。"

    def chinese(i):
        return f"本次记录了第{i}次操作的完成日期和具体信息。下一步检查第{i % 4}项任务！"

    def korean(i):
        return f"요청 번호 {i}의 처리 과정을 기록합니다。다음 항목은 {i % 7}번입니다。"

    def mixed(i):
        return (f"東京ＡＰＩの記録{i}。Port ８０８０ STATUS {i} in task.runner."
                if i % 2 else f"Release {i} for the next group. API {i % 5} の報告です。")

    def sparse(i):
        return f"見出し{i}、" + "交通情報は定期的に更新されるため変更点をご確認ください" * 3

    families = [
        (english, "topic 3", "  "),
        (technical, "report_3 550e8400-e29b-41d4-a716-000000000003", "\r\n"),
        (repeated, "bulletin", "\n"),
        (japanese, "配送 倉庫", ""),
        (chinese, "完成日期", ""),
        (korean, "기록", " "),
        (mixed, "API 8080 東京", "\n"),
        (sparse, "変更点", ""),
    ]
    for render, query, sep in families:
        for n in (1, 5, 6, 7, 11, 16, 31, 48):
            content = sep.join(render(i) for i in range(n))
            for i, target in enumerate((None, -0.1, 0.0, 0.05, 0.29, 0.5, 0.95, 1.7)):
                yield f"{render.__name__}/{n}/{target}", {
                    "content": content,
                    "context": query if (n + i) % 3 else "",
                    "target_ratio": target,
                }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream", type=Path)
    parser.add_argument("reference_rlib", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    cases = verify_source(args.upstream.resolve(strict=True))
    exe = args.candidate.resolve(strict=True)
    print(f"Adapter SHA256 {digest(exe)}", flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        env = {"HOME": tmp, "PATH": os.defpath}
        version = subprocess.run([exe, "--version"], cwd=home, env=env, timeout=5,
                                 capture_output=True, check=True, text=True)
        require(REVISION in version.stdout, "wrong adapter revision")
        oracle = home / "reference"
        PROBE["compile_probe"](args.reference_rlib, oracle, True)

        frames = bytearray()
        selections = []

        def check(name, req, fixture=None):
            expected, _ = PROBE["invoke"](oracle, "text_crusher", req)
            if fixture is not None:
                require(expected == fixture, f"reference differs from capture: {name}")
            run = subprocess.run([exe, "--preview"], cwd=home, env=env, timeout=10,
                                 capture_output=True, check=True, input=json.dumps(req).encode())
            actual = json.loads(run.stdout)
            require(actual.keys() == expected.keys(), f"field set changed: {name}")
            bad = [key for key in expected
                   if type(actual[key]) is not type(expected[key]) or actual[key] != expected[key]]
            require(not bad, f"mismatch: {name}: {', '.join(bad)}")
            frames.extend(json.dumps(req).encode() + b"\n")
            selections.append({"sequence": len(selections) + 1, "compressed": expected["compressed"]})
            return actual["compressed"] != req["content"]

        for label, case in cases:
            check(label, case["input"], case["output"])
        print("6/6 release captures and reference calls match", flush=True)
        changed = total = 0
        for label, req in generated():
            changed += check(label, req)
            total += 1
        require(total == 512 and changed > 0, "incomplete or inactive comparison")
        print(f"{total}/512 generated reference calls match ({changed} changed bodies)")
        worker = subprocess.run([exe, "--stdio"], cwd=home, env=env, timeout=120,
                                capture_output=True, check=True, input=frames)
        require(not worker.stderr and worker.stdout.endswith(b"\n"), "invalid worker stream")
        replies = [json.loads(line) for line in worker.stdout.splitlines()]
        require(len(replies) == 518 and replies == selections, "worker stream differs from reference")
        print("518/518 ordered selections match in one worker process")


if __name__ == "__main__":
    main()
