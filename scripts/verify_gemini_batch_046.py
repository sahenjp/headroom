"""Offline v0.46 Gemini batch lifecycle differential, Python 3.12.

Run the locked SDK interpreter with -IB, the pinned source, a trusted Rust CLI
and the two wheels in gemini_batch_046_requirements.txt installed separately:
  python -IB scripts/verify_gemini_batch_046.py --candidate /path/headroom \
      --upstream /path/to/v0.46.0 --extras /path/to/gemini-extras

Real v0.46 handlers and real Rust CLI; only the provider is simulated. Compare
both the actual batch defaults and the separate opt-in array profiles. Assert
file-input forwarding, a successful continuation and post-restart polls.
Use --errors-only for just the create error and no-retry comparison.
Compare complete parsed create and continuation JSON, including echoed and
non-echoed annotations. Measure expected consent and dispatch differences;
do not interpret a passing probe as overall parity. Not raw HTTP, all inputs,
file contents, middleware or credentials (Python moves keys into queries).
"""

import argparse
import asyncio
from contextlib import closing
from copy import deepcopy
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
    "proxy/helpers.py": "ebb724439b96dffd4153bd0e4ca13b15e461f531b289618b04fa81421004b334",
    "proxy/models.py": "a8726d918412f3f0d17d2f63a3ecb6c89127ae94601be09024506733c0241465",
    "cache/compression_store.py": "d152504af90b674001db371ca9ed462a8959905701d913a4942efd2f21543b80",
    "transforms/pipeline.py": "1fed678b17368a458da667b9f569269f81d5fc13e7bc200da2c5e0ac4f329f69",
    "proxy/server.py": "5eeac576688cf4c97f8f6b2ef90f5ecaf31bcaf055137c06d7fbfe9ad76a186b",
    "ccr/tool_calls.py": "0eedb5ac1b036c3c268a82acbe0c7d110f79f2dcfa61b4fd67eb64fe904c8cd0",
    "ccr/tool_injection.py": "9caae6dfb33b0502f58f492ac4ee5914d04f6c32e060d22bc2d5f482b0f65d84",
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


def stable(obj):
    # Avoid treating booleans as integers. Preserve whitespace within strings.
    return json.dumps(obj, sort_keys=True, allow_nan=False, separators=(",", ":"))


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

    if args.stage == "defaults":
        # This is the release's own pipeline and store, with only the fake
        # provider URL supplied to ProxyConfig. No forced array compression.
        check(not any(k.startswith("HEADROOM_GEMINI_BATCH_") for k in os.environ),
              "batch flags unexpectedly set")
        proxy = HeadroomProxy(ProxyConfig(gemini_api_url=origin(args.port)))
        check(proxy.config.savings_profile is None and proxy.config.compress_user_messages is None
              and proxy.config.ccr_inject_tool and proxy.config.ccr_max_retrieval_rounds == 3,
              "unexpected release batch defaults")
    else:
        # Deliberate, non-default compression settings for the array fixtures.
        set_request_compression_store(CompressionStore(enable_feedback=False))
        config = ProxyConfig(gemini_api_url=origin(args.port), optimize=True,
                             cache_enabled=False, rate_limit_enabled=False,
                             cost_tracking_enabled=False, log_requests=False,
                             retry_enabled=False, image_optimize=False)
        proxy = HeadroomProxy(config)
        proxy.openai_pipeline = TransformPipeline(provider=OpenAIProvider(), transforms=[
            ContentRouter(ContentRouterConfig(skip_user_messages=False, protect_analysis_context=False,
                                             enable_kompress=False, smart_crusher_max_items_after_crush=12,
                                             smart_crusher_with_compaction=False))
        ])
    check(proxy.GEMINI_API_URL == origin(args.port), "not a loopback origin")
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
        if args.stage == "failures":
            return (reply.status_code, reply.body, reply.headers["content-type"],
                    reply.headers.get("retry-after"))
        check(reply.status_code == 200, "Python handler failed: " + path)
        return reply.body

    async with httpx.AsyncClient(trust_env=False, timeout=12) as client:
        proxy.http_client = client
        await exercise(handle, args.stage, json.loads(args.keys), store)
    print("verified-" + args.stage)


