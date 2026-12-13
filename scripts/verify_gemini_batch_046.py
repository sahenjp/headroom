"""Offline v0.46 Gemini batch lifecycle differential, Python 3.12.

Run the locked SDK interpreter with -IB, the pinned source, a trusted Rust CLI
and the two wheels in gemini_batch_046_requirements.txt installed separately:
  python -IB scripts/verify_gemini_batch_046.py --candidate /path/headroom \
      --upstream /path/to/v0.46.0 --extras /path/to/gemini-extras

Real v0.46 handlers and real Rust CLI; only the provider is simulated. Compare
file-input forwarding, a successful continuation and the two post-restart
polls. Also compare the complete inline create and continuation JSON for
the single 200-string profile. Not raw HTTP, other compression inputs, file
contents, Python middleware or credentials (Python moves keys into queries).
"""

import argparse
import asyncio
from contextlib import closing
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.metadata
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time

HOST = "127.0.0.1"
MODEL = "gemini-2.5-flash"
CREATE = f"/v1beta/models/{MODEL}:batchGenerateContent"
GENERATE = f"/v1beta/models/{MODEL}:generateContent"
POLL = "/v1beta/batches/"
AUTH = "fake-only-gemini-local"
LISTENER = "fake-local-proxy-token"
FILES = {"batch": {"input_config": {"file_name": "files/local-only"}}}
# Same native string-array profile as tests/test_ccr_batch_processor.py.
RECORDS = json.dumps([
    f"Example {i}: amount={13*i}, owner=record-{i}, unique warehouse reference "
    "and a description of the remaining synthetic inventory."
    for i in range(200)
], indent=2)
INLINE = {"batch": {"input_config": {"requests": {"requests": [{
    "metadata": {"key": "fixture"},
    "request": {"contents": [{"role": "user", "parts": [{"text": RECORDS}]}], "tools": []},
}]}}}}
FINAL = {"candidates": [{"content": {"role": "model", "parts": [{"text": "recovered"}]}}]}
SOURCES = {
    "proxy/server.py": "5eeac576688cf4c97f8f6b2ef90f5ecaf31bcaf055137c06d7fbfe9ad76a186b",
    "ccr/response_handler.py": "e57d0db825d3847cbb028ddb23d27465d1b488f87361bf0199a5648783aa9118",
    "transforms/content_router.py": "ca9c9ee1cae3de0f153cc6c87a917a7cc1f1e87b93822a4654bd432b6a4384bf",
    "proxy/handlers/batch.py": "49bb5f1f448a585dbac3757ac43068076af3eb9c041e63a925d3d7518afdea7c",
    "proxy/handlers/gemini.py": "fc7799df441d4f60ebce760b6be8875a75b922b5b72f6e0a800d2448b1ab9991",
    "ccr/batch_store.py": "e13fd1a5d6db641c3d70022066b6831e2cd47995f4619f1a82397f8de79ba320",
    "ccr/batch_processor.py": "b5c24120f97d935eb20e43951add6c96b1c742555e2be5be74959825d541da64",
}


def check(ok, message):
    if not ok:
        raise ValueError(message)


def response(name, model_reply):
    row = {"metadata": {"key": "fixture"}, "response": model_reply}
    return {"name": f"batches/{name}", "metadata": {"state": "SUCCEEDED", "model": MODEL},
            "response": {"responses": [row]}}


def exercise_result(name, raw):
    payload = json.loads(raw)
    check(payload["name"] == "batches/" + name, "wrong response identity")
    return payload


