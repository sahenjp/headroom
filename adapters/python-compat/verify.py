"""Run as: python3 -E -s -B verify.py /path/to/headroom [--frameworks]."""

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.metadata import version
from pathlib import Path

from headroom_rust_compat import CompressionMiddleware, HeadroomCallback, RustCompressor, optimize_messages

ROWS = [{"id": i, "status": "正常", "amount": i / 4} for i in range(140)]
RAW = json.dumps(ROWS, ensure_ascii=False)
TAIL = [{"role": "user", "content": str(i)} for i in range(4)]
BLOCKED = []


def messages(anthropic=False):
    if anthropic:
        return [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "list_rows", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": RAW},
                                         {"type": "text", "text": "unchanged"}]},
            *TAIL,
        ]
    return [
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "c1", "type": "function", "function": {"name": "list_rows", "arguments": "{}"}}
        ]},
        {"role": "tool", "tool_call_id": "c1", "content": RAW},
        *TAIL,
    ]


def audit(event, args):
    if event in {"socket.connect", "socket.sendto", "socket.getaddrinfo", "socket.gethostbyname"}:
        target = args[1] if event in {"socket.connect", "socket.sendto"} else args[0]
        if isinstance(target, tuple):
            target = target[0]
        if target != "127.0.0.1":
            BLOCKED.append(event)
            raise PermissionError("test permits IPv4 loopback only")


async def exercise_asgi(middleware, body, disconnect=False):
    observed = {}
    headers = [(b"Content-Length", str(len(body)).encode()), (b"x-other", b"x")]
    scope = {"type": "http", "method": "POST", "path": "/p/demo/v1/chat/completions", "headers": headers}
    chunks = iter([
        {"type": "http.request", "body": body[:20], "more_body": True},
        {"type": "http.disconnect"} if disconnect else {"type": "http.request", "body": body[20:]},
    ])

    async def receive():
        return next(chunks)

    async def send(event):
        observed["response_headers"] = dict(event["headers"])

    async def downstream(scope, receive, send):
        observed["headers"] = dict(scope["headers"])
        observed["body"] = b""
        while True:
            chunk = await receive()
            observed["body"] += chunk.get("body", b"")
            if not chunk.get("more_body"):
                break
        await send({"type": "http.response.start", "status": 200, "headers": [(b"existing", b"yes")]})

    await middleware(downstream)(scope, receive, send)
    return observed


