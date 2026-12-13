#!/usr/bin/env python3
"""Offline metering regression for the v0.46.0 proxy. All fixtures are synthetic."""
import argparse
import hashlib
import http.client
import json
import os
import re
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from decimal import Decimal
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import TCPServer

HOST = "127.0.0.1"
REF, PORT = Path("/bin/reference"), Path("/bin/headroom")
PINS = {
    "data/model_prices_and_context_window.json": "7af81eb522eb30e121964c1b6e540a4b04a8c4faffe309f92df8fa3556af9147",
    "src/observability/pricing.rs": "deeaeb5eaac6adc0d19af62896cafba48e54f5fa59c3247a72fafaa2276150c7",
    "src/observability/ledger.rs": "97c571bbe027b88299e03938ba038ea18b6a6b92adc75fb389490df749d916b7",
    "src/observability/capture.rs": "0d7ef987bc6f3dbed02109c33b25258e23d720bcfe0891bf790d14003ce282aa",
    "src/proxy.rs": "050e258514c71ae37bfe7f02b957a80deef4591b5074f5a3ec482594a6e40623",
    "src/sse/anthropic.rs": "3b39731ded9a9a13262351661b1cec1441b773dddf53bfa8ab269588b9af03f1",
    "src/sse/openai_chat.rs": "7ede6db90c5d064a4535b656ea57a41e24c5c909d10d6c5bca2c3b643255d467"
}
# Label, catalog ID, uncached, output, cache read/write, then three integer
# counter expectations (input, output and cache savings in 1e-9 units).
ROWS = [
    ["gpt-4o","gpt-4o",30,12,60,0,150000,120000,75000],
    ["GPT-4o","gpt-4o",30,12,60,0,150000,120000,75000],
    ["openai/gpt-4o","gpt-4o",30,12,60,0,150000,120000,75000],
    ["openai/gpt-4o:2","gpt-4o",30,12,60,0,150000,120000,75000],
    ["gpt-4o:not-listed","",30,12,60,0,0,0,0],
    ["not-a-model","",30,12,60,0,0,0,0],
    ["claude-haiku-5-5","claude-haiku-5-5",99839,12,150,10,9986650,6000,13250],
    ["claude-haiku-5-5","claude-haiku-5-5",99796,12,4,200,10004640,6000,0],
    ["claude-haiku-5-5","claude-haiku-5-5",99986,12,10,5,49996625,30000,3875],
    ["claude-sonnet-4-5","claude-sonnet-4-5",199839,12,150,10,599599500,180000,397500],
    ["claude-sonnet-4-5","claude-sonnet-4-5",199796,12,4,200,600139200,180000,0],
    ["claude-sonnet-4-5","claude-sonnet-4-5",199986,12,10,5,1199959500,270000,46500],
]
ROW_HASH = "38893f7f5d91c47d4d7f3cfe264fbb09b372b633a70cb15fc407c3ba48094cf9"
COUNTS = ("requests failed compressed cached tokens_before tokens_after tokens_saved "
          "input_tokens output_tokens cache_read_tokens cache_write_tokens").split()
COSTS = "input_cost_usd output_cost_usd cache_savings_usd compression_savings_usd".split()
STAGE = "setup"


class Invalid(Exception):
    pass


class Arguments(argparse.ArgumentParser):
    def error(self, message):
        raise Invalid("arguments")


def require(ok, code):
    if not ok:
        raise Invalid(code)


def encode(x):
    return json.dumps(x, separators=(",", ":"), allow_nan=False).encode("ascii")


def parse(data):
    def unique(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), "duplicate_key")
        return obj

    def reject(_):
        raise Invalid("nonfinite")

    return json.loads(data, object_pairs_hook=unique, parse_constant=reject, parse_float=Decimal)


def digest(path):
    require(path.is_absolute() and path.resolve(strict=True) == path and path.is_file(), "path")
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def nano(x):
    require(type(x) in (int, Decimal), "value_type")
    value = Decimal(x) * 10**9
    require(value.is_finite() and value >= 0 and
            abs(value - value.to_integral_value()) <= Decimal(".0001"), "resolution")
    return int(value.to_integral_value())


