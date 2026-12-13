"""Offline Linux proxy check. Executes trusted local binaries and a Rust rlib.

Compare selected tool-result prose to the v0.46.0 Rust oracle, not to the
candidate's own preview. Verify the port's SHA-256 CCR pointer separately.
"""

import argparse
import contextlib
import hashlib
import json
from pathlib import Path
import runpy
import shutil
import sqlite3
import tempfile
import threading
from http.server import ThreadingHTTPServer

HERE = Path(__file__).resolve().parent
CHECK = runpy.run_path(str(HERE / "verify.py"))
WIRE = runpy.run_path(str(HERE.parents[1] / "scripts/verify_proxy_046.py"))
proxy, post = WIRE["proxy"], WIRE["post"]
FLAG = "HEADROOM_TEXT_CRUSHER_046"
CHAT = "/v1/chat/completions"
STRATEGY = "text_crusher_046"


def chat(content, query="", name="lookup"):
    return {"messages": [
        {"role": "assistant", "tool_calls": [{"type": "function", "id": "a",
            "function": {"name": name, "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "a", "content": content},
        *WIRE["TAIL"][:3], {"role": "user", "content": query},
    ]}


def anthropic(content, query=""):
    return {"messages": [
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "a", "name": "lookup", "input": {}}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "a", "content": [
                {"type": "text", "text": content}]}]},
        *WIRE["TAIL"][:3], {"role": "user", "content": query},
    ]}


def verify_saved(port, db, original, selected):
    key = hashlib.sha256(original.encode()).hexdigest()[:24]
    pointer = f"<<ccr:{key}>>"
    record = json.loads(post(port, "/v1/retrieve", pointer.encode()))
    assert record["found"] and record["original_content"] == original
    with contextlib.closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as store:
        row, = store.execute("SELECT entry_json FROM ccr_entries WHERE hash=?", (key,)).fetchone()
        saved = json.loads(row)
        assert saved["compression_strategy"] == STRATEGY and saved["compressed_content"] == selected
    return f"{selected}\n{pointer}"


def passthrough(port, path, payload, headers=None):
    raw = json.dumps(payload, indent=1).encode()
    assert post(port, path, raw, headers) == raw, (path, "changed protected bytes")


def guards(binary, upstream, env, text):
    payload = chat(text)
    with proxy(binary, upstream, env) as (port, _):
        WIRE["local_status"](port, authorized=False)
        for header in [{"X-Headroom-Bypass": "1"}, {"Content-Digest": "guard"}]:
            passthrough(port, CHAT, payload, header)
        producer, output, *tail = payload["messages"]
        for data in [
            {"messages": [output, producer, *tail]},
            {"messages": [producer, output, output, *tail]},
            {"messages": [{**producer, "status": "failed"}, output, *tail]},
            {"messages": [producer, {**output, "error": "failed"}, *tail]},
            {"messages": payload["messages"][1:]},  # producer unknown
            {"messages": payload["messages"][:-1]},  # recent
            {"messages": [chat(text, name="Read")["messages"][0], *payload["messages"]]},
            chat(text, name="mcp__files__Read"), chat(text, name="headroom_retrieve"),
            chat(text, "x" * 1025), chat("Error: " + text), chat("<<ccr:123456789abc>> " + text),
            chat(json.dumps({"result": text})), chat(text + ' {"id": 123}'),
            chat(text + " <hidden>opaque</hidden>"),
        ]:
            passthrough(port, CHAT, data)
        failure = anthropic(text)
        producer, output, *tail = failure["messages"]
        for items in ([output, producer, *tail], [producer, output, output, *tail],
                      [{**producer, "error": "failed"}, output, *tail]):
            passthrough(port, "/v1/messages", {"messages": items})
        failure["messages"][1]["content"][0]["is_error"] = True
        passthrough(port, "/v1/messages", failure)
        denied = chat(text)
        denied["messages"][1]["is_error"] = True
        passthrough(port, CHAT, denied)
        assert not json.loads(post(port, "/v1/compress", {**payload, "mode": "lossless"}))["transforms"]
        assert WIRE["local_status"](port, "/v1/retrieve/stats")["entries"] == 0

    # A failed opt-in must not silently select the old lossy compressor.
    for settings, flags in [
        ({**env, FLAG + "_BIN_SHA256": "0" * 64}, []),
        ({FLAG: "1"}, []), ({**env, "HEADROOM_KOMPRESS_NATIVE": "1"}, []),
        (env, ["--stateless"]), (env, ["--lossless"]),
        (env, ["--protect-tool-results", "lookup"]),
    ]:
        with proxy(binary, upstream, settings, *flags) as (port, _):
            for _ in range(2):
                passthrough(port, CHAT, payload)

    # Group-writable executable: refuse launch, then stay disabled after
    # permissions change. A new listener is required to clear this failure.
    staged = Path(env[FLAG + "_BIN"])
    with proxy(binary, upstream, env) as (port, _):
        staged.chmod(0o720)
        passthrough(port, CHAT, payload)
        staged.chmod(0o700)
        passthrough(port, CHAT, payload)
        assert WIRE["local_status"](port, "/v1/retrieve/stats")["entries"] == 0
    with proxy(binary, upstream, {**env, FLAG: "0"}) as (port, _):
        record = json.loads(post(port, "/v1/compress", payload))
        assert record["transforms"] == ["text_crusher"]
    print("protection, default, lossless, stateless, disabled and unavailable-worker checks passed")