def extended_cases():
    # Native fixtures from the release's test_ccr_batch_processor.py, plus
    # combinations probing joins, keyed row order, signatures and repeated calls.
    records = json.dumps([
        f"Record {i}: amount={i*13}, owner=account-{i}, unique source information "
        "with a detailed transaction description." for i in range(200)
    ], indent=2)
    siblings = [{"googleSearch": {}}, {"codeExecution": {}}]
    functions = [{"functionDeclarations": [
        {"name": "lookup", "description": "Look up one record.", "parameters": {"type": "OBJECT"}}
    ]}] + siblings
    policy = ["Warehouse policy.", "Keep identifiers."]

    def row(key="request", text=records, tools=functions, system=None, split=False):
        parts = [{"text": v} for v in (text.splitlines() if split else [text])]
        req = {"contents": [{"role": "user", "parts": parts}]}
        if tools is not None:
            req["tools"] = tools
        if system:
            req["systemInstruction"] = {"parts": [{"text": v} for v in system]}
        return {"metadata": {"key": key}, "request": req}

    packages, shipments, ledger = (records.replace("Record ", kind + " ")
                                   for kind in ("Package", "Shipment", "Ledger"))
    cases = {
        "none": [row(tools=[])], "siblings": [row(tools=siblings)], "functions": [row()],
        "system": [row(system=policy[:1])], "system-parts": [row(system=policy)],
        "user-parts": [row(split=True)],
        "multi": [row(text=packages), row("two", shipments, siblings),
                  row("three", ledger, [], ["Use metric units", "No rounding"])],
        "mixed": [row(), row("two", "Hello.", siblings), row("three", ledger, None)],
        "id": [row()], "signature": [row()], "rounds": [row()],
        "unicode": [row(text=records.replace("Record", "棚卸表"))],
        "labels": [row(tools=None)],
        "labels-echo": [row(text=packages), row("two", "Hello.", siblings),
                        row("three", ledger, [], policy)],
    }
    # The pinned handler copies the whole metadata map on create, but the
    # continuation context and lookup use only metadata.key. Exercise both
    # an upstream that returns only the key and one echoing all annotations.
    cases["labels"][0]["metadata"].update(test_label="example")
    for item, annotations in zip(cases["labels-echo"], [
        dict(label="positive", split="train", fold=0, synthetic=True),
        dict(label="neutral", split="validation", fold=4, synthetic=False),
        dict(test_label="control", split="test", fold=9, synthetic=True),
    ], strict=True):
        item["metadata"].update(annotations)
    # _gemini_contents_to_messages defaults an omitted role to user.
    for name, index in (("unicode", 0), ("multi", 0), ("mixed", 1)):
        del cases[name][index]["request"]["contents"][0]["role"]
    cases["system-parts"][0]["request"]["systemInstruction"]["role"] = "system"
    return cases


EXTENDED = extended_cases()


def final_text(name, key):
    return {"candidates": [{"content": {"role": "model", "parts": [{"text": name + ":" + key}]}}]}


def native_status(name, *, completed=False):
    # Generate the poll from the submitted input, never from a marker the
    # proxy happened to emit. An incorrect hash must cause the test to fail.
    responses = []
    for row in reversed(EXTENDED[name]):
        key = row["metadata"]["key"]
        source = "\n".join(p["text"] for p in row["request"]["contents"][0]["parts"])
        reply = final_text(name, key)
        if not completed and source.startswith("["):
            compact = json.dumps(json.loads(source), separators=(",", ":"), ensure_ascii=False)
            label = hashlib.sha256(compact.encode()).hexdigest()[:12]
            tool = {"name": "headroom_retrieve", "args": {"hash": label}}
            if name in ("id", "signature"):
                tool["id"] = "fixture-1"
            part = {"functionCall": tool}
            if name == "signature":
                part["thoughtSignature"] = "opaque-fixture"
            reply = {"candidates": [{"content": {"role": "model", "parts": [part]}}]}
        metadata = row["metadata"] if name == "labels-echo" else {"key": key}
        responses.append({"metadata": metadata, "response": reply})
    return {"name": "batches/" + name, "metadata": {"state": "SUCCEEDED", "model": MODEL},
            "response": {"responses": responses}}