def vectors(root):
    # Check source data and arithmetic before opening any listener.
    proxy = root / "crates/headroom-proxy"
    for name, pin in PINS.items():
        require(digest(proxy / name) == pin, "source_pin")
    require(hashlib.sha256(encode(ROWS)).hexdigest() == ROW_HASH, "row_pin")
    # The pinned vendor data has duplicate fields. Last wins only in this file.
    catalog = json.loads((proxy / next(iter(PINS))).read_bytes(), parse_float=Decimal)
    book = {k.lower(): v for k, v in catalog.items() if isinstance(v, dict)
            and "input_cost_per_token" in v and "output_cost_per_token" in v}
    for label, key, u, o, r, w, *expected in ROWS:
        full = label.lower()
        tail = full.rsplit("/", 1)[-1]
        names = (full, re.sub(r":[0-9]+$", "", full), tail, re.sub(r":[0-9]+$", "", tail))
        require(next((n for n in names if n in book), "") == key, "catalog_key")
        if key:
            spec = book[key]
            tiers = [int(m[1]) for field in spec
                     if (m := re.fullmatch(r"input_cost_per_token_above_([0-9]+)k_tokens", field))]
            require(len(tiers) <= 1, "tier")
            extra = f"_above_{tiers[0]}k_tokens" if tiers and u + r + w > 1000 * tiers[0] else ""

            def rate(field):
                return nano(spec.get(field + extra, spec.get(field, spec["input_cost_per_token"])))

            i, j, a, b = map(rate, ("input_cost_per_token", "output_cost_per_token",
                                    "cache_read_input_token_cost", "cache_creation_input_token_cost"))
        else:
            i = j = a = b = 0
        observed = [u*i + r*a + w*b, o*j, max(0, r*max(i-a, 0) - w*max(b-i, 0))]
        require(observed == expected, "arithmetic")


def shape(row, stream):
    label, _, u, o, r, w, *_ = row
    request = encode(dict(model=label, stream=stream, messages=[], max_tokens=12))
    if label.startswith("claude-"):
        route, provider = "/v1/messages", "anthropic"
        usage = dict(input_tokens=u, output_tokens=o, cache_read_input_tokens=r,
                     cache_creation_input_tokens=w)
        data = dict(model=label, type="message", usage=usage, content=[])
        if stream:
            def frame(kind, **fields):
                return (b"event: " + kind.encode() + b"\ndata: " +
                        encode(dict(type=kind, **fields)) + b"\n\n")
            start = dict(data, id="synthetic", usage=dict(usage, output_tokens=1))
            body = (frame("message_start", message=start) +
                    frame("message_delta", delta={"stop_reason": "end_turn"},
                          usage={"output_tokens": o}) + frame("message_stop"))
    else:
        route, provider = "/v1/chat/completions", "openai_chat"
        usage = dict(prompt_tokens=u+r, completion_tokens=o, total_tokens=u+r+o,
                     prompt_tokens_details={"cached_tokens": r})
        data = dict(model=label, choices=[], usage=usage)
        if stream:
            body = b"data: " + encode(data) + b"\n\ndata: [DONE]\n\n"
    content = "text/event-stream" if stream else "application/json"
    return route, provider, request, content, body if stream else encode(data)


class Peer(ThreadingHTTPServer):
    # The address is literal; no reverse name lookup is needed.
    def server_bind(self):
        TCPServer.server_bind(self)
        self.calls, self.bad = 0, False

    def handle_error(self, *_):
        self.bad = True