async def reference(args):
    """Each invocation imports the actual installed handlers in a new process."""
    def guard(event, data):
        if event == "socket.connect":
            check(data[1] == (HOST, args.port), "only fixture connections allowed")
        if event == "socket.getaddrinfo":
            check(data[0] in (HOST, b"127.0.0.1"), "unexpected address")

    sys.addaudithook(guard)
    sdk = importlib.metadata.distribution("headroom-ai")
    check(sdk.version == "0.46.0", "wrong SDK")
    for path, digest in SOURCES.items():
        for base in (args.upstream, sdk.locate_file("")):
            check(hashlib.sha256((base / "headroom" / path).read_bytes()).hexdigest() == digest,
                  f"not the pinned release: {path}")
    sys.path.append(str(args.extras))
    for name, version in (("fastapi", "0.136.3"), ("annotated-doc", "0.0.4")):
        dist = importlib.metadata.distribution(name)
        check(dist.version == version and dist.locate_file("").resolve() == args.extras,
              "wrong extra location or version")

    import httpx
    from starlette.requests import Request
    from headroom.cache.compression_store import CompressionStore, set_request_compression_store
    from headroom.ccr.batch_store import get_batch_context_store
    from headroom.providers.openai import OpenAIProvider
    from headroom.proxy.server import HeadroomProxy, ProxyConfig
    from headroom.transforms.content_router import ContentRouter, ContentRouterConfig
    from headroom.transforms.pipeline import TransformPipeline

    set_request_compression_store(CompressionStore(enable_feedback=False))
    config = ProxyConfig(gemini_api_url=origin(args.port), optimize=True,
                         cache_enabled=False, rate_limit_enabled=False,
                         cost_tracking_enabled=False, log_requests=False,
                         retry_enabled=False, image_optimize=False)
    proxy = HeadroomProxy(config)
    check(proxy.GEMINI_API_URL == origin(args.port), "not a loopback origin")
    proxy.openai_pipeline = TransformPipeline(provider=OpenAIProvider(), transforms=[
        ContentRouter(ContentRouterConfig(skip_user_messages=False, protect_analysis_context=False,
                                         enable_kompress=False, smart_crusher_max_items_after_crush=12,
                                         smart_crusher_with_compaction=False))
    ])
    store = get_batch_context_store()
    stats = await store.stats()
    check(stats["ttl_seconds"] == 86400 and stats["total_contexts"] == 0, "unexpected initial store")

    async def handle(path, body=None):
        messages = iter([{"type": "http.request", "body": body or b"", "more_body": False}])

        async def receive():
            return next(messages, {"type": "http.disconnect"})

        req = Request({"type": "http", "method": "GET" if body is None else "POST",
                       "path": path, "query_string": b"", "scheme": "http",
                       "headers": [(b"content-type", b"application/json"),
                                   (b"x-goog-api-key", AUTH.encode())],
                       "server": (HOST, args.port)}, receive)
        if body is None:
            reply = await proxy.handle_google_batch_results(req, path.removeprefix(POLL))
        else:
            reply = await proxy.handle_google_batch_create(req, MODEL)
        check(reply.status_code == 200, "Python handler failed: " + path)
        return reply.body

    async with httpx.AsyncClient(trust_env=False, timeout=12) as client:
        proxy.http_client = client
        await exercise(handle, args.stage, json.loads(args.keys), store)
    print("verified-" + args.stage)


async def exercise(call, stage, keys, store=None):
    if stage == "create":
        for name, request in [("file", FILES), ("pending", INLINE), ("completed", INLINE)]:
            raw = await call(CREATE, json.dumps(request, indent=1).encode())
            check(exercise_result(name, raw) == {"name": "batches/" + name}, "unexpected create")
            if store is not None:
                ctx = await store.get("batches/" + name)
                check((ctx is None) == (name == "file"), "incorrect batch registration")
        check(await call(POLL + "file") == wire("file"), "file poll changed")
        done = await call(POLL + "completed")
        check(exercise_result("completed", done) == response("completed", FINAL),
              "positive control: eligible retrieval did not complete")
    else:
        for name in ("pending", "completed"):
            check(await call(POLL + name) == wire(name, keys[name]), "restart poll not original bytes")
        if store is not None:
            check((await store.stats())["total_contexts"] == 0, "unexpected recovered context")


def wire(name, key="0123456789abcdef01234567"):
    tool = {"name": "headroom_retrieve", "args": {"hash": key}}
    content = {"role": "model", "parts": [{"functionCall": tool}]}
    return json.dumps(response(name, {"candidates": [{"content": content}]}), indent=1).encode()


