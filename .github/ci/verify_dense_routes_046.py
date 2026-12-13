"""Offline default-dense trial. Prebuilt headroom CLI only, loopback, no worker.

The caller separately runs http_cases() against the pinned official TextCrusher
and compares all six raw fields to the default library. This file independently
checks selection, complete proxy wires and recovery. It does not build anything.
"""

import contextlib
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time


CHAT = "/v1/chat/completions"
ANTHROPIC = "/v1/messages"
RESPONSES = "/v1/responses"
LOCAL = "/v1/compress"
FLAT = "flat-ws"
WRAPPED = "wrapped-ws"
SCALAR = "\U00016ea0"
LOCK = "85fe8ed50e9f6c77f7439e1144a82298ff51e8017c4d3d66d197daf938600251"
WIRE = "fc7b17da5a107eb93441f276d22c417dc062f68b563a4a0b32580b8bf6bea84b"
PLAIN = "0051865b71d68f7ecb444c7462f80e05c54a18dc48b684bd3fdb0b5dae825ff7"


def require(ok, label):
    if not ok:
        raise SystemExit("Dense route check failed: " + label)


def sha(s):
    return hashlib.sha256(s.encode()).hexdigest()


def pinned(path, digest):
    path = Path(path)
    require(path.is_file() and not path.is_symlink(), f"Missing or linked: {path}")
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == digest, f"Unexpected bytes: {path}")
    return data


def http_cases():
    """Three synthetic upstream inputs. Executing this generator performs no I/O."""
    lines = [f"東京 {SCALAR} transit report for route zero。"] + [
        f"記録 {i:02d} from area sector_{i:02d} confirms train status for line_{i:02d}。"
        for i in range(1, 29)]
    long = [f"記録 {i:03d} from sector_{i:03d} reports train status on line_{i:03d}。"
            for i in range(112)]
    source = "1630b1a788400bdd040daa84c9a62a67b65f05d06307204996162d14d6fff988"
    for label, rows, query, keep, before, after in [
        ("mixed-query", lines, SCALAR, [lines[0], *lines[15:]], source,
         "cc9beca4ab0f1aee88dfc89e8a6c7733079ef10a9179bf0f936e51eca6e1553f"),
        ("mixed-empty", lines, "", lines[14:], source,
         "91a58025080d54d525e30f09f30484895f45fd676ea7293ee6d83f06a67cd369"),
        ("mixed-large", long, "", long[56:],
         "495f4b204da3c6105bfba3beff80dde3353a710a391fc0df819120e50eaa3afe",
         "1dd7d57a671227d19649550edb59387b677c481f9773b4a80004bf4c93eca8b0"),
    ]:
        original = " ".join(rows) + "\r\n"
        selected = "\n".join(keep)
        require((sha(original), sha(selected)) == (before, after), label + " drift")
        yield label, dict(content=original, context=query, target_ratio=0.5), selected


def plain():
    path = "adapters/text-crusher-046/tests/fixtures/plain_prose_no_query_197195471bb9.json"
    capture = json.loads(pinned(path, PLAIN))
    inputs = capture["input"]
    require(sha(inputs["content"]) == capture["input_sha256"] and not inputs["context"]
            and inputs["target_ratio"] == 0.5, "plain control")
    return "plain-release", inputs, capture["output"]["compressed"]


def messages(text, query="", name="lookup", anthropic=False):
    if anthropic:
        producer = {"role": "assistant", "content": [
            {"type": "tool_use", "id": "a", "name": name, "input": {}}]}
        output = {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "a", "content": [
                {"type": "text", "text": text}]}]}
    else:
        producer = {"role": "assistant", "tool_calls": [{"type": "function", "id": "a",
                    "function": {"name": name, "arguments": "{}"}}]}
        output = {"role": "tool", "tool_call_id": "a", "content": text}
    return {"messages": [producer, output, *[{"role": "user", "content": "recent"} for _ in range(3)],
                         {"role": "user", "content": query}]}


def wrap(route, payload):
    if route == WRAPPED:
        return {"type": "response.create", "response": payload}
    if route == FLAT:
        return {"type": "response.create", **payload}
    return payload


