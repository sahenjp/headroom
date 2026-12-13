"""Compare two trusted, already-built headroom-core libraries, offline.

With the same rustc on PATH, build each using cargo build --locked -p
headroom-core --message-format=json and take its libheadroom_core-*.rlib
or top-level libheadroom_core.rlib. Keep each library in its own Cargo
target directory. Example (from the port):

python3 -I -B scripts/compare_native_046.py /trusted/headroom-v0.46.0 \\
    /reference/target/debug/deps/libheadroom_core-....rlib \\
    /port/target/debug/deps/libheadroom_core-....rlib

This runs native code. Supply only your own trusted builds, never arbitrary
downloaded rlibs. The pinned data and Cargo.lock digest do NOT authenticate
a compiled binary. Exit 1 on a port/reference difference. This is a comparison,
not a gate on normal builds. Python 3.10+, no Cargo invocation, network,
credentials, model download or dynamic ICU installation.

Scope: exact UTF-8 bodies and common public result fields listed in FIELDS,
except ratio (1e-12 absolute tolerance). Both builds use default configs,
no store and no network. Per-run stats and private fields are out of scope.
A captured store-backed log differs from the no-store reference; report
reference/capture discrepancies separately from port/reference failures.
Fixtures stay in the trusted v0.46.0 checkout (Apache-2.0).
"""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile

# headroomlabs-ai/headroom@af9f752c802aa9f249aa5be89e10f3f6bccb5623
LOCK = "a219f4f98bb27154e096fea96c4ce3eeaf823fe897de26cea8acce9c46e407e5"
CORPUS = "17fe28303caf4efc5b47296f7975d7284e9f792eb82a0156e24924eeb9df6ff4"
SIZES = {"text_crusher": 6, "log_compressor": 20, "diff_compressor": 27}
FIELDS = {
    "text_crusher": "original_tokens compressed_tokens kept_segments total_segments compression_ratio",
    "log_compressor": "original_line_count compressed_line_count format_detected compression_ratio cache_key",
    "diff_compressor": "original_line_count compressed_line_count files_affected additions deletions hunks_kept hunks_removed cache_key",
}


def fixtures(root):
    if hashlib.sha256((root / "Cargo.lock").read_bytes()).hexdigest() != LOCK:
        raise SystemExit("not the locked v0.46.0 release")
    digest = hashlib.sha256()
    result = []
    for name, count in SIZES.items():
        files = sorted((root / "tests/parity/fixtures" / name).glob("*.json"))
        if len(files) != count:
            raise SystemExit(f"expected {count} {name} captures")
        for path in files:
            if not path.is_file() or path.is_symlink() or path.stat().st_size > 65_536:
                raise SystemExit(f"invalid fixture: {path.name}")
            data = path.read_bytes()
            digest.update(f"{name}/{path.name}".encode() + b"\0" + hashlib.sha256(data).digest())
            result.append((name, path.stem, data))
    if digest.hexdigest() != CORPUS:
        raise SystemExit("the 53 fixture bytes differ from the release")
    return [(name, stem, json.loads(data)) for name, stem, data in result]


def compile_probe(rlib, out, reference):
    rlib = rlib.resolve(strict=True)
    if not rlib.match("libheadroom_core-*.rlib") and rlib.name != "libheadroom_core.rlib":
        raise SystemExit("expected the headroom-core rlib from the matching build")
    home = rlib.parent
    # Cargo uses either a flat deps directory or per-crate artifact directories.
    if rlib.name == "libheadroom_core.rlib" and home.name in {"debug", "release"}:
        # A top-level compiler-artifact can be a hard link to the hashed
        # library. Use dependency directories from that same build only.
        dirs = [p for p in [home / "deps", *sorted((home / "build").glob("*/*/out"))]
                if p.is_dir()]
        if not dirs:
            raise SystemExit("matching Cargo artifacts not found")
    elif home.name == "deps":
        dirs = [home]
    elif home.name == "out" and home.parents[2].name == "build":
        dirs = sorted(home.parents[2].glob("*/*/out"))
    else:
        raise SystemExit("keep the rlib in its original Cargo output directory")
    cmd = ["rustc", "--edition=2021", str(Path(__file__).with_name("native_046.rs")),
           "--extern", f"headroom_core={rlib}", "-o", str(out)]
    if reference:
        cmd.extend(["--cfg", "reference"])
    for folder in dirs:
        cmd.extend(["-L", f"dependency={folder}"])
    subprocess.run(cmd, check=True, timeout=120)
    print(f"{out.name} rlib SHA256 {hashlib.sha256(rlib.read_bytes()).hexdigest()}")


