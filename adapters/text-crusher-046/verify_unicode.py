"""Offline differential for the optional Unicode 18 TextCrusher build.

Use trusted local artifacts only. Requires the official v0.46.0 headroom-core
rlib built with Rust 1.100.1, matching rustc on PATH, and both variants of
the adapter built with the specified --worker-rustc and pinned Cargo.lock.
The native-compiler comparator compiles only the four upstream modules; the
newer-compiler comparator calls the full upstream headroom-core library.
"""
from argparse import ArgumentParser
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
CHECK = runpy.run_path(str(HERE / "verify.py"))
PROBE = CHECK["PROBE"]
PROSE = runpy.run_path(str(HERE.parents[1] / "scripts" / "verify_prose_046.py"))
RUST = runpy.run_path(str(HERE / "tools/unicode_delta.py"))["RUST"]
require = CHECK["require"]


def extra():
    groups = [
        ("日本語", "東京国際空港 京都市内 国立国語研究所 公式発表 在庫確認 現在地 はっきりさせない 経済活動 音声認識 東北地方 鉄道会社"),
        ("中文", "中华人民共和国 重庆市 科学技术 生命起源 人工智能 研究生命 南京市长江大桥 计算机网络 国际机场 大厦"),
        ("한글", "안녕하세요 서울특별시 한글문서 경제활동 국어사전 일기예보 부산광역시 제주도 작은도시 오늘은"),
        ("混在", "ภาษาไทย ทุกสองสัปดาห์ สวัสดีครับ กรุงมลายู ພາສາລາວ ខ្ញុំសិក្សា မင်္ဂလာပါ 日本語 東京"),
        ("記号", "U.S.A. Jan. Dr. (v2.6) ０．１２ kg. ％ e.g. example.org ǅ Á 🇯🇵"),
        ("拡張", "测试 ㍍ 㐂 𠮷野家 﨑 A\u200cB 江戸時代 𖺠𖺡 十二月 専門家"),
    ]
    for prefix, words in groups:
        entries = words.split()
        for stop in ("。", "！", "? ", ". ", "\r\n", "…", "; ", "，"):
            for n in (6, 13, 34):
                text = stop.join(
                    prefix + str(i) + "".join(entries[(i + j * 3) % len(entries)] for j in range(7))
                    for i in range(n))
                for ratio in (0.2, 0.5, 0.84):
                    yield f"{prefix}/{ord(stop[0]):x}/{n}/{ratio}", {
                        "content": text, "context": entries[n % len(entries)], "target_ratio": ratio,
                    }


def corpus(upstream):
    # The two historical CJK suites share one release fixture. Execute it
    # once, attribute it to each suite, never sum those two denominators.
    for label, case in CHECK["verify_source"](upstream):
        sets = ("CJK-321", "extended-433") if label.startswith("unicode_") else ("plain-197",)
        yield sets, label, case["input"], case["output"]
    for label, data in CHECK["generated"]():
        group = "plain-197" if label.startswith(PROSE["NON_CJK"]) else "CJK-321"
        yield (group,), label, data, None
    for label, data in PROSE["additional"]():
        yield ("extra-96",), label, data, None
    for label, data in extra():
        yield ("extended-433",), label, data, None


def rust_version(compiler):
    version = subprocess.check_output([compiler, "-vV"], text=True).splitlines()
    for major, (release, commit, _) in RUST.items():
        if "release: " + release in version and "commit-hash: " + commit in version:
            return major
    raise SystemExit("unexpected compiler version")


def module_oracle(tmp, args):
    source = args.upstream / "crates/headroom-core/src"
    (tmp / "relevance").mkdir()
    for name, sha in CHECK["MODULES"].items():
        base = source if "/" in name else source / "transforms/text_crusher"
        shutil.copyfile(base / name, tmp / name)
        require(CHECK["digest"](tmp / name) == sha, "upstream module hash mismatch")
    shutil.copyfile(HERE / "tools/text_oracle.rs", tmp / "text_oracle.rs")
    exe = tmp / "source-oracle"
    # Cargo can use either a flat debug/deps directory or per-crate
    # debug/build/<name>/<hash>/out directories. Never search other builds.
    directories = [args.deps] if args.deps.name == "deps" else [
        folder for folder in [args.deps / "deps", *sorted((args.deps / "build").glob("*/*/out"))]
        if folder.is_dir()
    ]
    cmd = [args.worker_rustc, "--edition=2021", "text_oracle.rs", "-o", exe]
    for folder in directories:
        cmd.extend(["-L", f"dependency={folder}"])
    for crate in ("regex", "serde_json", "icu_segmenter"):
        paths = [path for folder in directories for path in folder.glob(f"lib{crate}-*.rlib")]
        require(len(paths) == 1, f"expected one {crate} artifact in a clean --deps directory")
        cmd.extend(["--extern", f"{crate}={paths[0]}"])
    subprocess.run(cmd, cwd=tmp, timeout=120, check=True)
    return exe


def equal(a, b):
    return a.keys() == b.keys() and all(type(a[k]) is type(v) and a[k] == v for k, v in b.items())