def default_cases():
    cases = {"protected": deepcopy(INLINE), "files": FILES}
    for name in ("ordinary", "omitted", "multipart", "system", "siblings", "opaque",
                 "typed", "unicode", "mixed", "empty", "unrequested"):
        body = deepcopy(INLINE)
        rows = body["batch"]["input_config"]["requests"]["requests"]
        req = rows[0]["request"]
        turn = req["contents"][0]
        if name == "ordinary":
            turn["parts"] = [{"text": "Hello."}]
        elif name == "omitted":
            del turn["role"]
        elif name == "multipart":
            turn["parts"] = [{"text": line} for line in RECORDS.splitlines()]
        elif name == "system":
            req["systemInstruction"] = {"role": "system", "parts": [{"text": "A."}, {"text": "B."}]}
        elif name == "siblings":
            req["tools"] = deepcopy(EXTENDED["functions"][0]["request"]["tools"])
        elif name == "opaque":
            turn["parts"].append({"inlineData": {"mimeType": "text/plain", "data": "QQ=="}})
        elif name == "typed":
            rows[0]["metadata"].update(test_label="example", split="test", fold=0, synthetic=True)
        elif name == "unicode":
            turn["parts"][0]["text"] = RECORDS.replace("Example", "棚卸表")
        elif name == "mixed":
            rows.append({"metadata": {"key": "sibling"},
                         "request": {"contents": [{"role": "user", "parts": [{"text": "Hello."}]}]}})
        elif name == "empty":
            turn["parts"][0]["text"] = "[]"
        cases[name] = body
    return cases


DEFAULTS = default_cases()


def default_result(name):
    if name == "unrequested":
        return wire(name)
    answer = response(name, FINAL)
    if name == "mixed":
        answer["response"]["responses"].append({"metadata": {"key": "sibling"}, "response": FINAL})
    return json.dumps(answer, indent=1).encode()


# af9f752 handlers/batch.py: handle_google_batch_create, plus
# helpers.invalid_request_body_message. Never expose decoder details.
MALFORMED = (b"", b" ", b"{", b'{"synthetic-decoder-data":}', b'{"a":1,}', b"{}{}", b"not-json")
NON_OBJECT = (b"null", b"[]", b"true", b"false", b"123", b'"synthetic-decoder-data"')
NON_UTF8 = (bytes([255]), b'{"a":"' + bytes([192, 128]) + b'"}')
REMOTE = ("abort", "bound-abort", "provider-400", "provider-429", "provider-500", "provider-503")


def error_bytes(code, message, status):
    return json.dumps({"error": {"code": code, "message": message, "status": status}},
                      separators=(",", ":")).encode()


def provider_error(code):
    # Deliberately different from a local error, including whitespace.
    return (code, json.dumps({"provider": code}, indent=1).encode(), "application/json",
            "1" if code == 429 else None)


async def exercise_failures(call):
    for cases, reason in ((MALFORMED, "malformed JSON"), (NON_OBJECT, "must be a JSON object"),
                          (NON_UTF8, "not valid UTF-8 (possibly compressed?)")):
        expected = error_bytes(400, "Invalid request body: " + reason, "INVALID_ARGUMENT")
        for body in cases:
            check(await call(CREATE, body) == (400, expected, "application/json", None),
                  "unexpected create validation error: " + reason)
    for name in REMOTE:
        case = deepcopy(INLINE if name == "bound-abort" else DEFAULTS["ordinary"])
        case["batch"]["display_name"] = name
        got = await call(CREATE, json.dumps(case, indent=1).encode())
        if name.endswith("abort"):
            expected = error_bytes(500, "Failed to forward batch request", "INTERNAL")
            check(got == (500, expected, "application/json", None), "incorrect transport failure")
        else:
            check(got == provider_error(int(name.split("-")[1])), "changed provider failure")


