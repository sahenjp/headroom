"""Differential probe for configured Gemini string-array compression, not defaults.

Use the same -IB, --candidate, --upstream and --extras as verify_gemini_batch_046.py.
Only synthetic loopback, one poll-triggered generation at most per case. The
second CLI poll checks reuse; the reference receives only the first poll.
Use --baseline for the previous selector on 2fc6f26.
"""
import argparse
import asyncio
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
from http.server import ThreadingHTTPServer

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_gemini_batch_046 as batch
from verify_gemini_batch_046 import check, stable


def fixtures():
    # Independently resize and reserialize; each case has a separate batch ID.
    inventory = json.loads(batch.RECORDS)
    sizes = (3, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 21, 25, 32,
             36, 47, 55, 71, 89, 99, 101, 135, 191)
    for size in sizes:
        for mode, kwargs in (("pretty", {"indent": 2}), ("compact", {"separators": (",", ":")})):
            yield f"{mode}-{size}", json.dumps(inventory[:size], **kwargs)
    shelf = [f"Stock entry {i:04d}. Delivered at site {i * 1243:08d}. "
             f"Warehouse {i:04d} recorded expected quantities during inventory." for i in range(85)]
    replacements = {
        "fixed": {},
        "anomaly": {37: "Tiny.", 56: "Item with a particularly long description. " * 21},
        "events": {17: "Timeout" + shelf[17], 25: "Fatal" + shelf[25], 51: "crASH" + shelf[51]},
        "duplicates": {i: shelf[i % 4] for i in range(len(shelf))},
        "identical": {i: shelf[0] for i in range(len(shelf))},
        "escaped": {i: f'item="{i}"\n\t\\ {s}' for i, s in enumerate(shelf)},
        "cjk": {i: f"倉庫番号{i:03d}保管場所{i * 331:06d}荷物情報保管数量担当者の記録"
                for i in range(len(shelf))},
        "unicode": {i: f"倉庫 🐢 {i} café {s}" for i, s in enumerate(shelf)},
        "all-events": {i: "REJECTED " + s for i, s in enumerate(shelf)},
    }
    for name, changes in replacements.items():
        rows = [changes.get(i, s) for i, s in enumerate(shelf)]
        yield name, json.dumps(rows, indent=2, ensure_ascii=False)


CASES = dict(fixtures())
# Complementary to the handler/store pins checked by batch.reference().
batch.SOURCES.update({
    "transforms/smart_crusher.py": "84ebbd08dc0e811b5de8bf1052d5eae4c875e68c26c7075ce8fad248cfce16e1",
    "transforms/lossless_compaction.py": "726c1038938523a7ad7b50111f53f8a4a1492a15440b1e9c5661b691bf1bc451",
})


def request(text):
    body = deepcopy(batch.INLINE)
    parts(body)["text"] = text
    return body


def parts(body):
    return body["batch"]["input_config"]["requests"]["requests"][0]["request"]["contents"][0]["parts"][0]


def canonical(text):
    return json.dumps(json.loads(text), separators=(",", ":"), ensure_ascii=False)


def digest(data):
    return sha256(data.encode()).hexdigest()


async def run_cases(call, stage, keys, store=None):
    for name, text in CASES.items():
        raw = json.dumps(request(text), ensure_ascii=False).encode()
        check(json.loads(await call(batch.CREATE, raw)) == {"name": "batches/" + name}, name)
        reply = await call(batch.POLL + name)
        if store is None and not keys[name]["marker"]:
            # A synthetic provider tries to retrieve unadvertised inputs as well.
            check(reply == batch.wire(name, digest(canonical(text))[:12]),
                  "CLI changed an unbound poll " + name)
        else:
            check(stable(json.loads(reply)) == stable(batch.response(name, batch.FINAL)),
                  "wrong result " + name)
        if store is None:
            repeat = await call(batch.POLL + name)
            check(stable(json.loads(repeat)) == stable(json.loads(reply)), "repeat " + name)


class Peer(batch.Provider):
    def extended(self, path, length):
        server = self.server
        if path == batch.CREATE:
            check(self.command == "POST", "not a create")
            name = list(CASES)[len(server.results)]
            text = CASES[name]
            raw = self.rfile.read(length)
            sent = json.loads(raw)
            wire = parts(sent)["text"]
            labels = re.findall(r"<<ccr:([a-f0-9]+)", wire)
            label = digest(canonical(text))[:12]
            check(labels in ([], [label]), "wrong marker " + name)
            if not server.python and not labels:
                check(raw == json.dumps(request(text), ensure_ascii=False).encode(),
                      "CLI rewrote unbound input " + name)
            try:
                sent_rows = json.loads(wire)
            except ValueError:
                # Upstream may choose a lossless text fold before the array route.
                check(server.python and not labels, "non-array payload " + name)
                sent_rows = []
            rows = json.loads(text)
            indices = iter(range(len(rows)))
            view = [next(i for i in indices if rows[i] == v)
                    for v in (sent_rows[:-1] if labels else sent_rows)]
            if labels:
                dropped = len(rows) - len(view)
                check(dropped > 0 and sent_rows[-1] ==
                      f"… {dropped} more items <<ccr:{label} {dropped}_items_offloaded>>", name)
            server.results[name] = {"create": digest(stable(sent)), "marker": bool(labels),
                                    "indices": view, "replay": None}
            server.calls.append("create:" + name)
            server.current = name
            server.tools = sent["batch"]["input_config"]["requests"]["requests"][0]["request"].get("tools")
            return json.dumps({"name": "batches/" + name}).encode()
        name = server.current
        entry = server.results[name]
        text = CASES[name]
        compact = canonical(text)
        label = digest(compact)[:12]
        if path == batch.POLL + name:
            check(self.command == "GET", "not a poll")
            server.calls.append("poll:" + name)
            if entry["marker"] or not server.python:
                return batch.wire(name, label)
            return json.dumps(batch.response(name, batch.FINAL)).encode()
        check(self.command == "POST" and path == batch.GENERATE and entry["marker"]
              and entry["replay"] is None, "unexpected generation " + name)
        body = json.loads(self.rfile.read(length))
        check(body["contents"][0]["parts"] == [{"text": text}], "initial input " + name)
        check(body["tools"] == server.tools, "tools " + name)
        item = body["contents"][-1]["parts"][0]["functionResponse"]["response"]
        check(stable(item) == stable({"hash": label, "original_content": compact,
                                      "original_item_count": 0}), "recovery " + name)
        entry["replay"] = digest(stable(body))
        server.calls.append("continue:" + name)
        return json.dumps(batch.FINAL).encode()