def payload(w, route, text, query):
    if route in (LOCAL, CHAT, ANTHROPIC):
        return messages(text, query, anthropic=route == ANTHROPIC)
    require(not query, "Responses must use empty context")
    return wrap(route, w["responses"](text))


def encode(obj, compact=False):
    if compact:
        return json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode()
    return json.dumps(obj, indent=1, ensure_ascii=False).encode()


@contextlib.contextmanager
def default_proxy(w, binary, endpoint):
    # Unlike the shared token-mode helper, set neither --mode nor HEADROOM_MODE.
    host = w["HOST"]
    with tempfile.TemporaryDirectory() as home:
        with socket.socket() as reserve:
            reserve.bind((host, 0))
            port = reserve.getsockname()[1]
        env = {"HOME": home, "HEADROOM_PROXY_TOKEN": w["LISTENER"],
               "OPENAI_TARGET_API_URL": endpoint, "ANTHROPIC_TARGET_API_URL": endpoint}
        cmd = [binary, "proxy", "--host", host, "--port", str(port)]
        with subprocess.Popen(cmd, env=env, cwd=home, stderr=subprocess.DEVNULL) as child:
            try:
                for _ in range(200):
                    require(child.poll() is None, "default proxy exited")
                    try:
                        with socket.create_connection((host, port), timeout=1):
                            break
                    except ConnectionRefusedError:
                        time.sleep(0.02)
                else:
                    raise TimeoutError("default proxy did not start")
                yield port, Path(home) / ".headroom" / "ccr_store.db"
            finally:
                child.terminate()
                child.wait(timeout=10)


def send(w, port, route, obj, headers=None):
    raw = encode(obj)
    require(126 <= len(raw) < 65536, "loopback fixture size")
    if route in (WRAPPED, FLAT):
        require(not headers, "WS test does not set additional headers")
        w["expected"].append(("GET", RESPONSES))
        result = w["websocket"](port, raw)
    else:
        if route != LOCAL:
            w["expected"].append(("POST", route))
        result = w["post"](port, route, raw, headers)
    require(w["observed"] == w["expected"], "method, path or forwarding count")
    return result


def entries(w, port, count):
    require(w["local_status"](port, "/v1/retrieve/stats")["entries"] == count, "CCR count")


def stored(db, original, selected, reads):
    key = sha(original)[:24]
    with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        rows = conn.execute("SELECT hash, entry_json FROM ccr_entries").fetchall()
    require(len(rows) == 1 and rows[0][0] == key, "unexpected archive key")
    record = json.loads(rows[0][1])
    require(record["compression_strategy"] == "text_crusher"
            and record["original_content"].encode() == original.encode()
            and record["compressed_content"].encode() == selected.encode()
            and record["retrieval_count"] == reads, "stored bytes, strategy or access count")
    return rows[0][1]


def marked(original, selected):
    key = sha(original)[:24]
    lines = original.count("\n") + 1
    suffix = (f"\n[{len(original.split())} words compressed to {len(selected.split())} "
              f"(from {lines} source {'line' if lines == 1 else 'lines'}). "
              f"Original content preserved. Retrieve more: hash={key}]")
    require(len((selected + suffix).encode()) < len(original.encode()), "inflation")
    return selected + suffix


