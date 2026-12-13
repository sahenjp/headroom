"""Verify three pinned native contracts, never the full release gate."""
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys

TREE = "7c4cc47968be0899e09c9b29914c6e859592b80b"
TOOLCHAIN = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf"
LOCK = "85fe8ed50e9f6c77f7439e1144a82298ff51e8017c4d3d66d197daf938600251"
REFERENCE = "af9f752c802aa9f249aa5be89e10f3f6bccb5623"
REFERENCE_TREE = "64d70561e911eae65e87b7532b8942c4ae2cc030"
REFERENCE_LOCK = "a219f4f98bb27154e096fea96c4ce3eeaf823fe897de26cea8acce9c46e407e5"


def check(ok, reason):
    if not ok:
        raise SystemExit(reason)


def sha(path):
    with path.open("rb") as src:
        return hashlib.file_digest(src, "sha256").hexdigest()


def regular(path, root):
    return path.is_relative_to(root) and path.resolve(strict=True) == path and path.is_file()


def stream(path):
    rows = [json.loads(line) for line in path.read_text().splitlines()]
    check(rows[-1] == {"reason": "build-finished", "success": True}, "Incomplete Cargo stream")
    return [row for row in rows if row.get("reason") == "compiler-artifact"]


def stage(tmp):
    root = Path.cwd()
    out = tmp / "strict-inputs"
    out.mkdir(mode=0o755)
    sources = {"Cargo.lock": root / "Cargo.lock"}
    check(sha(sources["Cargo.lock"]) == LOCK, "Unexpected workspace lock")
    core = tmp / "strict-core"
    found = False
    for row in stream(tmp / "strict-core.jsonl"):
        kind = row["target"]
        name = kind["name"]
        for path in map(Path, row["filenames"]):
            if path.suffix not in (".rlib", ".so"):
                continue
            check(regular(path, core) and not row["profile"]["test"], "Invalid dependency path")
            rel = path.relative_to(core).as_posix()
            if name == "headroom_core":
                crate = root / "crates/headroom-core"
                check(not found and kind["kind"] == kind["crate_types"] == ["lib"]
                      and row["manifest_path"] == str(crate / "Cargo.toml")
                      and kind["src_path"] == str(crate / "src/lib.rs")
                      and row["features"] == [] and row["fresh"] is False
                      and rel == "debug/libheadroom_core.rlib", "Unexpected core artifact")
                found = True
            else:
                check(re.fullmatch(r"debug/(?:deps|build/[\w.-]+/[\w.-]+/out)/"
                                   r"lib[A-Za-z0-9_]+(?:-[0-9a-f]+)?\.(?:rlib|so)", rel)
                      and (path.suffix != ".so" or kind["kind"] == ["proc-macro"])
                      and path.name.split("-")[0].split(".")[0] == "lib" + name.replace("-", "_"),
                      "Unexpected transitive artifact")
            check(rel not in sources, "Duplicate dependency")
            sources[rel] = path
    check(found and sum(p.match("libhttp-*.rlib") for p in sources.values()) == 1
          and any(p.match("libserde_json-*.rlib") for p in sources.values()), "Incomplete ABI set")

    for name in ("verify_046", "sdk_046"):
        rel = "debug/examples/" + name
        sources[rel] = root / "target" / rel
    target = root / "target"
    sse, = [row for row in stream(tmp / "strict-sse.jsonl")
            if row["target"]["name"] == "sse_contract_046"]
    exe = Path(sse["executable"])
    check(sse["target"]["kind"] == ["test"] and sse["profile"]["test"]
          and sse["target"]["src_path"] == str(root / "crates/headroom-proxy/tests/sse_contract_046.rs")
          and str(exe) in sse["filenames"], "Invalid SSE contract identity")
    sources["debug/sse_contract_046"] = exe
    check(sum(p.stat().st_size for p in sources.values()) <= 256 * 1024**2, "Oversize ABI set")
    manifest = {}
    for rel, path in sorted(sources.items()):
        dest = out / rel
        executable = rel.startswith("debug/examples/") or rel == "debug/sse_contract_046"
        if executable:
            check(regular(path, target) and os.access(path, os.X_OK), "Wrong executable")
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, dest)
        dest.chmod(0o555 if executable else 0o444)
        check(sha(path) == sha(dest), "Input changed during staging")
        manifest[rel] = sha(dest)
    cli = tmp / "headroom-ci/headroom"
    check(sha(cli) + "  headroom" in (cli.parent / "fingerprint.txt").read_text().splitlines(),
          "Staged CLI changed")
    meta = {"source_tree": TREE, "trial": os.environ["GITHUB_SHA"], "rust": "1.100.1",
            "compiler": TOOLCHAIN, "cli_sha256": sha(cli), "sha256": manifest}
    summary = out / "provenance.json"
    summary.write_text(json.dumps(meta, sort_keys=True, indent=2) + "\n")
    print("strict inputs:", len(manifest), "manifest:", sha(summary),
          "candidate core:", manifest["debug/libheadroom_core.rlib"])


def replay():
    # The release script owns all comparisons, status mapping and input validation.
    gate_module = runpy.run_path("/port/scripts/compat_046.py")
    source = Path("/official")
    exe = Path("/bin/headroom")
    native = Path("/oracle/debug/headroom-proxy")
    oracle = native.parent / "libheadroom_core.rlib"
    candidate = Path("/candidate/debug/libheadroom_core.rlib")
    compiler = Path("/toolchain/bin/rustc")
    manifest = json.loads(Path("/candidate/provenance.json").read_text())
    check(manifest["source_tree"] == TREE and manifest["compiler"] == TOOLCHAIN
          and manifest["cli_sha256"] == sha(exe) and gate_module["RELEASE"] == REFERENCE
          and gate_module["TREE"] == REFERENCE_TREE and sha(source / "Cargo.lock") == REFERENCE_LOCK,
          "Wrong input identity")
    for rel, expected in manifest["sha256"].items():
        check(sha(Path("/candidate") / rel) == expected, "Changed candidate artifact")
    check("commit-hash: " + TOOLCHAIN in subprocess.check_output(
        [compiler, "-Vv"], text=True).splitlines(), "Compiler changed")
    print("official proxy:", sha(native), "official core:", sha(oracle),
          "candidate CLI:", sha(exe), "candidate core:", sha(candidate), flush=True)
    gate = gate_module["Gate"]()
    check(gate.run("release_source", gate_module["source_check"], source), "Wrong release tree")
    gate.run("native_client_policy", gate_module["client_policy"], exe, native, source,
             candidate, oracle, compiler)
    gate.run("native_frozen_prefix", gate_module["frozen_prefix"], exe, native, source,
             candidate, oracle, compiler)
    gate.run("all_transforms", gate_module["compare_core"], source, oracle, candidate, compiler)
    status = gate.emit()
    # A measured difference is expected. Reject broken checks, skipped comparisons and regressions.
    print("Three-row-only comparison exit:", status, flush=True)
    check(status == 1 and gate.tests["native_client_policy"]["status"] == "pass"
          and "transforms" in gate.tests["native_frozen_prefix"]
          and "cases" in gate.tests["all_transforms"], "Incomplete native comparison")


if __name__ == "__main__":
    if sys.argv[1:] == ["stage"]:
        stage(Path(os.environ["RUNNER_TEMP"]))
    elif sys.argv[1:] == ["replay"]:
        replay()
    else:
        raise SystemExit("Expected stage or replay")