def capture(args, profile):
    with tempfile.TemporaryDirectory() as home, ThreadingHTTPServer((batch.HOST, 0), Peer) as peer:
        peer.python = profile == "reference"
        peer.failures = peer.defaults = False
        peer.extended = True
        peer.results, peer.calls, peer.errors = {}, [], []
        thread = threading.Thread(target=peer.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            env = batch.environment(home, peer.server_port)
            if peer.python:
                proc = subprocess.run(
                    [sys.executable, "-IB", Path(__file__).resolve(), "--port", str(peer.server_port),
                     "--upstream", args.upstream, "--extras", args.extras],
                    env=env, cwd=home, capture_output=True, timeout=240)
                check(not peer.errors, repr(peer.errors))
                check(proc.returncode == 0 and b"verified-extended" in proc.stdout,
                      "reference did not complete")
            else:
                if profile != "enrolled":
                    env["HEADROOM_GEMINI_BATCH_WIRE_046"] = profile
                batch.rust(args, "extended", env, home, peer.results)
            check(not peer.errors, repr(peer.errors))
            expected = []
            for name in CASES:
                expected += ["create:" + name, "poll:" + name]
                if peer.results[name]["marker"]:
                    expected.append("continue:" + name)
                if not peer.python:
                    expected.append("poll:" + name)
            check(peer.calls == expected, "wrong request order/count")
            return peer.results
        finally:
            peer.shutdown()
            thread.join(5)


def compare(ref, actual, baseline):
    # Lock each case by name and complete parsed requests, not just totals.
    tiny = {f"{mode}-{size}" for size in (3, 5, 7, 8, 9, 10, 11, 12)
            for mode in ("pretty", "compact")}
    blocked = {"pretty-13", "pretty-14", "compact-13", "compact-14", "compact-15"}
    skip = {"identical", "all-events"}
    expected = CASES.keys() - tiny - skip
    check({n for n in ref if ref[n]["marker"]} == expected, "release dispatch changed")
    targets = expected - blocked
    if baseline:
        targets |= skip
    check({n for n in actual if actual[n]["marker"]} == targets, "unexpected CLI dispatch")
    shared = targets & expected
    for name in shared:
        check(actual[name]["replay"] == ref[name]["replay"], "different continuation: " + name)
    exact = {n for n in ref if ref[n]["create"] == actual[n]["create"]}
    expected_equal = {n for n in tiny if n.startswith("compact-")}
    expected_equal |= {"escaped", "unicode"} if baseline else shared
    check(exact == expected_equal, "different creates: " + repr(sorted(exact ^ expected_equal)))
    return {"cases": len(ref), "matched_creates": len(exact),
            "matched_shared_replays": len(shared), "rust_replays": len(targets),
            "reference_replays": len(expected), "reference_only": sorted(expected - targets),
            "rust_only": sorted(targets - expected), "additional_replays_on_repeat": 0,
            "unbound_polls_preserved": len(actual) - len(targets),
            "matched_pretty": sum(n.startswith("pretty-") for n in exact),
            "matched_compact": sum(n.startswith("compact-") for n in exact),
            "matched_edge": sum(not n.startswith(("compact-", "pretty-")) for n in exact),
            "reference_sha256": digest(stable(ref)), "rust_sha256": digest(stable(actual))}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--upstream", type=Path, required=True)
    parser.add_argument("--extras", type=Path, required=True)
    parser.add_argument("--port", type=int, help=argparse.SUPPRESS)
    parser.add_argument("--baseline", action="store_true",
                        help="assert the original 2fc6f26 differences instead")
    args = parser.parse_args()
    args.extras = args.extras.resolve(strict=True)
    args.upstream = args.upstream.resolve(strict=True)
    batch.exercise = run_cases
    if args.port:
        args.stage, args.keys = "extended", "{}"
        asyncio.run(batch.reference(args))
        return
    if not args.candidate:
        parser.error("missing --candidate")
    args.candidate = args.candidate.resolve(strict=True)
    ref = capture(args, "reference")
    reports = {}
    for profile in ("enrolled", "1", "extended"):
        reports[profile] = compare(ref, capture(args, profile), args.baseline)
    check(len({v["rust_sha256"] for v in reports.values()}) == 1, "wire profiles differ")
    print(json.dumps({"baseline": args.baseline, "profiles": reports}, sort_keys=True))


if __name__ == "__main__":
    main()