def origin(port):
    return f"http://{HOST}:{port}"


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def exchange(self):
        server = self.server
        path, _, query = self.path.partition("?")
        length = int(self.headers.get("Content-Length", "0"))
        check(0 <= length <= 256 * 1024, "bad length")
        check(not self.headers.get("x-headroom-token"), "listener token leaked")
        as_query = server.python and path != GENERATE
        check(query == ("key=" + AUTH if as_query else ""), "wrong query")
        check(self.headers.get("x-goog-api-key") == (None if as_query else AUTH), "wrong key")
        if self.command == "GET":
            name = path.removeprefix(POLL)
            check(path.startswith(POLL) and name in server.created, "wrong poll")
            server.calls.append("poll:" + name)
            return wire(name, server.keys[name]) if name in server.keys else wire(name)
        payload = json.loads(self.rfile.read(length))
        if path == CREATE:
            name = ("file", "pending", "completed")[len(server.created)]
            if name == "file":
                check(payload == FILES, "file reference changed")
            else:
                row = payload["batch"]["input_config"]["requests"]["requests"][0]["request"]
                marker = re.search(r"(?:<<ccr:|Retrieve (?:more|original): hash=)([a-f0-9]{12,24})",
                                   row["contents"][0]["parts"][0]["text"])
                check(marker, "missing marker")
                server.keys[name] = marker.group(1)
                server.creates.append(payload)
                check(row["tools"][0]["functionDeclarations"][0]["name"] == "headroom_retrieve",
                      "no effective retrieval tool")
            server.created.append(name)
            server.calls.append("create:" + name)
            return json.dumps({"name": "batches/" + name}).encode()
        check(path == GENERATE, "unexpected upstream operation")
        data = payload["contents"][-1]["parts"][0]["functionResponse"]["response"]
        text = data["original_content"]
        check(isinstance(text, str) and json.loads(text) == json.loads(RECORDS),
              "wrong recovered records")
        server.exact = text == RECORDS
        server.replay = payload
        server.calls.append("continue")
        return json.dumps(FINAL).encode()

    def handle_one(self):
        self.connection.settimeout(12)
        try:
            raw = self.exchange()
            code = 200
        except Exception as exc:
            self.server.errors.append(str(exc) if type(exc) is ValueError else type(exc).__name__)
            raw, code = b"{}", 400
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    do_POST = do_GET = handle_one


def environment(home, port):
    return dict(PATH=os.defpath, HOME=home, HEADROOM_WORKSPACE_DIR=home, HF_HUB_OFFLINE="1",
                HEADROOM_OFFLINE="1", AWS_EC2_METADATA_DISABLED="true", NO_PROXY=HOST,
                HEADROOM_PROXY_TOKEN=LISTENER, GEMINI_TARGET_API_URL=origin(port),
                HEADROOM_GEMINI_BATCH_CONTINUATION="1", HEADROOM_GEMINI_BATCH_USER_ARRAYS="1",
                OPENAI_TARGET_API_URL=origin(port), ANTHROPIC_TARGET_API_URL=origin(port))


