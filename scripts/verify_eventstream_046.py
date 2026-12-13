"""Check EventStream parser and translation using trusted, local Cargo artifacts.

The reference modules are pinned by source hash; their unmodified unit tests
and the port's unit tests run inside private wrappers. The transcript must
also match a caller linked against the actual candidate proxy library, not
just a copy of its source. Pass --reference-proxy to test the compiled
release library as well; its target must use the same Rust toolchain.

This starts no listener, reads no provider configuration, signs nothing
and does not establish live cloud, gateway, or account compatibility.
"""
import argparse
import collections
import hashlib
import itertools
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path


PARSER_SHA = "512fd7baf3ad1be00d95f314c7bfff57a9ba8995655eb98ac68a5a8be7ad6202"
SSE_SHA = "921559ee90cff68a62a29fbd27bd91fc9ea3213e17077c7a58a4f209040dde02"
SECTIONS = {
    "after": 7, "batch": 13797, "builder": 80, "crc": 212,
    "event_kind": 4, "header": 224, "header_preview": 25,
    "limits": 13, "negotiation": 16, "odd": 7,
    "prefix": 107, "split": 7926, "translate": 160,
}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def literal(path):
    return json.dumps(str(path.resolve(strict=True)), ensure_ascii=False)


def compare(expected, actual, label):
    if expected != actual:
        pairs = itertools.zip_longest(expected.splitlines(), actual.splitlines())
        row = next((i for i, (x, y) in enumerate(pairs, 1) if x != y), None)
        raise ValueError(f"EventStream transcript mismatch: {label}, row {row}")


def compile_pair(source, target, rustc, reference, path, library):
    parser = source / "eventstream.rs"
    sse = source / "eventstream_to_sse.rs"
    if reference and (digest(parser), digest(sse)) != (PARSER_SHA, SSE_SHA):
        raise ValueError("expected upstream v0.46.0 EventStream sources")
    harness = Path(__file__).with_name("eventstream_cases_046.rs")
    tail = f"""
    #[path={literal(harness)}] mod corpus;
    fn main() {{ corpus::run() }}
    """
    wrapper = path / "probe.rs"
    wrapper.write_text(f"""
    #![allow(dead_code)]
    pub mod bedrock {{
        #[path={literal(parser)}] pub mod eventstream;
        #[path={literal(sse)}] pub mod eventstream_to_sse;
    }}
    """ + tail, encoding="utf-8")
    # Cargo 1.89 uses deps/; newer layouts can also use build/*/*/out.
    dirs = [target / "deps", *sorted((target / "build").glob("*/*/out"))]
    folders = [d for d in dirs if d.is_dir()]
    args = [rustc, "--edition=2021", "--crate-name", "check_eventstream_046"]
    for folder in folders:
        args += ["-L", "dependency=" + str(folder)]

    def deps(names):
        options = []
        for name in names:
            matches = sorted(p for d in folders for p in d.glob(f"lib{name}-*.rlib"))
            if not matches:
                raise ValueError(f"No compiled dependency: {name}")
            options += ["--extern", f"{name}={matches[0]}"]
        return options

    def call(command):
        try:
            return subprocess.run(
                command, check=True, cwd=path, capture_output=True, timeout=120,
                env={"HOME": str(path), "PATH": os.defpath, "CARGO_NET_OFFLINE": "true"},
            ).stdout
        except subprocess.CalledProcessError as error:
            print(error.stderr.decode(errors="replace")[:1700])
            print(error.stdout.decode(errors="replace")[-650:])
            raise

    base = [*args, *deps(["bytes", "crc32fast", "http"])]
    only_source = deps(["serde_json", "thiserror", "tracing" if reference else "axum"])
    unit, exe = path / "unit", path / "corpus"
    call([*base, *only_source, wrapper, "--test", "-o", unit])
    results = call([unit, "--test-threads=1"]).decode()
    found = re.search(r"test result: ok. (\d+) passed; 0 failed; 0 ignored", results)
    if not found:
        raise ValueError(results[-360:])
    call([*base, *only_source, wrapper, "-o", exe])
    rows = call([exe])
    if library is not None:
        linked, public = path / "linked.rs", path / "public"
        linked.write_text("pub use headroom_proxy::bedrock;\n" + tail, encoding="utf-8")
        rlib = library.resolve(strict=True)
        call([*base, "--extern", f"headroom_proxy={rlib}", linked, "-o", public])
        compare(rows, call([public]), "linked library")
    counts = collections.Counter(row.split(b"\t", 1)[0].decode("ascii")
                                 for row in rows.splitlines())
    if counts != SECTIONS:
        raise ValueError(f"incomplete EventStream transcript: {counts}")
    return int(found.group(1)), rows


def main():
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("upstream", "port", "target", "rustc", "candidate-proxy"):
        p.add_argument("--" + name, type=Path, required=True)
    p.add_argument("--reference-target", type=Path,
                   help="optional debug/release Cargo output directory of the reference")
    p.add_argument("--reference-proxy", type=Path,
                   help="also require matching output from this trusted release .rlib")
    opt = p.parse_args()
    rustc = opt.rustc.resolve(strict=True)
    port = opt.target.resolve(strict=True)
    release = (opt.reference_target or port).resolve(strict=True)
    relative = "crates/headroom-proxy/src/bedrock"
    with tempfile.TemporaryDirectory() as folder:
        one, two = Path(folder) / "reference", Path(folder) / "port"
        one.mkdir()
        two.mkdir()
        u, raw = compile_pair(opt.upstream / relative, release, rustc,
                              True, one, opt.reference_proxy)
        c, actual = compile_pair(opt.port / relative, port, rustc,
                                 False, two, opt.candidate_proxy)
        if u != 26 or c < 28:
            raise ValueError(f"missing unit cases: {u} reference, {c} candidate")
        compare(raw, actual, "reference vs candidate")
        print(json.dumps({
            "reference_unit": u,
            "port_unit": c,
            "counts": SECTIONS,
            "transcript_sha256": hashlib.sha256(raw).hexdigest(),
            "reference_proxy_sha256": digest(opt.reference_proxy) if opt.reference_proxy else None,
            "candidate_proxy_sha256": digest(opt.candidate_proxy),
            "live_bedrock": False,
            "gateway_conversion": False,
        }, sort_keys=True))


if __name__ == "__main__":
    main()