def positive(w, binary, endpoint, sample, route, *, splice=False, cache=False):
    label, inputs, selected = sample
    original, query = inputs["content"], inputs["context"]
    mode = "cache" if cache else "token"
    tag = f"{label} {route} {mode} {'splice' if splice else 'ordinary'}"
    expected = marked(original, selected)
    settings = {"HEADROOM_RESPONSES_NATIVE_WIRE": "1"} if splice else {}
    # The helper creates a fresh HOME and an allowlisted subprocess environment.
    # No worker, model, proxy overrides from the host, or pre-existing records.
    require(not cache or (not splice and route != LOCAL), "invalid cache case")
    process = default_proxy(w, binary, endpoint) if cache else w["proxy"](binary, endpoint, settings)
    with process as (port, db):
        entries(w, port, 0)
        request = payload(w, route, original, query)
        reply = send(w, port, route, request)
        goal = payload(w, route, expected, query)
        if route == LOCAL:
            parsed = json.loads(reply)
            require(parsed["transforms"] == ["text_crusher"] and parsed["tokens_saved"] > 0
                    and parsed["messages"] == goal["messages"], tag + " local response")
            observed = parsed["messages"][1]["content"]
        else:
            # Ordinary serializer is compact and preserves insertion order.
            # The separate native-wire serializer replaces one string only.
            require(reply == encode(goal, compact=not splice), tag + " outbound bytes")
            parsed = json.loads(reply)
            if route == CHAT:
                observed = parsed["messages"][1]["content"]
            elif route == ANTHROPIC:
                observed = parsed["messages"][1]["content"][0]["content"][0]["text"]
            else:
                observed = (parsed["response"] if route == WRAPPED else parsed)["input"][1]["output"]
        require(observed.encode() == expected.encode(), tag + " selected body and marker")
        entries(w, port, 1)
        stored(db, original, selected, 0)
        # Resolve the actual returned marker, not a separately generated key.
        doc = json.loads(w["post"](port, "/v1/retrieve", observed.encode()))
        require(doc["found"] is True and doc["status"] == "found"
                and doc["hash"] == sha(original)[:24] and doc["retrieval_count"] == 1
                and doc["original_content"].encode() == original.encode(), tag + " retrieval")
        archive = stored(db, original, selected, 1)
        entries(w, port, 1)
        if cache:
            # Cache lineage compares the original history. The repeat and an
            # append-only continuation preserve every byte of the frozen prefix.
            follow = payload(w, route, original, query)
            body = follow["response"] if route == WRAPPED else follow
            history = body["messages"] if route in (CHAT, ANTHROPIC) else body["input"]
            history.append({"role": "user", "content": "next"})
            for repeat in (request, follow):
                require(send(w, port, route, repeat) == encode(repeat), tag + " frozen prefix")
                entries(w, port, 1)
                require(stored(db, original, selected, 1) == archive, tag + " cache rewrite")
    require(w["observed"] == w["expected"], tag + " unexpected local forwarding")


def negatives(w, binary, endpoint, short_case, long_case):
    plain = short_case[1]["content"]
    large = long_case[1]["content"]
    denied = 0

    def unchanged(port, route, body, guard, headers=None):
        nonlocal denied
        require(send(w, port, route, body, headers) == encode(body), route + " " + guard)
        denied += 1

    with w["proxy"](binary, endpoint, {}) as (port, _):
        w["local_status"](port, authorized=False)
        recent = messages(plain)
        recent["messages"].pop()
        failed = messages(plain, anthropic=True)
        failed["messages"][1]["content"][0]["is_error"] = True
        for guard, body in [
            ("read", messages(plain, name="Read")),
            ("recent", recent),
            ("user", {"messages": [{"role": "user", "content": plain}, *w["TAIL"]]}),
            ("short", messages("東京 API。\r\n" * 6)),
            ("error", messages("Error: " + plain)),
            ("protected pointer", messages(plain + "<<ccr:123456789abc>>")),
            ("recovery prompt", messages(plain + "Retrieve more: hash=123456789abc")),
            ("diff prompt", messages(plain + "Retrieve full diff: hash=123456789abc")),
            ("marked context", messages(plain, "Retrieve original: hash=123456789abc")),
            ("oversized context", messages(plain, "x" * 1025)),
            ("structured", messages(plain + ' {"id": 123}')),
            ("tag", messages(plain + " <hidden>opaque</hidden>")),
            ("segment cap", messages("界。 " * 8193)),
        ]:
            unchanged(port, CHAT, body, guard)
        unchanged(port, ANTHROPIC, failed, "tool error")
        for route, item in [(CHAT, messages(plain)), (RESPONSES, w["responses"](large))]:
            for header in ({"X-Headroom-Bypass": "1"}, {"Content-Digest": "guard"}):
                unchanged(port, route, item, "immutable", header)
        over = "界" + "a" * (128 * 1024 - 2)
        require(len(over.encode()) == 128 * 1024 + 1, "content guard fixture")
        for obj in [messages(over), {**messages(plain), "mode": "lossless"}]:
            local = json.loads(w["post"](port, LOCAL, obj))
            require(local["transforms"] == [] and local["messages"] == obj["messages"],
                    "local protection")
            denied += 1
        entries(w, port, 0)
        for text in (plain, large):
            miss = json.loads(w["post"](port, "/v1/retrieve", sha(text)[:24].encode(), status=404))
            require(miss["found"] is False and miss["status"] == "miss", "unexpected recovery")

    for settings in ({}, {"HEADROOM_RESPONSES_NATIVE_WIRE": "1"}):
        with w["proxy"](binary, endpoint, settings) as (port, _):
            read = w["responses"](large)
            read["input"][0]["name"] = "Read"
            failed = w["responses"](large)
            failed["input"][1]["status"] = "failed"
            recent = w["responses"](large)
            recent["input"].pop()
            for route in (RESPONSES, FLAT, WRAPPED):
                for guard, body in [("read", read), ("failed", failed), ("recent", recent),
                                    ("marked", w["responses"](large + "<<ccr:123456789abc>>"))]:
                    unchanged(port, route, wrap(route, body), guard)
                if settings:
                    unchanged(port, route, wrap(route, w["responses"](plain)), "native byte floor")
            entries(w, port, 0)

    for flag in ("--stateless", "--lossless"):
        with w["proxy"](binary, endpoint, {}, flag) as (port, db):
            for route in (CHAT, ANTHROPIC, RESPONSES, FLAT, WRAPPED):
                unchanged(port, route, payload(w, route, large, ""), flag)
            require(not db.exists(), flag + " created an archive")
    require(denied == 57, "negative coverage")
    return denied