class Reply(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send_error(self, *_):
        self.server.bad = True
        self.close_connection = True

    def do_POST(self):
        self.connection.settimeout(5)
        self.server.calls += 1
        route, _, expected, mime, body = self.server.fixture
        require(self.path == route and self.server.calls == 1, "unexpected_request")
        transfer = self.headers.get("Transfer-Encoding", "").lower()
        if transfer == "chunked":
            received = bytearray()
            while True:
                size = int(self.rfile.readline(128).split(b";", 1)[0], 16)
                require(0 <= size <= 16384 - len(received), "chunk_size")
                received.extend(self.rfile.read(size))
                require(self.rfile.read(2) == b"\r\n", "chunk_end")
                if not size:
                    break
        else:
            size = int(self.headers["Content-Length"])
            require(not transfer and 0 <= size <= 16384, "body_size")
            received = self.rfile.read(size)
        require(received == expected, "request_body")
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def call(port, route, body=None):
    client = http.client.HTTPConnection(HOST, port, timeout=7)
    try:
        method = "GET" if body is None else "POST"
        headers = {} if body is None else {"Content-Type": "application/json"}
        client.request(method, route, body, headers)
        response = client.getresponse()
        wire = response.read(1048577)
        require(response.status == 200 and len(wire) < 1048577, "http")
        return wire
    finally:
        client.close()


@contextmanager
def listener(exe, root, fixture, calls):
    with Peer((HOST, 0), Reply) as peer, tempfile.TemporaryDirectory(dir=root) as home:
        peer.fixture = fixture
        with socket.socket() as s:
            s.bind((HOST, 0))
            port = s.getsockname()[1]
        env = dict(HOME=home, TMPDIR=home, XDG_CONFIG_HOME=home, XDG_CACHE_HOME=home,
                   XDG_DATA_HOME=home, HEADROOM_WORKSPACE_DIR=home, HEADROOM_OFFLINE="1",
                   HF_HUB_OFFLINE="1", AWS_EC2_METADATA_DISABLED="true", NO_PROXY=HOST)
        cmd = [str(exe)] if exe == REF else [str(exe), "native-proxy"]
        cmd += ["--listen", f"{HOST}:{port}", "--upstream", f"http://{HOST}:{peer.server_address[1]}",
                "--enable-bedrock-native", "false", "--enable-vertex-native", "false",
                "--stats", "true", "--stats-path", str(root / "stats.json"),
                "--upstream-timeout", "6s", "--upstream-connect-timeout", "2s",
                "--graceful-shutdown-timeout", "2s", "--max-body-bytes", "16KiB"]
        thread = threading.Thread(target=peer.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        try:
            devnull = subprocess.DEVNULL
            with subprocess.Popen(cmd, env=env, cwd=home, stdin=devnull,
                                  stdout=devnull, stderr=devnull) as proc:
                try:
                    end = time.monotonic() + 12
                    while True:
                        require(proc.poll() is None and time.monotonic() < end, "startup")
                        try:
                            call(port, "/healthz")
                            break
                        except ConnectionRefusedError:
                            time.sleep(.025)
                    yield port
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                    try:
                        proc.wait(timeout=7)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                        raise Invalid("shutdown_timeout")
                require(proc.returncode == 0, "shutdown")
        finally:
            peer.shutdown()
            thread.join(timeout=2)
        require(not thread.is_alive() and not peer.bad and peer.calls == calls, "dispatch_count")


def counters(item):
    ints = tuple(item[k] for k in COUNTS)
    require(all(type(n) is int and n >= 0 for n in ints), "integer_counter")
    return ints + tuple(nano(item[k]) for k in COSTS)


def golden(row, n=1):
    _, _, u, o, r, w, i, j, s = row
    return tuple(n*x for x in (1, 0, 0, int(r > 0), 0, 0, 0, u, o, r, w, i, j, s, 0))


def totals(block, expected):
    require(counters(block) == expected and
            nano(block["total_cost_usd"]) == sum(expected[-4:-2]) and
            nano(block["savings_usd"]) == sum(expected[-2:]), "aggregate")


def snapshot(s, path, healthy, session, lifetime, provider, key):
    p = s["persistence"]
    require(p["enabled"] is True and p["healthy"] is healthy and p["path"] == str(path),
            "persistence")
    totals(s["session"], session)
    totals(s["lifetime"], lifetime)
    for field, label, expected in (("session_by_provider", provider, session),
                                   ("lifetime_by_provider", provider, lifetime),
                                   ("lifetime_by_model", key, lifetime)):
        group = s[field]
        require(set(group) == ({label} if expected[0] else set()), "group_label")
        if expected[0]:
            totals(group[label], expected)


def disk(raw, provider, key, expected, stamp):
    doc = parse(raw)
    require(set(doc) == {"format", "version", "first_seen_at", "lifetime", "per_provider",
                         "per_model", "hours", "days"} and doc["format"] == "headroom-native-stats"
            and type(doc["version"]) is int and doc["version"] == 1 and
            doc["first_seen_at"] == stamp and stamp and set(doc["per_provider"]) == {provider}
            and set(doc["per_model"]) == {key} and counters(doc["lifetime"]) == expected
            and b"synthetic" not in raw, "disk_schema")
    for field in ("per_provider", "per_model", "days", "hours"):
        parts = doc[field]
        require(0 < len(parts) <= expected[0] and
                tuple(map(sum, zip(*(counters(p) for p in parts.values())))) == expected,
                "bucket_total")
    require(stamp[:10] in doc["days"] and stamp[:13] in doc["hours"], "initial_bucket")


def identity(path):
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid()
            and info.st_nlink == 1 and 0 < info.st_size < 262144, "ledger_file")
    return info.st_ino, info.st_mtime_ns, info.st_ctime_ns


def run(exe, row, stream, seed=None, previous=0, read_only=False, blocked=False):
    label, key = row[:2]
    fixture = shape(row, stream)
    route, provider, request, _, wire = fixture
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        root = Path(tmp)
        require(root.resolve() == root and stat.S_IMODE(root.stat().st_mode) == 0o700, "scratch")
        path = root / "stats.json"
        if seed is not None:
            with path.open("xb") as f:
                f.write(seed)
            before = identity(path)
        with listener(exe, root, fixture, int(not read_only)) as port:
            first = parse(call(port, "/stats"))
            prior = golden(row, previous)
            snapshot(first, path, not blocked, golden(row, 0), prior, provider, key)
            require(first["recent_requests"] == [], "session_reset")
            if previous:
                require(first["first_seen_at"] == parse(seed)["first_seen_at"], "epoch_reload")
            if not read_only:
                require(call(port, route, request) == wire, "wire")
                end = time.monotonic() + 6
                while True:
                    report = parse(call(port, "/stats"))
                    if report["session"]["requests"]:
                        break
                    require(time.monotonic() < end, "observation_timeout")
                    time.sleep(.02)
                events = parse(call(port, "/stats/events?limit=2"))["events"]
                require(len(events) == 1 and events == report["recent_requests"], "events")
                ev = events[0]
                name = ev["model"]
                count = counters(report["session"])
                require(ev["provider"] == provider and ev["failed"] is False
                        and count[0] == 1 and count[1] == 0, "event")
                require(all(type(ev[k]) is int and ev[k] == count[n]
                            for n, k in enumerate(COUNTS) if n >= 4)
                        and nano(ev["cache_savings_usd"]) == count[-2]
                        and nano(ev["compression_savings_usd"]) == count[-1], "event_counters")
                if exe == REF:
                    require(name == label and count == golden(row) and "priced" not in ev, "oracle")
                    priced = bool(key)
                else:
                    priced = ev["priced"]
                    require(type(priced) is bool and ev["usage_observed"] is True and
                            name == (key if priced else "unknown"), "canonical_label")
                    if not key:
                        require(not priced and not any(count[-4:]), "unknown_price")
                lifetime = tuple(a+b for a, b in zip(count, prior))
                snapshot(report, path, not blocked, count, lifetime, provider, name)
                if previous or blocked:
                    require(count == golden(row) and name == key and priced, "seed_event")
                if previous:
                    require(report["first_seen_at"] == first["first_seen_at"], "epoch_write")
        after = identity(path)
        raw = path.read_bytes()
        require(list(root.iterdir()) == [path], "extra_file")
        if read_only or blocked:
            require(raw == seed and before == after, "replacement")
            return
        disk(raw, provider, name, lifetime, report["first_seen_at"])
        if exe == PORT and label != name:
            require(label.encode() not in raw, "raw_alias")
        return (count, priced), raw


def main():
    global STAGE
    ap = Arguments(allow_abbrev=False, add_help=False)
    ap.add_argument("--upstream", type=Path, required=True)
    ap.add_argument("--candidate", type=Path)
    ap.add_argument("--native-proxy", type=Path)
    ap.add_argument("--candidate-sha256")
    ap.add_argument("--ci-reference-sha256")
    ap.add_argument("--rust", choices=("1.89.0", "1.100.1"))
    ap.add_argument("--vectors-only", action="store_true")
    args = ap.parse_args()
    require(sys.version_info >= (3, 11) and sys.flags.isolated and sys.flags.no_site
            and sys.dont_write_bytecode, "python")
    STAGE = "vectors"
    vectors(args.upstream)
    summary = dict(prices_sha256=next(iter(PINS.values())), rows_sha256=ROW_HASH)
    if args.vectors_only:
        return 0, dict(summary, status="vectors_only", vectors=len(ROWS))

    STAGE = "isolation"
    # The runner must provide a sealed, network-disabled scratch container.
    require(args.candidate == PORT and args.native_proxy == REF and args.rust
            and args.upstream == Path("/upstream") and os.getuid() == os.getgid() == 65534
            and os.getcwd() == "/tmp" and os.statvfs("/").f_flag & os.ST_RDONLY
            and not os.statvfs("/tmp").f_flag & os.ST_RDONLY
            and [name for _, name in socket.if_nameindex()] == ["lo"]
            and any(line.split()[1:3] == ["/tmp", "tmpfs"]
                    for line in Path("/proc/self/mounts").read_text().splitlines()), "container")
    pins = {PORT: args.candidate_sha256, REF: args.ci_reference_sha256}
    require(len(set(pins.values())) == 2 and not PORT.samefile(REF) and
            all(digest(path) == pin for path, pin in pins.items()), "binary_pin")
    diffs, proof, seeds = [], [], {}
    for index, row in enumerate(ROWS):
        for stream in (False, True):
            case = f"{index+1:02d}_" + ("sse" if stream else "json")
            STAGE = case + "_ref"
            expected, source = run(REF, row, stream)
            STAGE = case + "_port"
            observed, target = run(PORT, row, stream)
            proof.append((case, expected, observed))
            if expected != observed:
                diffs.append(case)
            if not stream and index in (0, 4, 5):
                seeds[index] = source
                if index == 0:
                    seeds["port"] = target

    # The first JSON row is already the seed. Append one SSE event with
    # the other implementation, then require a byte-preserving reopen.
    for first, second, key, stage in ((REF, PORT, 0, "ref_port_ref"),
                                      (PORT, REF, "port", "port_ref_port")):
        STAGE = stage
        _, changed = run(second, ROWS[0], True, seeds[key], previous=1)
        run(first, ROWS[0], False, changed, previous=2, read_only=True)
    # Foreign model keys must not be silently rewritten or backed up.
    for n in (4, 5):
        STAGE = f"foreign_{n+1:02d}"
        run(PORT, ROWS[0], False, seeds[n], blocked=True)
    STAGE = "postflight"
    require(len(proof) == 24 and all(digest(p) == s for p, s in pins.items()), "incomplete")
    summary.update(rust=args.rust, candidate_sha256=pins[PORT], native_sha256=pins[REF],
                   evidence_sha256=hashlib.sha256(encode(proof)).hexdigest(),
                   reference_cases=24, matches=24-len(diffs), differences=diffs,
                   cross_round_trips=2, nonreplacement_controls=2,
                   status="different" if diffs else "scoped_match")
    return int(bool(diffs)), summary


if __name__ == "__main__":
    try:
        code, result = main()
    except Exception as error:
        code = 2
        result = {"status": "error", "stage": STAGE,
                  "check": str(error) if isinstance(error, Invalid) else type(error).__name__}
    print(json.dumps(result, sort_keys=True))
    sys.exit(code)