class BridgeTests(unittest.IsolatedAsyncioTestCase):
    def test_nested_tool_text_keeps_annotations_images_and_errors(self):
        for anthropic in (False, True):
            sample = messages(anthropic)
            parts = [{"type": "text", "text": RAW, "annotations": ["keep"]},
                     {"type": "image", "source": {"type": "base64", "data": "AA=="}},
                     {"type": "text", "text": "unchanged"}]
            if anthropic:
                sample[1]["content"][0]["content"] = parts
                sample[1]["content"].append({"type": "tool_result", "tool_use_id": "error",
                                             "is_error": True, "content": RAW})
            else:
                sample[1]["content"] = parts
            snapshot = json.loads(json.dumps(sample))
            response = CLIENT.compress(sample)
            self.assertIsNotNone(response)
            updated = response["messages"]
            target = updated[1]["content"][0]["content"] if anthropic else updated[1]["content"]
            self.assertIn("[140]", target[0]["text"])
            target[0]["text"] = RAW
            self.assertEqual(updated, snapshot)
            self.assertEqual(sample, snapshot)

    def test_valid_unchanged_reply_still_passes_through_framework_client(self):
        for tag in ({"status": "error"}, {"is_error": True}):
            sample = messages()
            sample[1].update(tag)
            self.assertIsNone(CLIENT.compress(sample))
        self.assertIsNone(CLIENT.compress(TAIL))
        result = CLIENT._request(TAIL, "")
        self.assertIs(result["messages"], TAIL)
        self.assertEqual(result["tokens_saved"], 0)

    def test_non_json_line_fold_is_not_a_compacted_table(self):
        # The proxy may fold repeated lines. A heading alone isn't proof of
        # a table, and the Python bridge cannot reconstruct such a text fold.
        source = messages()
        source[1]["content"] = "[20]{a:int}\n" + "remaining queue unchanged\n" * 180
        self.assertIsNone(CLIENT.compress(source))

    def test_real_local_round_trip(self):
        for anthropic in (False, True):
            before = messages(anthropic)
            result = CLIENT.compress(before)
            self.assertGreater(result["tokens_saved"], 0)
            updated = result["messages"]
            self.assertEqual(updated[:1] + updated[2:], before[:1] + before[2:])
            content = updated[1]["content"]
            if anthropic:
                self.assertEqual(content[1], before[1]["content"][1])
                content = content[0]["content"]
            self.assertLess(len(content), len(RAW))
            self.assertIn("[140]", content)
            self.assertEqual(before, messages(anthropic))

    async def test_streamed_asgi_preserves_non_target_bytes(self):
        body = b'{ "opaque" : "\\u0061", "amount" : 1.20040, "messages": ' + json.dumps(messages()).encode() + b'}'
        seen = await exercise_asgi(lambda app: CompressionMiddleware(app, client=CLIENT), body)
        self.assertTrue(seen["body"].startswith(b'{ "opaque" : "\\u0061", "amount" : 1.20040,'))
        self.assertEqual(int(seen["headers"][b"Content-Length"]), len(seen["body"]))
        self.assertLess(len(seen["body"]), len(body))
        self.assertEqual(seen["response_headers"][b"x-headroom-compressed"], b"true")
        self.assertEqual(seen["response_headers"][b"existing"], b"yes")

    async def test_no_change_and_disconnect(self):
        middleware = lambda app: CompressionMiddleware(app, client=CLIENT)
        base = {"messages": messages()}
        for body in (b'bad', b'null', b'{"messages":[],"messages":[]}',
                     json.dumps({"messages": TAIL}).encode(), json.dumps({**base, "opaque": RAW}).encode()):
            observed = await exercise_asgi(middleware, body)
            self.assertEqual(observed["body"], body)
            self.assertNotIn(b"x-headroom-compressed", observed["response_headers"])
        self.assertEqual(await exercise_asgi(middleware, b"x", disconnect=True), {})

    async def test_over_limit_body_remains_unchanged(self):
        raw = b"x" * (2 * 1024 * 1024 + 1)
        seen = await exercise_asgi(lambda app: CompressionMiddleware(app, client=CLIENT), raw)
        self.assertEqual(seen["body"], raw)
        self.assertNotIn(b"x-headroom-compressed", seen["response_headers"])

    async def test_litellm_hook_shapes(self):
        callback = HeadroomCallback(client=CLIENT)
        for kind in ("completion", "acompletion", "anthropic_messages", "aanthropic_messages"):
            data = {"messages": messages("anthropic" in kind), "other": object()}
            if kind == "acompletion":
                result = await callback.async_pre_call_hook(None, data, kind)
            else:
                result = await callback.async_pre_call_hook(data=data, call_type=kind)
            self.assertIs(result, data)
            self.assertNotIn(RAW, str(result["messages"]))
        saved = callback.total_tokens_saved
        self.assertGreater(saved, 0)
        data = {"messages": messages()}
        await callback.async_pre_call_hook(data=data, call_type="embedding")
        self.assertEqual(data["messages"], messages())
        self.assertEqual(callback.total_tokens_saved, saved)
        self.assertIs(await callback.async_post_call_success_hook({}, None, data), data)
        await callback.aclose()
        await callback.aclose()

    def test_rejects_remote_configuration(self):
        for port in (0, 65536, "https://example.invalid", True):
            with self.assertRaises(ValueError):
                RustCompressor(port=port)
        with self.assertRaises(TypeError):
            RustCompressor(port=8787, host="example.invalid")

    def test_redirect_proxy_and_malformed_responses(self):
        received = []
        requests = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                received.append(self.path)
                raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                requests.append((self.headers.get("Authorization"), json.loads(raw) if raw else None))
                if self.server.code == 408:
                    time.sleep(3)
                    return
                self.send_response(self.server.code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Location", f"http://127.0.0.1:{self.server.server_port}/redirected")
                self.end_headers()
                self.wfile.write(self.server.body)

            do_GET = do_POST

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            server.code, server.body = 307, b"{}"
            thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
            thread.start()
            try:
                trap = RustCompressor(port=server.server_port)
                os.environ["HTTP_PROXY"] = os.environ["HTTPS_PROXY"] = f"http://127.0.0.1:{server.server_port}"
                os.environ["HEADROOM_API_KEY"] = "sentinel-not-a-key"
                os.environ["HEADROOM_API_URL"] = f"http://127.0.0.1:{server.server_port}"
                self.assertIsNotNone(CLIENT.compress(messages()))
                self.assertFalse(received)
                self.assertIsNone(trap.compress(messages()))
                self.assertEqual(received, ["/v1/compress"])
                self.assertEqual(requests, [(None, {"messages": messages(), "mode": "lossless", "model": ""})])
                server.code, server.body = 200, b'{"messages":[],"tokens_saved":20}'
                self.assertIsNone(trap.compress(messages()))
                forged = messages()
                forged[0]["role"] = "system"
                forged[1]["content"] = "changed"
                server.body = json.dumps({"messages": forged, "tokens_before": 10, "tokens_after": 2,
                                          "tokens_saved": 8}).encode()
                self.assertIsNone(trap.compress(messages()))
                server.code = 408
                started = time.monotonic()
                self.assertIsNone(trap.compress(messages()))
                self.assertLess(time.monotonic() - started, 2.5)
            finally:
                os.environ.pop("HEADROOM_API_KEY", None)
                os.environ.pop("HEADROOM_API_URL", None)
                os.environ.pop("HTTP_PROXY", None)
                os.environ.pop("HTTPS_PROXY", None)
                server.shutdown()
                thread.join()


class FrameworkTests(unittest.IsolatedAsyncioTestCase):
    """Optional actual upstream packages, never mocks or dependency stubs."""

    def test_sdk_matches_official_compress_and_densify(self):
        import headroom
        from headroom_rust_sdk import RustSDK

        sdk = RustSDK(port=CLIENT.port)
        # An unregistered model selects v0.46.0's estimator, not a BPE download.
        for anthropic in (False, True):
            for method in ("compress", "densify"):
                with self.subTest(anthropic=anthropic, method=method):
                    config = headroom.CompressConfig(kompress_model="disabled")
                    source = messages(anthropic)
                    kwargs = dict(model="local-estimation-v046", config=config, diagnostics=True)
                    ref = getattr(headroom, method)(messages(anthropic), **kwargs)
                    result = getattr(sdk, method)(source, **kwargs)
                    self.assertIsInstance(result, headroom.CompressResult)
                    self.assertGreater(result.tokens_saved, 0)
                    self.assertEqual(result.messages, ref.messages)
                    for attr in ("tokens_before", "tokens_after", "tokens_saved",
                                 "compression_ratio", "lossless", "reverted_messages"):
                        self.assertEqual(getattr(result, attr), getattr(ref, attr), attr)
                    self.assertEqual(len(result.diagnostics), len(source))
                    decision = result.diagnostics[1]
                    self.assertIsInstance(decision, headroom.MessageDecision)
                    self.assertEqual(decision.tokens_before - decision.tokens_after, result.tokens_saved)
                    self.assertTrue(decision.action.startswith("compressed:"))
                    self.assertTrue(result.transforms_applied)
                    self.assertIs(result.messages[0], source[0])
                    self.assertEqual(source, messages(anthropic))
                    self.assertEqual(config, headroom.CompressConfig(kompress_model="disabled"))
                    text = result.messages[1]["content"]
                    if anthropic:
                        text = text[0]["content"]
                    self.assertTrue(headroom.is_compacted(text))
                    self.assertTrue(same_json(headroom.expand_compacted(text), ROWS))
                    self.assertEqual("__dict:" in text, method == "densify")

    def test_sdk_noop_protection_and_unsupported_settings(self):
        from headroom_rust_sdk import CompressConfig, CompressResult, RustSDK

        sdk = RustSDK(port=CLIENT.port)
        original = messages()
        self.assertEqual(sdk.densify([]), CompressResult(messages=[]))
        self.assertIs(sdk.compress(original, optimize=False).messages, original)
        for params in ({"frozen_message_count": 2}, {"protect_recent": 5},
                       {"min_tokens_to_compress": 100000}):
            no_op = sdk.densify(original, **params)
            self.assertIs(no_op.messages, original)
            self.assertIs(no_op.lossless, True)
            self.assertGreater(no_op.tokens_before, 0)
            self.assertEqual(no_op.tokens_saved, 0)
            self.assertEqual(no_op.transforms_applied, [])
        tail = original[:2]
        self.assertIs(sdk.densify(tail).messages, tail)
        self.assertIsNone(sdk.compress(original).diagnostics)
        self.assertIs(sdk.compress(original, verify_lossless=True).lossless, True)
        for opts in ({"hooks": object()}, {"target_ratio": .3}, {"mode": "remote"},
                     {"kompress_model": "custom"}, {"config": CompressConfig(protect_recent=-1)}):
            with self.assertRaises(ValueError):
                sdk.compress(original, **opts)
        with self.assertRaises(TypeError):
            sdk.densify(original, url="https://example.invalid")

    def test_sdk_estimator_matrix(self):
        import headroom
        from headroom_rust_sdk import RustSDK

        sdk = RustSDK(port=CLIENT.port)
        examples = {
            "flat": [{"seq": i, "active": bool(i % 2), "note": f"sample row number {i}"} for i in range(80)],
            "unicode": [{"id": i, "label": '検索, "テスト"\n次の行', "u": "🧑‍💻"} for i in range(80)],
            "null": [{"id": i, "opt": i if i % 3 else None, "field": "test"} for i in range(80)],
            "dotted": [{"id": i, "obj": {"alpha": "abc", "n": i // 2}} for i in range(80)],
            "missing": [{"id": i, "left": i // 2} if i % 2 else {"id": i, "right": "OK"} for i in range(80)],
            "table": [{"id": i, "status": "active", "rec": [{"x": j, "tag": f"t{j % 2}"} for j in range(3)]}
                      for i in range(40)],
            "numbers": [{"x": i, "v": -0.0 if i % 2 else i / 8} for i in range(100)],
            "mixed": [{"q": i, "v": [True, 1, 1.0][i % 3]} for i in range(160)],
            "huge": [{"id": 10**24 + i, "name": f"name{i % 5}"} for i in range(50)],
            "paths": [{"path": f"./src/very/long/package/path/module_{i % 3}/implementation_file.py",
                       "line": i, "text": f"hit {i}"} for i in range(40)],
            "wide": [{f"key{j}": str(i + j) for j in range(18)} for i in range(70)],
            "empty": [],
        }
        opts = dict(kompress_model="disabled", model="local-estimation-v046", verify_lossless=True)
        for label, rows in examples.items():
            for anthropic in (False, True):
                source = messages(anthropic)
                target = source[1]["content"][0] if anthropic else source[1]
                target["content"] = json.dumps(rows, ensure_ascii=False)
                for method in ("compress", "densify"):
                    with self.subTest(label=label, anthropic=anthropic, method=method):
                        ref = getattr(headroom, method)(json.loads(json.dumps(source)), **opts)
                        result = getattr(sdk, method)(source, **opts)
                        self.assertTrue(same_json(result.messages, ref.messages))
                        for attr in ("tokens_before", "tokens_after", "tokens_saved"):
                            self.assertEqual(getattr(result, attr), getattr(ref, attr), attr)
                        self.assertIs(result.lossless, True)
                        self.assertEqual(result.tokens_saved > 0, bool(rows))
                        if rows:
                            content = result.messages[1]["content"]
                            wire = content[0]["content"] if anthropic else content
                            self.assertTrue(same_json(expand_compacted(wire), rows))

    def test_sdk_nested_tool_text_and_expansion(self):
        from headroom_rust_sdk import RustSDK, expand_compacted, is_compacted

        sdk = RustSDK(port=CLIENT.port)
        sample = messages(True)
        part = {"type": "text", "text": RAW, "citation": "keep"}
        sample[1]["content"][0]["content"] = [part, {"type": "text", "text": RAW}]
        result = sdk.densify(sample)
        self.assertTrue(result.lossless)
        self.assertGreater(result.tokens_saved, 0)
        parts = result.messages[1]["content"][0]["content"]
        self.assertEqual(parts[0]["citation"], "keep")
        self.assertEqual(part["text"], RAW)
        for item in parts:
            self.assertTrue(is_compacted(item["text"]))
            self.assertTrue(same_json(expand_compacted(item["text"]), ROWS))

    def test_sdk_transport_failure_is_not_a_verification(self):
        from headroom_rust_sdk import RustSDK

        # Bind without listening: the SDK must leave the request untouched.
        with socket.socket() as occupied:
            occupied.bind(("127.0.0.1", 0))
            original = messages()
            result = RustSDK(port=occupied.getsockname()[1]).densify(original)
        self.assertIs(result.messages, original)
        self.assertIsNone(result.lossless)
        self.assertEqual(result.tokens_saved, 0)

    def test_sdk_reverts_only_the_corrupted_message(self):
        from headroom_rust_sdk import RustSDK

        source = messages()
        source.insert(2, {"role": "tool", "tool_call_id": "c2",
                          "content": json.dumps([{"id": True}] * 90)})
        candidate = CLIENT.compress(source)
        # Looks valid; Python == would even accept 1 in place of true.
        forged = "[90]{id:int}\n" + "1\n" * 90
        self.assertEqual(expand_compacted(forged), json.loads(source[2]["content"]))
        candidate["messages"][2]["content"] = forged

        class Reply(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(json.dumps(candidate).encode())

        with ThreadingHTTPServer(("127.0.0.1", 0), Reply) as server:
            server.timeout = 2
            worker = threading.Thread(target=server.handle_request, daemon=True)
            worker.start()
            result = RustSDK(port=server.server_port).densify(source, diagnostics=True)
            worker.join()
        self.assertEqual(result.reverted_messages, 1)
        self.assertIs(result.messages[2], source[2])
        self.assertEqual(result.diagnostics[2].action, "reverted:unverified")
        self.assertIs(result.lossless, True)
        self.assertTrue(same_json(expand_compacted(result.messages[1]["content"]), ROWS))
        self.assertEqual(result.tokens_saved, result.tokens_before - result.tokens_after)
        self.assertGreater(result.tokens_saved, 0)

    async def test_langchain_text_parts_preserve_private_annotations(self):
        from langchain_core.messages import AIMessage, HumanMessage, ToolMessage

        marker = object()  # would make the request non-serializable if sent
        tool = ToolMessage(content=[{"type": "text", "text": RAW, "annotation": marker},
                                    {"type": "text", "text": "keep"}], tool_call_id="c1")
        history = [AIMessage(content="", tool_calls=[{"id": "c1", "name": "list_rows", "args": {}}]),
                   tool, *(HumanMessage(content="keep") for _ in range(4))]
        updated, metrics = optimize_messages(history, client=CLIENT)
        self.assertGreater(metrics["tokens_saved"], 0)
        self.assertIs(updated[1].content[0]["annotation"], marker)
        self.assertEqual(updated[1].content[1], tool.content[1])
        self.assertEqual(tool.content[0]["text"], RAW)
        self.assertTrue(same_json(expand_compacted(updated[1].content[0]["text"]), ROWS))

    async def test_real_starlette(self):
        from starlette.applications import Starlette
        from starlette.responses import JSONResponse
        from starlette.routing import Route
        from httpx import ASGITransport, AsyncClient

        async def view(request):
            raw = await request.body()
            return JSONResponse({"len": len(raw), "header": request.headers["content-length"],
                                 "wire": json.loads(raw)["messages"][1]["content"]})

        app = Starlette(routes=[Route("/v1/messages", view, methods=["POST"])])
        app.add_middleware(CompressionMiddleware, client=CLIENT)
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://127.0.0.1") as http:
            response = await http.post("/v1/messages", json={"messages": messages(True)})
        self.assertEqual(response.headers["x-headroom-compressed"], "true")
        data = response.json()
        self.assertEqual(data["len"], int(data["header"]))
        self.assertTrue(same_json(expand_compacted(data["wire"][0]["content"]), ROWS))

    async def test_real_litellm_and_reference_hooks(self):
        from headroom.integrations.litellm_callback import HeadroomCallback as Reference
        from litellm.integrations.custom_logger import CustomLogger

        class Local(HeadroomCallback, CustomLogger):
            pass

        callback = Local(client=CLIENT)
        self.assertIsInstance(callback, CustomLogger)
        data = {"messages": messages()}
        await callback.async_pre_call_hook(data=data, call_type="completion")
        self.assertTrue(same_json(expand_compacted(data["messages"][1]["content"]), ROWS))
        for hook in (callback, Reference()):
            self.assertIs(await hook.async_post_call_success_hook({}, None, data), data)
            self.assertIsNone(await hook.async_pre_call_hook(data=None, call_type="embedding"))
            await hook.aclose()

    async def test_real_langchain_preserves_native_objects(self):
        from langchain_core.messages import AIMessage, HumanMessage, ToolMessage

        tool = ToolMessage(content=RAW, tool_call_id="c1", id="m1", artifact={"opaque": 123},
                           response_metadata={"provider": "local"})
        history = [AIMessage(content="", tool_calls=[{"id": "c1", "name": "list_rows", "args": {}}]),
                   tool, *(HumanMessage(content="keep") for _ in range(4))]
        result, metrics = optimize_messages(history, client=CLIENT)
        self.assertGreater(metrics["tokens_saved"], 0)
        self.assertIs(result[0], history[0])
        self.assertIs(result[-1], history[-1])
        self.assertIsInstance(result[1], ToolMessage)
        self.assertIsNot(result[1], tool)
        self.assertEqual(result[1].model_dump(exclude={"content"}), tool.model_dump(exclude={"content"}))
        self.assertEqual(tool.content, RAW)
        self.assertTrue(same_json(expand_compacted(result[1].content), ROWS))

    async def test_official_asgi_disconnect_contract(self):
        from headroom.integrations.asgi import CompressionMiddleware as Reference

        for wrapper in (Reference, lambda app: CompressionMiddleware(app, client=CLIENT)):
            self.assertEqual(await exercise_asgi(wrapper, b"partial", disconnect=True), {})


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] != "--frameworks"):
        raise SystemExit("usage: verify.py /path/to/headroom [--frameworks]")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    with tempfile.TemporaryDirectory() as tmp:
        os.environ.clear()
        os.environ.update(HOME=tmp, TMPDIR=tmp, HEADROOM_OFFLINE="1", HF_HUB_OFFLINE="1",
                          HEADROOM_TELEMETRY="0", HF_HUB_DISABLE_TELEMETRY="1", OTEL_SDK_DISABLED="true",
                          LANGSMITH_TRACING="false", LANGCHAIN_TRACING_V2="false", LITELLM_LOCAL_MODEL_COST_MAP="True",
                          LITELLM_TELEMETRY="False", AWS_EC2_METADATA_DISABLED="true", DO_NOT_TRACK="1")
        sys.addaudithook(audit)
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(BridgeTests)
        if "--frameworks" in sys.argv:
            for name, pin in [("headroom-ai", "0.46.0"), ("langchain-core", "1.6.1"),
                              ("litellm", "1.101.3"), ("starlette", "1.3.1"), ("httpx", "0.28.1")]:
                if version(name) != pin:
                    raise SystemExit(f"reference requires {name}=={pin}")
            from headroom.transforms.compaction_codec import expand_compacted, same_json
            suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(FrameworkTests))

        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        CLIENT = RustCompressor(port=port)
        unused = "http://127.0.0.1:1"
        with subprocess.Popen([binary, "proxy", "--stateless", "--host", "127.0.0.1", "--port", str(port),
                               "--anthropic-api-url", unused, "--openai-api-url", unused],
                              cwd=tmp, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as server:
            try:
                for _ in range(150):
                    if server.poll() is not None:
                        raise SystemExit("Rust proxy exited")
                    try:
                        with socket.create_connection(("127.0.0.1", port), timeout=.1):
                            break
                    except OSError:
                        time.sleep(.02)
                else:
                    raise SystemExit("local Rust proxy did not start")
                ok = unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful()
            finally:
                if server.poll() is None:
                    server.terminate()
                try:
                    server.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    server.kill()
        if BLOCKED:
            raise SystemExit(f"blocked {len(BLOCKED)} non-loopback socket attempts")
        raise SystemExit(0 if ok else 1)