def run(binary):
    require(__debug__ and binary.is_file(), "prebuilt CLI and enabled assertions required")
    pinned("Cargo.lock", LOCK)
    helper = "scripts/verify_proxy_046.py"
    pinned(helper, WIRE)
    w = runpy.run_path(helper)
    require(w["HOST"] == "127.0.0.1", "loopback only")
    query, empty, large = list(http_cases())
    require(query[1]["content"] == empty[1]["content"] and query[2] != empty[2],
            "query control")
    w["observed"], w["expected"] = [], []

    class Observed(w["Echo"]):
        def parse_request(self):
            ok = super().parse_request()
            if ok:
                w["observed"].append((self.command, self.path))
            return ok

    with ThreadingHTTPServer((w["HOST"], 0), Observed) as server:
        endpoint = f"http://127.0.0.1:{server.server_port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            denied = negatives(w, binary, endpoint, query, large)
            require(w["observed"] == w["expected"] and len(w["observed"]) == 55,
                    "token controls or local forwarding")
            for case in (query, empty, large, plain()):
                for route in (LOCAL, CHAT, ANTHROPIC):
                    positive(w, binary, endpoint, case, route)
            for route in (RESPONSES, FLAT, WRAPPED):
                positive(w, binary, endpoint, empty, route)
                positive(w, binary, endpoint, large, route)
                positive(w, binary, endpoint, large, route, splice=True)
            for route in (CHAT, ANTHROPIC, RESPONSES, FLAT, WRAPPED):
                sample = query if route in (CHAT, ANTHROPIC) else large
                positive(w, binary, endpoint, sample, route, cache=True)
        finally:
            server.shutdown()
            thread.join(timeout=5)
            require(not thread.is_alive(), "loopback shutdown")
    require(w["observed"] == w["expected"] and len(w["observed"]) == 87, "final path audit")
    print("Default selector without worker: token mode 18/18 ordinary + 3/3 native-wire; "
          f"{denied} token mode controls preserved. Unflagged cache mode: 5/5 cold, "
          "10/10 frozen repeats and continuations. 26/26 exact originals and SQLite 0->1; "
          "87 exact upstream calls, no forwarded local calls.")


if __name__ == "__main__":
    require(len(sys.argv) == 2, "usage: verify_dense_routes_046.py HEADROOM")
    run(Path(sys.argv[1]).resolve(strict=True))