def compare(binary, upstream, env, oracle, pinned, worker):
    def selected(data):
        return CHECK["PROBE"]["invoke"](oracle, "text_crusher", data)[0]["compressed"]

    plain = pinned["input"]["content"]
    with proxy(binary, upstream, env) as (port, db):
        result = json.loads(post(port, "/v1/compress", chat(plain)))
        assert result["transforms"] == [STRATEGY]
        expected = verify_saved(port, db, plain, pinned["output"]["compressed"])
        assert result["messages"] == chat(expected)["messages"]

        # A new process per request could not use a missing executable.
        parked = worker.with_suffix(".parked")
        worker.rename(parked)
        count = 0
        for label, data in CHECK["generated"]():
            if not label.endswith(("/31/0.5", "/48/0.5")):
                continue
            text, query = data["content"], data["context"]
            short = selected(data)
            assert short != text
            result = json.loads(post(port, CHAT, chat(text, query)))
            expected = verify_saved(port, db, text, short)
            assert result == chat(expected, query), label
            actual = json.loads(post(port, "/v1/messages", anthropic(text, query)))
            assert actual == anthropic(expected, query), label
            verify_saved(port, db, text, short)
            count += 1
        assert count == 16
        parked.rename(worker)
    print("1 pinned local compression + 16 oracle inputs x 2 HTTP wires; one worker, exact CCR recovery")

    large = "\n".join([plain] * 3)
    short = selected({"content": large, "context": "", "target_ratio": 0.5})
    request = WIRE["responses"](large)
    frame = {"type": "response.create", "response": request}
    for flag in ["0", "1"]:
        profile = {**env, FLAG + "_RESPONSES": "1", "HEADROOM_RESPONSES_NATIVE_WIRE": flag}
        with proxy(binary, upstream, profile) as (port, db):
            unknown = {"input": request["input"][1:]}
            passthrough(port, "/v1/responses", unknown)
            raw = json.dumps(unknown).encode()
            assert WIRE["websocket"](port, raw) == raw
            producer, output, *tail = request["input"]
            for items in (
                [output, producer, *tail], [producer, output, output, *tail],
                [{**producer, "status": "failed"}, output, *tail],
                [producer, {**output, "is_error": "true"}, *tail],
                [producer, {**output, "output": [
                    {"type": "output_text", "text": large, "is_error": True}]}, *tail],
            ):
                raw = json.dumps({"input": items}, indent=1).encode()
                assert post(port, "/v1/responses", raw) == raw
                assert WIRE["websocket"](port, raw) == raw
            assert WIRE["local_status"](port, "/v1/retrieve/stats")["entries"] == 0
            result = json.loads(post(port, "/v1/responses", request))
            expected = WIRE["responses"](verify_saved(port, db, large, short))
            assert result == expected
            response = WIRE["websocket"](port, json.dumps(frame).encode())
            assert json.loads(response) == {**frame, "response": expected}
            verify_saved(port, db, large, short)
    print("Responses: both HTTP and WebSocket serialization profiles compared to oracle; recovery verified")


def main():
    if not __debug__:
        raise RuntimeError("verification requires assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("upstream", "reference_rlib", "binary", "worker"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    fixtures = dict(CHECK["verify_source"](args.upstream.resolve(strict=True)))
    pinned = fixtures["plain_prose_no_query_197195471bb9"]
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory() as folder:
        oracle = Path(folder) / "reference"
        CHECK["PROBE"]["compile_probe"](args.reference_rlib, oracle, True)
        worker = Path(folder) / "headroom-text-046"
        shutil.copyfile(args.worker, worker)
        worker.chmod(0o700)
        env = {FLAG: "1", FLAG + "_BIN": str(worker), FLAG + "_BIN_SHA256": CHECK["digest"](worker)}
        with ThreadingHTTPServer((WIRE["HOST"], 0), WIRE["Echo"]) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            endpoint = f"http://127.0.0.1:{server.server_port}"
            try:
                guards(binary, endpoint, env, pinned["input"]["content"])
                compare(binary, endpoint, env, oracle, pinned, worker)
            finally:
                server.shutdown()
                thread.join(timeout=5)


if __name__ == "__main__":
    main()