def rust(args, stage, env, home, keys):
    with socket.socket() as reserved:
        reserved.bind((HOST, 0))
        port = reserved.getsockname()[1]

    async def call(path, body=None):
        headers = {"Content-Type": "application/json", "X-Headroom-Token": LISTENER,
                   "X-Goog-Api-Key": AUTH}
        with closing(http.client.HTTPConnection(HOST, port, timeout=15)) as conn:
            conn.request("GET" if body is None else "POST", path, body, headers)
            result = conn.getresponse()
            check(result.status == 200, "CLI request failed: " + path)
            return result.read()

    process = subprocess.Popen([args.candidate, "proxy", "--host", HOST, "--port", str(port)],
                               cwd=home, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        for _ in range(200):
            check(process.poll() is None, "CLI exited before startup")
            try:
                asyncio.run(call("/livez"))
                break
            except (ConnectionRefusedError, ConnectionResetError):
                time.sleep(0.05)
        else:
            raise RuntimeError("CLI startup timeout")
        asyncio.run(exercise(call, stage, keys))
    finally:
        process.terminate()
        try:
            out, err = process.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.communicate()
            raise
    check(process.returncode in (0, -15), "CLI exited abnormally")

    def contents():
        yield out
        yield err
        for p in Path(home).rglob("*"):
            check(not p.is_symlink(), "unexpected workspace link")
            if p.is_file():
                check(p.stat().st_size <= 16 * 1024 * 1024, "unexpected workspace file size")
                yield p.read_bytes()

    for data in contents():
        check(all(s.encode() not in data for s in (RECORDS, LISTENER, AUTH, "owner=record-94")),
              "synthetic context or credentials persisted")


def pair(args, python, *, wire=False):
    with tempfile.TemporaryDirectory() as home, ThreadingHTTPServer((HOST, 0), Provider) as server:
        server.python = python
        server.keys, server.creates = {}, []
        server.calls, server.created, server.errors = [], [], []
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        env = environment(home, server.server_port)
        if wire:
            env["HEADROOM_GEMINI_BATCH_WIRE_046"] = "1"
        expected = ["create:file", "create:pending", "create:completed",
                    "poll:file", "poll:completed", "continue"]
        try:
            for stage in ("create", "recover"):
                if stage == "recover":
                    expected += ["poll:pending", "poll:completed"]
                if python:
                    argv = [sys.executable, "-IB", Path(__file__).resolve(), "--stage", stage,
                            "--upstream", args.upstream, "--extras", args.extras,
                            "--port", str(server.server_port), "--keys", json.dumps(server.keys)]
                    proc = subprocess.run(argv, capture_output=True, cwd=home, env=env, timeout=75)
                    check(not server.errors, repr(server.errors))
                    check(proc.returncode == 0 and b"verified-" + stage.encode() in proc.stdout,
                          "pinned Python callback failed: " + stage)
                else:
                    rust(args, stage, env, home, server.keys)
                check(not server.errors and server.calls == expected, "provider transcript mismatch")
            return server.calls, server.keys, server.exact, server.creates, server.replay
        finally:
            server.shutdown()
            thread.join(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--extras", required=True, type=Path)
    parser.add_argument("--port", type=int, help=argparse.SUPPRESS)
    parser.add_argument("--keys", help=argparse.SUPPRESS)
    parser.add_argument("--stage", choices=["create", "recover"], help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.upstream = args.upstream.resolve(strict=True)
    args.extras = args.extras.resolve(strict=True)
    if args.stage:
        asyncio.run(reference(args))
        return
    if not args.candidate:
        parser.error("missing --candidate")
    args.candidate = args.candidate.resolve(strict=True)
    ref, ref_keys, ref_bytes, creates, replay = pair(args, True)
    rust, rust_keys, rust_bytes, _, _ = pair(args, False)
    wire, keys, exact, sent, continuation = pair(args, False, wire=True)
    check(ref == rust == wire, "different lifecycle")
    compact = json.dumps(json.loads(RECORDS), separators=(",", ":"), ensure_ascii=False)
    alias = hashlib.sha256(compact.encode()).hexdigest()[:12]
    check(keys == ref_keys == {"pending": alias, "completed": alias}, "wire marker mismatch")
    check(not ref_bytes and not exact, "expected compact wire recovery")
    check(rust_bytes and set(rust_keys.values()) == {hashlib.sha256(RECORDS.encode()).hexdigest()[:24]},
          "wire option leaked into the existing array profile")

    # Compare actual parsed provider requests, including tool definition,
    # metadata, unmodified first user turn, result hash and recovery string.
    # Sorting only object keys still distinguishes booleans, numbers, text
    # (including whitespace inside the records string) and list order.
    def stable(obj):
        return json.dumps(obj, sort_keys=True, allow_nan=False, separators=(",", ":"))
    check(len(sent) == 2 and stable(creates) == stable(sent), "inline create JSON differs")
    check(stable(replay) == stable(continuation), "continuation JSON differs")
    contents = continuation["contents"]
    check(contents[0]["parts"][0]["text"] == RECORDS, "initial user input changed")
    recovered = contents[-1]["parts"][0]["functionResponse"]["response"]
    check(recovered["original_content"] == compact and recovered["original_item_count"] == 0,
          "pinned SmartCrusher recovery differs")
    print(json.dumps({"file_passthrough": True, "post_restart_passthrough": True,
                      "same_process_continuation": True, "post_restart_continuations": 0,
                      "ttl_seconds": 86400, "recovered_records": 200,
                      "wire_046": {"create_row_equal": True, "continuation_equal": True,
                                   "same_markers": True, "post_restart_passthrough": True,
                                   "recovered_records": len(json.loads(recovered["original_content"]))},
                      "same_markers": ref_keys == rust_keys,
                      "reference_exact_text": ref_bytes, "candidate_exact_text": rust_bytes,
                      "scope": ("File reference JSON, same-process CCR, post-restart pending and "
                                "completed raw polls. Not compressor or full Python parity.")}))


if __name__ == "__main__":
    main()
