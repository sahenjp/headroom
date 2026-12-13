"""Offline v0.46.0 mode and policy observations, no provider access."""
from pathlib import Path
import argparse
from collections import Counter
import hashlib
import json
import runpy
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parent
BASE = runpy.run_path(str(ROOT / "compat_046.py"))
HOST = BASE["HOST"]
BODY = b'{ "model":"fixture","messages":[{"role":"user","content":"test"}] }'
FIELDS = ["event", "auth_mode", "enforcement", "live_zone_only", "cache_aligner_enabled",
          "volatile_token_threshold", "max_lossy_ratio", "toin_read_only"]


def run(binary, ref, args, mode=None, level="debug"):
    with BASE["peer"]() as mock, tempfile.TemporaryDirectory() as home:
        with socket.socket() as reservation:
            reservation.bind((HOST, 0))
            port = reservation.getsockname()[1]
        env = BASE["environment"](home)
        env.update(HEADROOM_PROXY_TOKEN="listener-example")
        if mode:
            env["HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT"] = mode
        command = [binary] + ([] if ref else ["native-proxy"])
        command.extend(["--listen", f"{HOST}:{port}", "--upstream", f"http://{HOST}:{mock.server_port}",
                        "--compression", "--compression-mode", "off", "--log-level", level,
                        "--graceful-shutdown-timeout", "1s", "--upstream-timeout", "8s",
                        "--enable-bedrock-native", "false", "--enable-vertex-native", "false", *args])
        with tempfile.TemporaryFile() as logs, subprocess.Popen(
                command, cwd=home, env=env, stdout=logs, stderr=logs) as child:
            try:
                for _ in range(400):
                    if child.poll() is not None:
                        raise RuntimeError("startup failed")
                    try:
                        if BASE["request"](port, "/healthz")[0] == 200:
                            break
                    except ConnectionRefusedError:
                        pass
                    time.sleep(0.025)
                else:
                    raise TimeoutError("no listener")
                rows = []
                for headers in [{}, {"Authorization": "Bearer sk-fixture"},
                                {"Authorization": "Bearer test.jwt.shape"},
                                {"Authorization": "Bearer sk-ant-oat-test"},
                                {"User-Agent": "fixture CODEX-CLI/4", "Authorization": "Bearer sk-fixture"},
                                {"User-Agent": "ANTIGRAVITY/1"}]:
                    for path in ["/v1/responses", "/v1/chat/completions", "/v1/messages"]:
                        inputs = {**BASE["CONTROL"], "Content-Type": "application/json", **headers}
                        status, _, response = BASE["request"](port, path, "POST", BODY, inputs)
                        assert status == 200 and response == BASE["EVENTS"][path]
                        rows.append(mock.observed[-1][-1])
                assert len(mock.observed) == len(rows)
            finally:
                child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
                    raise
            logs.seek(0)
            events = []
            data = logs.read()
            if not ref:
                assert not any(m in data for m in (b"sk-fixture", b"listener-example", b"test.jwt.shape",
                                                   b"sk-ant-oat-test", b"ANTIGRAVITY/1", b"CODEX-CLI/4"))
            for entry in data.splitlines():
                try:
                    parsed = json.loads(entry)
                except (ValueError, UnicodeError):
                    continue
                fields = parsed.get("fields", {})
                if fields.get("event") == "policy_selected":
                    events.append([fields[key] for key in FIELDS])
            return events, rows


def vectors(compiler, core):
    # Only trusted, locally built rlibs and their matching compiler.
    # Restrict lookup to a single Cargo target's profile directory.
    core = core.resolve(strict=True)
    if core.name != "libheadroom_core.rlib" or core.parent.name not in {"debug", "release"}:
        raise ValueError("expected the top-level headroom-core Rust archive")
    root = core.parent
    dirs = [p for p in [root / "deps", *sorted((root / "build").glob("*/*/out"))] if p.is_dir()]
    http = [p for d in dirs for p in d.glob("libhttp-*.rlib")]
    if len(http) != 1:
        raise ValueError("use a clean target containing one http library")
    with tempfile.TemporaryDirectory() as home:
        out = Path(home) / "policy_probe"
        cmd = [compiler, "--edition=2021", ROOT / "policy_vector_046.rs", "-o", out,
               "--extern", f"headroom_core={core}", "--extern", f"http={http[0]}"]
        for d in dirs:
            cmd.extend(["-L", f"dependency={d}"])
        env = BASE["environment"](home)
        subprocess.run(cmd, cwd=home, env=env, timeout=180, check=True)
        return subprocess.check_output([out], cwd=home, env=env, timeout=60)


def compare_vectors(compiler, native, candidate):
    oracle = vectors(compiler.resolve(strict=True), native)
    actual = vectors(compiler.resolve(strict=True), candidate)
    counts = Counter(line.split(b" ", 1)[0].decode("ascii") for line in oracle.splitlines())
    assert counts == {"class": 780, "ttl": 8, "mode": 3, "gain": 8100}
    assert actual == oracle
    return {"counts": counts, "sha256": hashlib.sha256(actual).hexdigest()}


def main():
    if not __debug__:
        raise RuntimeError("assertions required")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("candidate", "native-proxy", "upstream"):
        parser.add_argument("--" + name, required=True, type=Path)
    for name in ("rustc", "native-core", "candidate-core"):
        parser.add_argument("--" + name, type=Path)
    args = parser.parse_args()
    probes = [args.rustc, args.native_core, args.candidate_core]
    if any(probes) and not all(probes):
        parser.error("--rustc, --native-core and --candidate-core must be supplied together")
    candidate = args.candidate.resolve(strict=True)
    native = args.native_proxy.resolve(strict=True)
    BASE["source_check"](args.upstream.resolve(strict=True))
    baseline = None
    flag = "--auth-mode-policy-enforcement"
    count = 0
    for options, env, expected in [
        ([], None, "enabled"),
        ([], "disabled", "disabled"),
        ([flag, "enabled"], "disabled", "enabled"),
        ([flag, "disabled"], "enabled", "disabled"),
    ]:
        oracle, wire = run(native, True, options, env)
        result, actual_wire = run(candidate, False, options, env)
        assert len(oracle) == len(wire) == 18 and oracle == result and wire == actual_wire
        if baseline is None:
            baseline = wire
        assert wire == baseline
        for index, (event, row) in enumerate(zip(result, actual_wire)):
            mode = ("payg", "payg", "oauth", "oauth", "subscription", "subscription")[index // 3]
            assert event[1:3] == [mode, expected]
            assert event[3] == (mode == "subscription" and expected == "enabled")
            assert ("prompt_cache_key" in json.loads(row)) == (mode == "payg" and index % 3 != 2)
            count += 1
    quiet, quiet_wire = run(candidate, False, [], level="info")
    assert not quiet and quiet_wire == baseline
    for command in [[native], [candidate, "native-proxy"]]:
        with tempfile.TemporaryDirectory() as home:
            r = subprocess.run([*command, "--listen", f"{HOST}:0", "--upstream", f"http://{HOST}:9",
                                flag, "unsupported"], cwd=home, env=BASE["environment"](home),
                               capture_output=True, timeout=8)
            assert r.returncode == 2
    report = {"policy_events": count, "body_pairs": count, "invalid_configs": 2,
              "quiet_defaults": len(quiet_wire), "account_checks": False}
    if all(probes):
        report["rust"] = compare_vectors(*probes)
    print(json.dumps(report))


if __name__ == "__main__":
    main()