def compare(args, tmp, cases):
    major = rust_version(args.worker_rustc)
    require(rust_version("rustc") == 18, "use rustc 1.100.1 on PATH for the reference rlib")
    reference = tmp / "reference"
    PROBE["compile_probe"](args.reference_rlib, reference, True)
    original = module_oracle(tmp, args)
    records = [json.dumps(row[2]).encode() for row in cases]
    frames = b"".join(data + b"\n" for data in records)
    frame_digest = hashlib.sha256(frames).hexdigest()
    require(frame_digest == "ba9c90d60102beb1e84b50468f28e4b6bd94cb3788fe78fd10428fbb8b710c61",
            "differential input drift")
    print(f"unique cases={len(cases)}, frame SHA256={frame_digest}")
    print(f"worker rustc={RUST[major][0]}")
    for role in ("native", "projected"):
        print(f"{role} SHA256={CHECK['digest'](getattr(args, role))}")

    def run(exe, data, *options):
        result = subprocess.run([exe, *options], input=data, capture_output=True,
                                check=True, cwd=tmp, timeout=240,
                                env={"HOME": str(tmp), "PATH": os.defpath})
        require(not result.stderr and result.stdout.endswith(b"\n"), "unexpected program output")
        return result.stdout

    native_refs = run(original, frames).splitlines()
    selections = []
    stats = {name: Counter() for name in ("plain-197", "extra-96", "CJK-321", "extended-433")}
    samples = []
    for row, data, raw in zip(cases, records, native_refs, strict=True):
        groups, label, req, capture = row
        native = json.loads(run(args.native, data, "--preview"))
        require(equal(native, json.loads(raw)), f"same-compiler difference: {label}")
        expected = PROBE["invoke"](reference, "text_crusher", req)[0]
        if capture is not None:
            require(equal(expected, capture), f"release capture drift: {label}")
        actual = json.loads(run(args.projected, data, "--preview"))
        require(equal(actual, expected), f"reference projection difference: {label}")
        if major == 18:
            require(equal(native, expected), f"native reference difference: {label}")
        if len(selections) in (6, 518, 614):
            print(f"{len(selections)} preview requests compared", flush=True)
        for group in groups:
            stat = stats[group]
            stat["cases"] += 1
            stat["native_body"] += native["compressed"] == expected["compressed"]
            stat["native_fields"] += equal(native, expected)
        selections.append({"sequence": len(selections) + 1, "compressed": expected["compressed"]})
        if (label.startswith("拡張/") and label.endswith("/34/0.5")
                and expected["compressed"] != req["content"]):
            samples.append((label, req, expected["compressed"]))
    for group, stat in stats.items():
        n = stat["cases"]
        require(n == int(group.split("-")[1]), f"incomplete {group} corpus")
        print(f"{group}: same-compiler native {n}/{n}; vs full reference: "
              f"native bodies {stat['native_body']}/{n}, fields {stat['native_fields']}/{n}; "
              f"projected bodies and fields {n}/{n}")
    replies = [json.loads(line) for line in run(args.projected, frames, "--stdio").splitlines()]
    require(replies == selections, "worker stream differs or is incomplete")
    print(f"{len(replies)} ordered worker selections match")
    return samples


def loopback(args, samples):
    require(len(samples) == 8, "missing supplementary-plane inputs")
    worker = PROSE["WORKER"]
    wire = worker["WIRE"]
    flag = worker["FLAG"]
    env = {flag: "1", flag + "_BIN": str(args.projected),
           flag + "_BIN_SHA256": CHECK["digest"](args.projected)}
    with PROSE["loopback"](wire["Echo"]) as server:
        with wire["proxy"](args.proxy, f"http://127.0.0.1:{server.server_port}", env) as (port, db):
            for label, req, selected in samples:
                text, query = req["content"], req["context"]
                for path, wrap in [(worker["CHAT"], worker["chat"]),
                                   ("/v1/messages", worker["anthropic"])]:
                    got = json.loads(wire["post"](port, path, wrap(text, query)))
                    recovered = worker["verify_saved"](port, db, text, selected)
                    require(got == wrap(recovered, query), f"wire difference: {label}, {path}")
    print("8 supplementary-plane samples x 2 HTTP paths with exact CCR recovery")


def main():
    require(__debug__, "verification requires Python assertions")
    parser = ArgumentParser(description=__doc__)
    for key in ("upstream", "reference_rlib", "native", "projected"):
        parser.add_argument(key, type=Path)
    parser.add_argument("--worker-rustc", type=Path, required=True)
    parser.add_argument("--deps", type=Path, required=True, help="worker's clean Cargo debug directory")
    parser.add_argument("--proxy", type=Path, help="optional Linux headroom CLI for loopback")
    args = parser.parse_args()
    if args.proxy:
        require(args.projected.name == "headroom-text-046" and not args.projected.is_symlink(),
                "--proxy requires a regular worker named headroom-text-046, not a symlink")
    for key, path in vars(args).items():
        if path:
            setattr(args, key, path.absolute() if key == "worker_rustc" else path.resolve(strict=True))
    cases = list(corpus(args.upstream))
    require(len(cases) == 1046, "wrong number of unique requests")
    with tempfile.TemporaryDirectory() as name:
        samples = compare(args, Path(name), cases)
    if args.proxy:
        loopback(args, samples)


if __name__ == "__main__":
    main()