async def exercise(call, stage, keys, store=None):
    if stage == "failures":
        await exercise_failures(call)
        return
    if stage == "defaults":
        for name, body in DEFAULTS.items():
            raw = await call(CREATE, json.dumps(body, indent=1).encode())
            check(exercise_result(name, raw) == {"name": "batches/" + name}, "wrong default create")
            got = await call(POLL + name)
            result = exercise_result(name, got)
            expected = response(name, FINAL) if store is not None and name == "unrequested" else (
                json.loads(default_result(name)))
            check(stable(result) == stable(expected), "unexpected default poll: " + name)
            if store is None:
                check(got == default_result(name), "default CLI changed poll bytes")
        return
    if stage in ("extended", "enrolled"):
        displays = {"unicode": "倉庫 12", "multi": "inventory", "labels": "Report"}
        for name, rows in EXTENDED.items():
            request = {"batch": {"input_config": {"requests": {"requests": rows}}}}
            if name in displays:
                request["batch"]["display_name"] = displays[name]
            raw = await call(CREATE, json.dumps(request, ensure_ascii=False).encode())
            check(exercise_result(name, raw) == {"name": "batches/" + name}, "bad native create")
            if store is not None and name in ("labels", "labels-echo"):
                ctx = await store.get("batches/" + name)
                check(ctx is not None and set(ctx.requests) == {r["metadata"]["key"] for r in rows}
                      and all(not r.extras for r in ctx.requests.values()),
                      "unexpected release context for annotations")
            got = await call(POLL + name)
            if stage == "enrolled" and name in ("user-parts", "rounds"):
                check(got == json.dumps(native_status(name)).encode(),
                      "multipart input or exhausted round cap did not pass through")
                continue
            result = exercise_result(name, got)
            check(stable(result) == stable(native_status(name, completed=True)),
                  "incorrect native result: " + name)
        return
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
        if server.failures:
            check(path == CREATE and self.command == "POST", "unexpected call in failure probe")
            data = json.loads(self.rfile.read(length))
            name = data["batch"]["display_name"]
            check(name == REMOTE[len(server.calls)], "duplicate or out-of-order failure")
            server.calls.append(name)
            server.creates.append(data)
            if name.endswith("abort"):
                # Consume the entire request, then close before sending
                # headers: a repeat could duplicate a processed request.
                return None
            return provider_error(int(name.split("-")[1]))
        if server.defaults:
            if self.command == "GET":
                name = server.created[-1]
                check(path == POLL + name, "wrong default poll")
                server.calls.append("poll:" + name)
                return default_result(name)
            raw = self.rfile.read(length)
            if path == CREATE:
                name = list(DEFAULTS)[len(server.created)]
                if not server.python:
                    check(raw == json.dumps(DEFAULTS[name], indent=1).encode(),
                          "unexpected default CLI rewrite: " + name)
                server.creates.append(json.loads(raw))
                server.created.append(name)
                server.calls.append("create:" + name)
                return json.dumps({"name": "batches/" + name}).encode()
            check(server.python and server.created[-1] == "unrequested" and path == GENERATE,
                  "unexpected default continuation")
            server.replay.append(json.loads(raw))
            server.calls.append("continue:unrequested")
            return json.dumps(FINAL).encode()
        if server.extended:
            return self.extended(path, length)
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

    def extended(self, path, length):
        server = self.server
        if self.command == "GET":
            name = server.created[-1]
            check(path == POLL + name and not server.pending, "out of order poll")
            status = native_status(name)
            for row in status["response"]["responses"]:
                parts = row["response"]["candidates"][0]["content"]["parts"]
                if "functionCall" in parts[0]:
                    if server.enrolled and name == "user-parts":
                        continue
                    rounds = 3 if name == "rounds" and not server.enrolled else 1
                    server.pending.extend([row] * rounds)
            server.calls.append("poll:" + name)
            return json.dumps(status).encode()
        body = json.loads(self.rfile.read(length))
        if path == CREATE:
            name = list(EXTENDED)[len(server.created)]
            check(not server.pending, "missing native continuations")
            rows = body["batch"]["input_config"]["requests"]["requests"]
            check(stable([r["metadata"] for r in rows]) ==
                  stable([r["metadata"] for r in EXTENDED[name]]), "row annotations changed")
            server.created.append(name)
            server.calls.append("create:" + name)
            server.creates.append(body)
            return json.dumps({"name": "batches/" + name}).encode()
        check(path == GENERATE and server.pending, "unexpected native continuation")
        check("metadata" not in body, "row metadata leaked into continuation")
        row = server.pending.pop(0)
        name = server.created[-1]
        key = row["metadata"]["key"]
        submitted = next(r["request"] for r in EXTENDED[name] if r["metadata"]["key"] == key)
        source = "\n".join(v["text"] for v in submitted["contents"][0]["parts"])
        check(body["contents"][0]["parts"] == [{"text": source}], "wrong native input")
        sent = server.creates[-1]["batch"]["input_config"]["requests"]["requests"]
        effective = next(r["request"] for r in sent if r["metadata"]["key"] == key)
        check(body["tools"] == effective["tools"], "effective tools did not survive")
        response = body["contents"][-1]["parts"][0]["functionResponse"]["response"]
        compact = json.dumps(json.loads(source), separators=(",", ":"), ensure_ascii=False)
        check(response == {"hash": hashlib.sha256(compact.encode()).hexdigest()[:12],
                           "original_content": compact, "original_item_count": 0},
              "native recovery was not bound to the requested row")
        server.replay.append(body)
        server.calls.append("continue:" + name + ":" + key)
        again = name == "rounds" and (server.enrolled or server.pending)
        return json.dumps(row["response"] if again else final_text(name, key)).encode()

    def handle_one(self):
        self.connection.settimeout(12)
        retry = None
        try:
            raw, code = self.exchange(), 200
            if self.server.failures:
                if raw is None:
                    self.close_connection = True
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                code, raw, _, retry = raw
        except Exception as exc:
            self.server.errors.append(str(exc) if type(exc) is ValueError else type(exc).__name__)
            raw, code = b"{}", 400
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        if retry:
            self.send_header("Retry-After", retry)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    do_POST = do_GET = handle_one


