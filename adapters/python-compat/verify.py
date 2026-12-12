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