def invoke(probe, kind, payload):
    cmd = [str(probe), kind]
    if kind == "text_crusher":
        cmd.append(payload["context"])
        if payload["target_ratio"] is not None:
            cmd.append(str(payload["target_ratio"]))
        payload = payload["content"]
    run = subprocess.run(cmd, input=payload.encode(), capture_output=True, timeout=30,
                         check=True, env={"HOME": str(probe.parent), "PATH": os.defpath})
    head, body = run.stdout.split(b"\n", 1)
    values = head.decode("ascii").split()
    elapsed = int(values.pop()) if kind == "text_crusher" else None
    result = {"compressed": body.decode()}
    for k, v in zip(FIELDS[kind].split(), values, strict=True):
        if k == "cache_key":
            result[k] = None if v == "-" else v
        elif k == "format_detected":
            result[k] = v.lower()
        else:
            result[k] = float(v) if k == "compression_ratio" else int(v)
    return result, elapsed


def mismatch(a, b):
    return [key for key, value in a.items()
            if not (math.isclose(value, b[key], abs_tol=1e-12, rel_tol=0)
                    if key == "compression_ratio" else value == b[key])]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("upstream", type=Path)
    p.add_argument("reference_rlib", type=Path)
    p.add_argument("port_rlib", type=Path)
    p.add_argument("--bench", action="store_true", help="bounded synthetic prose; three trials")
    args = p.parse_args()
    cases = fixtures(args.upstream)
    with tempfile.TemporaryDirectory() as directory:
        reference, port = [Path(directory) / s for s in ("reference", "port")]
        compile_probe(args.reference_rlib, reference, True)
        compile_probe(args.port_rlib, port, False)
        groups = {}
        failures = 0
        for name, stem, fixture in cases:
            text = fixture["input"]
            group = name
            if isinstance(text, str):
                group += " short" if len(text.split("\n")) < 50 else " long"
            expected, _ = invoke(reference, name, text)
            actual, _ = invoke(port, name, text)
            drift = mismatch(expected, fixture["output"])
            if drift:
                print(f"{stem}: reference (no store) vs capture: {', '.join(drift)}")
            diff = mismatch(actual, expected)
            counts = groups.setdefault(group, [0, 0, 0])
            counts[0] += 1
            counts[1] += "compressed" not in diff
            counts[2] += not diff
            if diff:
                failures += 1
                print(f"{stem}: port vs reference: {', '.join(diff)}")
        for label, (total, bodies, matched) in groups.items():
            print(f"{label}: bytes {bodies}/{total}, all compared fields {matched}/{total}")
        if args.bench:
            for n in (100, 200, 400, 800):
                sample = {"context": "", "target_ratio": 0.5, "content": "".join(
                    f"Sentence number {i} explains how distributed systems reconcile state across topic {i}. "
                    for i in range(n))}
                times = []
                for exe in (reference, port):
                    runs = [invoke(exe, "text_crusher", sample)[1] for _ in range(3)]
                    times.append(f"{exe.name} {statistics.median(runs) / 1e6:.2f} ms")
                print(f"{n} sentences, per-process median: {', '.join(times)}")
        return int(failures != 0)


if __name__ == "__main__":
    raise SystemExit(main())