def environment(home, port):
    return dict(PATH=os.defpath, HOME=home, HEADROOM_WORKSPACE_DIR=home, HF_HUB_OFFLINE="1",
                HEADROOM_OFFLINE="1", AWS_EC2_METADATA_DISABLED="true", NO_PROXY=HOST,
                OMP_NUM_THREADS="1", OPENBLAS_NUM_THREADS="1", MKL_NUM_THREADS="1",
                TOKENIZERS_PARALLELISM="false", RAYON_NUM_THREADS="1",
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
            if stage == "failures" and path == CREATE:
                return (result.status, result.read(), result.getheader("content-type"),
                        result.getheader("retry-after"))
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
        check(all(s.encode() not in data for s in (RECORDS, LISTENER, AUTH, "owner=record-94",
                                                    "owner=account-94", "opaque-fixture",
                                                    "test_label", "labels-echo", "synthetic-decoder-data")),
              "synthetic context or credentials persisted")


def pair(args, python, profile="arrays"):
    # "arrays" + "enrolled": exactly the two existing batch switches.
    # No wire option or round override. "defaults": neither switch.
    check(profile in ("defaults", "arrays", "legacy", "strict", "enrolled", "extended", "failures"),
          "unknown batch profile")
    native = profile in ("enrolled", "extended")
    defaults = profile == "defaults"
    failures = profile == "failures"
    check(not python or profile in ("defaults", "arrays", "extended", "failures"),
          "wrong reference profile")
    with tempfile.TemporaryDirectory() as home, ThreadingHTTPServer((HOST, 0), Provider) as server:
        server.python = python
        server.extended = native
        server.enrolled = profile == "enrolled"
        server.defaults = defaults
        server.failures = failures
        server.pending, server.replay, server.exact = [], [], None
        server.keys, server.creates = {}, []
        server.calls, server.created, server.errors = [], [], []
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        env = environment(home, server.server_port)
        if profile in ("strict", "legacy"):
            env["HEADROOM_GEMINI_BATCH_WIRE_046"] = "1" if profile == "strict" else "0"
        expected = ["create:file", "create:pending", "create:completed",
                    "poll:file", "poll:completed", "continue"]
        if profile == "extended":
            env["HEADROOM_GEMINI_BATCH_WIRE_046"] = "extended"
            env["HEADROOM_GEMINI_BATCH_MAX_ROUNDS"] = "3"
        if defaults:
            env = {k: v for k, v in env.items() if not k.startswith("HEADROOM_GEMINI_BATCH_")}
        if profile in ("arrays", "enrolled", "failures"):
            check({k: v for k, v in env.items() if k.startswith("HEADROOM_GEMINI_BATCH_")} ==
                  {"HEADROOM_GEMINI_BATCH_CONTINUATION": "1", "HEADROOM_GEMINI_BATCH_USER_ARRAYS": "1"},
                  "not a two-switch test")
        try:
            stages = (profile,) if defaults or native or failures else ("create", "recover")
            for stage in stages:
                if stage == "recover":
                    expected += ["poll:pending", "poll:completed"]
                if python:
                    argv = [sys.executable, "-IB", Path(__file__).resolve(), "--stage", stage,
                            "--upstream", args.upstream, "--extras", args.extras,
                            "--port", str(server.server_port), "--keys", json.dumps(server.keys)]
                    # The native matrix executes 14 handler pairs, including
                    # three rounds. Keep its timeout bounded independently of
                    # the much smaller restart probes on shared CI runners.
                    proc = subprocess.run(argv, capture_output=True, cwd=home, env=env,
                                          timeout=180 if native or defaults else 120)
                    check(not server.errors, repr(server.errors))
                    check(proc.returncode == 0 and b"verified-" + stage.encode() in proc.stdout,
                          "pinned Python callback failed: " + stage)
                else:
                    rust(args, stage, env, home, server.keys)
                check(not server.errors and not server.pending, "provider transcript incomplete")
                if failures:
                    check(server.calls == list(REMOTE), "wrong create count or extra request")
                elif not native and not defaults:
                    check(server.calls == expected, "provider transcript mismatch")
            return server.calls, server.keys, server.exact, server.creates, server.replay
        finally:
            server.shutdown()
            thread.join(timeout=5)


def compare_failures(args):
    # The configured Python pipeline disables automatic create retries.
    # A default deployment can retry; matching its POST count is not a goal.
    ref = pair(args, True, "failures")
    cli = pair(args, False, "failures")
    check(stable(ref[3]) == stable(cli[3]) and len(cli[3]) == len(REMOTE),
          "wrong submitted creates in failure tests")
    check(not ref[4] and not cli[4], "unexpected continuation after failure")
    return {"malformed": len(MALFORMED), "non_object": len(NON_OBJECT),
            "non_utf8": len(NON_UTF8), "pre_header_abort": 2, "provider_passthrough": 4,
            "create_attempts": len(cli[0]), "continuations": len(cli[4]), "retries": 0}


def compare_defaults(args):
    ref = pair(args, True, "defaults")
    cli = pair(args, False, "defaults")
    # Nothing in this matrix was actually compressed. Include an unsolicited
    # recovery for a marker never issued by the proxy. Mirroring the release's
    # POST here would add a billable call even without operator consent.
    events = [op + ":" + name for name in DEFAULTS for op in ("create", "poll")]
    check(cli[0] == events and ref[0] == events + ["continue:unrequested"],
          "default call sequence changed")
    check(len(cli[3]) == len(ref[3]) == len(DEFAULTS) == 13, "missing default creates")
    changed = []
    for name, sent, original in zip(DEFAULTS, ref[3], cli[3], strict=True):
        check(stable(original) == stable(DEFAULTS[name]), "CLI default create changed")
        expected = deepcopy(original)
        if name in ("omitted", "multipart", "system"):
            req = expected["batch"]["input_config"]["requests"]["requests"][0]["request"]
            turn = req["contents"][0]
            if name == "omitted":
                turn["role"] = "user"
            elif name == "multipart":
                turn["parts"] = [{"text": RECORDS}]
            else:
                req["systemInstruction"] = {"parts": [{"text": "A.\nB."}]}
        check(stable(sent) == stable(expected), "unexpected default reference: " + name)
        if stable(sent) != stable(original):
            changed.append(name)
    check(changed == ["omitted", "multipart", "system"], "default matrix changed")
    submitted = INLINE["batch"]["input_config"]["requests"]["requests"][0]["request"]
    call = json.loads(wire("unrequested"))["response"]["responses"][0]["response"]
    error = {"error": "Entry not found (CCR TTL: 1800 seconds)", "hash": "0123456789abcdef01234567",
             "status": "missing", "ttl_seconds": 1800}
    reply = {"role": "user", "parts": [{"functionResponse": {
        "name": "headroom_retrieve", "response": error}}]}
    expected = {"contents": [submitted["contents"][0], call["candidates"][0]["content"], reply]}
    check(not cli[4] and stable(ref[4]) == stable([expected]), "unexpected unsolicited recovery")
    return {"creates": len(DEFAULTS), "polls": len(DEFAULTS), "create_differences": changed,
            "matched_creates": len(DEFAULTS) - len(changed), "matched_polls": len(DEFAULTS) - 1,
            "candidate_continuations": len(cli[4]), "reference_continuations": len(ref[4])}


def compare_enrolled(args, reference):
    """Compare the same matrix with only CONTINUATION and USER_ARRAYS set."""
    cli = pair(args, False, "enrolled")
    # No multipart enrollment or extra turns unless explicitly authorized.
    # Assert exactly which creates, polls and POSTs differ, not just totals.
    expected_calls, expected_posts = [], []
    posts = iter(reference[4])
    for event in reference[0]:
        if event.startswith("continue:"):
            body = next(posts)
            if event.startswith("continue:user-parts:") or (
                    event.startswith("continue:rounds:") and event in expected_calls):
                continue
            expected_posts.append(body)
        expected_calls.append(event)
    check(next(posts, None) is None and cli[0] == expected_calls and len(cli[0]) == 45,
          "wrong two-switch transcript")
    for name, ref, actual in zip(EXTENDED, reference[3], cli[3], strict=True):
        if name == "user-parts":
            expected = {"batch": {"input_config": {"requests": {"requests": EXTENDED[name]}}}}
            check(stable(actual) != stable(ref), "multipart consent difference disappeared")
        else:
            expected = ref
        check(stable(actual) == stable(expected), "two-switch create changed: " + name)
    check(len(cli[4]) == 17 and stable(cli[4]) == stable(expected_posts),
          "two-switch continuation JSON differs")
    return {"creates": len(cli[3]), "polls": len(EXTENDED), "continuations": len(cli[4]),
            "matched_creates": len(cli[3]) - 1, "matched_polls": len(EXTENDED) - 2,
            "unresolved": ["user-parts", "rounds"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--extras", required=True, type=Path)
    parser.add_argument("--port", type=int, help=argparse.SUPPRESS)
    parser.add_argument("--keys", help=argparse.SUPPRESS)
    parser.add_argument("--errors-only", action="store_true")
    parser.add_argument("--stage", choices=["create", "recover", "extended", "defaults", "failures"],
                        help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.upstream = args.upstream.resolve(strict=True)
    args.extras = args.extras.resolve(strict=True)
    if args.stage:
        asyncio.run(reference(args))
        return
    if not args.candidate:
        parser.error("missing --candidate")
    args.candidate = args.candidate.resolve(strict=True)
    failures = compare_failures(args)
    if args.errors_only:
        print(json.dumps(failures))
        return
    ref, ref_keys, ref_bytes, creates, replay = pair(args, True)
    rust, rust_keys, rust_bytes, enrolled, resumed = pair(args, False)
    wire, keys, exact, sent, continuation = pair(args, False, "strict")
    legacy, legacy_keys, raw, _, old_reply = pair(args, False, "legacy")
    check(ref == rust == wire == legacy, "different lifecycle")
    compact = json.dumps(json.loads(RECORDS), separators=(",", ":"), ensure_ascii=False)
    alias = hashlib.sha256(compact.encode()).hexdigest()[:12]
    check(keys == ref_keys == rust_keys == {"pending": alias, "completed": alias},
          "wire marker mismatch")
    check(ref_bytes is False and exact is False and rust_bytes is False,
          "expected compact wire recovery")
    full = hashlib.sha256(RECORDS.encode()).hexdigest()[:24]
    old_result = old_reply["contents"][-1]["parts"][0]["functionResponse"]["response"]
    check(raw is True and legacy_keys == {"pending": full, "completed": full}
          and stable(old_result) == stable({"hash": full, "original_content": RECORDS,
                                            "original_item_count": 200}),
          "explicit legacy wire profile changed")

    # Compare actual parsed provider requests, including tool definition,
    # metadata, unmodified first user turn, result hash and recovery string.
    # Sorting only object keys still distinguishes booleans, numbers, text
    # (including whitespace inside the records string) and list order.
    check(len(sent) == 2 and stable(creates) == stable(sent) == stable(enrolled),
          "inline create JSON differs")
    check(stable(replay) == stable(continuation) == stable(resumed), "continuation JSON differs")
    contents = continuation["contents"]
    check(contents[0]["parts"][0]["text"] == RECORDS, "initial user input changed")
    recovered = contents[-1]["parts"][0]["functionResponse"]["response"]
    check(recovered["original_content"] == compact and recovered["original_item_count"] == 0,
          "pinned SmartCrusher recovery differs")
    upstream = pair(args, True, "extended")
    candidate = pair(args, False, "extended")
    check(upstream[0] == candidate[0] and len(upstream[0]) == 48, "extended transcript differs")
    check(len(upstream[3]) == 14 and stable(upstream[3]) == stable(candidate[3]),
          "extended create JSON differs")
    check(len(upstream[4]) == 20 and stable(upstream[4]) == stable(candidate[4]),
          "extended continuation JSON differs")
    matrix = compare_enrolled(args, upstream)
    defaults = compare_defaults(args)
    print(json.dumps({"file_passthrough": True, "post_restart_passthrough": True,
                      "zero_configuration": defaults, "configured_create_errors": failures,
                      "two_switch_arrays": {"create_row_equal": True, "continuation_equal": True,
                                            "marker_length": len(alias), "matrix": matrix},
                      "legacy_wire": {"marker_length": len(full), "exact_text": raw,
                                      "item_count": old_result["original_item_count"]},
                      "same_process_continuation": True, "post_restart_continuations": 0,
                      "ttl_seconds": 86400, "recovered_records": 200,
                      "wire_046": {"create_row_equal": True, "continuation_equal": True,
                                   "extended": {"creates": len(candidate[3]), "polls": len(EXTENDED),
                                                "continuations": len(candidate[4])},
                                   "same_markers": True, "post_restart_passthrough": True,
                                   "recovered_records": len(json.loads(recovered["original_content"]))},
                      "same_markers": ref_keys == rust_keys,
                      "reference_exact_text": ref_bytes, "candidate_exact_text": rust_bytes,
                      "scope": ("Separate batch defaults from two-switch arrays, strict, extended "
                                "and legacy wire profiles. Not full pipeline or cloud parity.")}))


if __name__ == "__main__":
    main()
