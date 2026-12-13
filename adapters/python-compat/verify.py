"""Run as: python3 -E -s -B verify.py /path/to/headroom [--frameworks|--reference]."""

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

    def test_session_simulation_compared_to_offline_sdk_client(self):
        import headroom
        from headroom.tokenizers.estimator import EstimatingTokenCounter
        from headroom_rust_sdk import RustSession

        # A provider that only supplies an estimator and a context limit.
        # No provider SDK, transport, billing or credentials are configured.
        class Local(headroom.Provider):
            name = "rust-loopback"

            def get_token_counter(self, model):
                return EstimatingTokenCounter()

            def get_context_limit(self, model):
                return 200000

            def supports_model(self, model):
                return model == "local-estimation-v046"

        session = RustSession(port=CLIENT.port)
        config = headroom.HeadroomConfig(discover_pipeline_extensions=False)
        config.cache_optimizer.enabled = False
        with tempfile.TemporaryDirectory() as tmp, headroom.HeadroomClient(
            original_client=None, provider=Local(), config=config, store_url="sqlite://" + tmp + "/test.db"
        ) as official:
            for anthropic in (False, True):
                target = session.messages if anthropic else session.chat.completions
                reference = official.messages if anthropic else official.chat.completions
                kwargs = dict(model="local-estimation-v046", messages=messages(anthropic))
                plan = target.simulate(**kwargs)
                ref = reference.simulate(**kwargs)
                self.assertIsInstance(plan, headroom.SimulationResult)
                self.assertGreater(plan.tokens_saved, 0)
                for key in ("tokens_before", "tokens_after", "tokens_saved", "estimated_savings",
                            "messages_optimized", "block_breakdown", "waste_signals", "stable_prefix_hash",
                            "cache_alignment_score"):
                    self.assertEqual(getattr(plan, key), getattr(ref, key), key)
                self.assertTrue(plan.transforms)
                self.assertEqual(kwargs["messages"], messages(anthropic))
                self.assertFalse(hasattr(target, "create"))
            self.assertEqual(session.get_stats()["session"], official.get_stats()["session"])

    def test_recover_verified_history_from_rust_text_folds(self):
        from headroom.transforms.lossless_compaction import compact_lossless
        from headroom.transforms.content_detector import ContentType, detect_content_type
        from headroom_rust_folds import fold_text

        # Repeated space-aligned columns are TABULAR in v0.46.0. Older
        # listeners may still offer a line fold for this table-like header.
        table = messages()
        table[1]["content"] = "[20]{a:int}\n" + "remaining queue unchanged\n" * 180
        self.assertEqual(detect_content_type(table[1]["content"]).content_type, ContentType.TABULAR)
        self.assertIsNone(fold_text(table, port=CLIENT.port))
        plain = "queue-pending\n" + "remaining-queue-unchanged\n" * 180
        self.assertEqual(detect_content_type(plain).content_type, ContentType.PLAIN_TEXT)
        cases = [
            ("line_runs", "text", plain),
            ("line_runs", "text", "受付中\r\n" + "キューの状態は変わっていません。\r\n" * 180),
            ("config_blocks", "config", ("  database:\n    name: alpha\n    config: verbose\n"
                                         "    port: 1234\n    region: Osaka\n    environment: guest\n"
                                         "    task: run\n") * 35),
            # A short run can grow in the intermediate, even though the final
            # stanza fold is much shorter than the original.
            ("config_blocks", "config", ("  database:\n    name: alpha\n    config: verbose\n"
                                         "    port: 1234\n    region: Osaka\n    environment: guest\n"
                                         "    task: run\n") * 35 + "\n\n"),
            ("search_heading", "search", "".join(
                f"very-long/common-folder/file.rs:{n}:matched thing\n" for n in range(100))),
        ]
        for sep in ("/", "\\"):
            cases.append(("search_dir_heading", "search", "".join(
                f"very-long{sep}common-folder{sep}file-{n}.rs:{n}:matched thing\n" for n in range(100))))
            cases.append(("path_heading", "paths", "".join(
                f"src{sep}very-long-common-path{sep}file-{n}.rs\n" for n in range(100))))
        for tag, kind, text in cases:
            with self.subTest(tag=tag, kind=kind, size=len(text)):
                source = messages()
                source[1]["content"] = text
                if kind == "paths":
                    source[0]["tool_calls"][0]["function"] = {
                        "name": "Bash", "arguments": json.dumps({"command": "rg --files"}),
                    }
                self.assertIsNone(CLIENT.compress(source))
                receipt = fold_text(source, port=CLIENT.port)
                self.assertIsNotNone(receipt)
                self.assertEqual(receipt.transforms_applied, (tag,))
                self.assertGreater(receipt.tokens_saved, 0)
                expected = compact_lossless(text, kind, listing=kind == "paths")
                self.assertEqual(receipt.messages[1]["content"], expected)
                self.assertEqual(receipt.recover(), source)
                self.assertEqual(receipt.recover()[1]["content"].encode(), text.encode())
                receipt.messages[1]["content"] += "!"
                with self.assertRaises(ValueError):
                    receipt.recover()

    def test_text_folds_reject_unproved_or_mixed_replies(self):
        from headroom_rust_folds import _TextClient, fold_text

        source = messages(True)
        parts = [{"type": "text", "text": "repeating record\n" * 180},
                 {"type": "text", "text": "another record\n" * 180}]
        source[1]["content"][0]["content"] = parts
        verified = fold_text(source, port=CLIENT.port)
        self.assertEqual(verified.transforms_applied, ("line_runs", "line_runs"))
        self.assertEqual(verified.recover(), source)
        parts[1]["text"] = RAW
        self.assertIsNone(fold_text(source, port=CLIENT.port))
        self.assertIsNone(fold_text(messages(), port=CLIENT.port))
        for tag, wire in [("line_runs", "other\n... (repeated 180 times)\n"),
                          ("line_runs", "x\n... (repeated 9999999999999 times)\n"),
                          ("search_heading", "x" * 2048 + "\n1:y" * 1050),
                          ("unknown", "anything")]:
            edit = ((1, "content"), "repeating record\n" * 500, wire)
            self.assertIsNone(_TextClient._verify(messages(), [edit], {"transforms": [tag]}))

    def test_session_counters_exclude_dry_runs(self):
        from headroom_rust_sdk import RustSession

        session = RustSession(port=CLIENT.port)
        snapshot = session.get_stats()
        result = session.densify(messages())
        session.compress(messages(), optimize=False)
        session.chat.completions.simulate(model="local-estimation-v046", messages=messages())
        self.assertEqual(snapshot["session"]["requests_total"], 0)
        self.assertEqual(session.get_stats()["session"], {
            "requests_total": 2, "requests_optimized": 1, "requests_audit": 1,
            "cache_hits": 0, "tokens_saved_total": result.tokens_saved,
        })
        self.assertGreater(result.tokens_saved, 0)
        self.assertEqual(RustSession(port=CLIENT.port).get_stats(), snapshot)
        with self.assertRaises(ValueError):
            session.messages.simulate(model="test", messages=messages(), headroom_tool_profiles={})
        with self.assertRaises(ValueError):
            session.messages.simulate(model="test", messages=messages(), endpoint="unused")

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


class ReferenceTests(unittest.TestCase):
    def test_dashboard_records_match_sdk_fields_after_rust_densification(self):
        from dataclasses import asdict, replace
        from datetime import datetime
        import headroom
        from headroom.parser import parse_messages
        from headroom.tokenizers.estimator import EstimatingTokenCounter
        from headroom.utils import compute_messages_hash, compute_prefix_hash
        from headroom_analysis import describe_result
        from headroom_local import Tokenizer
        from headroom_rust_sdk import RustSDK

        model = "local-estimation-v046"
        stamp = datetime(2026, 1, 3)
        opts = dict(request_id="test", timestamp=stamp, model=model)
        counter = EstimatingTokenCounter()
        sdk = RustSDK(port=CLIENT.port)
        for anthropic in (False, True):
            history = [{"role": "system", "content": "固定 2026-01-03T14:15:00Z"}] + messages(anthropic)
            result = sdk.densify(history, model=model)
            metrics, diff = describe_result(history, result, Tokenizer(counter), **opts)
            self.assertGreater(result.tokens_saved, 0)
            _, counts, waste = parse_messages(history, headroom.Tokenizer(counter))
            expected = headroom.RequestMetrics(
                **opts, stream=False, mode="optimize", tokens_input_before=counter.count_messages(history),
                tokens_input_after=counter.count_messages(result.messages), block_breakdown=counts,
                waste_signals=waste.to_dict(), stable_prefix_hash=compute_prefix_hash(result.messages),
                cache_alignment_score=headroom.CacheAligner().get_alignment_score(history),
                messages_hash=compute_messages_hash(history), transforms_applied=result.transforms_applied,
            )
            self.assertEqual(asdict(metrics), asdict(expected))
            self.assertEqual(metrics.cache_alignment_score, 90.0)
            reference = headroom.DiffArtifact("test", result.tokens_before, result.tokens_after,
                                              result.tokens_saved, [headroom.TransformDiff(
                                                  "rust_lossless", result.tokens_before, result.tokens_after,
                                                  result.tokens_saved, details=", ".join(result.transforms_applied))])
            self.assertEqual(asdict(diff), asdict(reference))
            self.assertNotIn(RAW, str((diff, metrics)))
            for invalid in (replace(result, lossless=None), replace(result, tokens_saved=-1)):
                with self.assertRaises(ValueError):
                    describe_result(history, invalid, Tokenizer(counter), **opts)

    def test_session_snapshot_is_opt_in_and_not_a_traffic_log(self):
        from dataclasses import replace
        from datetime import datetime
        from headroom.tokenizers.estimator import EstimatingTokenCounter
        from headroom_analysis import describe_result
        from headroom_local import Tokenizer
        from headroom_rust_sdk import RustSession

        port = CLIENT.port
        original = RustSession(port=port)
        empty = RustSession(port=port, metric_records=())
        self.assertEqual(empty.get_metrics(), [])
        self.assertEqual(empty.get_summary()["total_requests"], 0)
        model = "local-estimation-v046"
        for anthropic in (False, True):
            source = messages(anthropic)
            result = original.densify(source, model=model)
            self.assertGreater(result.tokens_saved, 0)
            row, _ = describe_result(source, result, Tokenizer(EstimatingTokenCounter()),
                                     request_id="row", timestamp=datetime(2026, 1, 2), model=model)
            for query in (original.get_metrics, original.get_summary):
                with self.assertRaisesRegex(ValueError, "metric_records"):
                    query()
            with self.assertRaisesRegex(ValueError, "duplicate"):
                RustSession(port=port, metric_records=[row, row])
            with self.assertRaises(TypeError):
                RustSession(port=port, metric_records=[object()])
            records = [row]
            local = RustSession(port=port, metric_records=records)
            other = RustSession(port=port, metric_records=(replace(row, model="other"),))
            self.assertEqual(local.get_stats(), empty.get_stats())
            self.assertEqual(local.get_metrics(), records)
            records.clear()
            row.transforms_applied.clear()
            row.block_breakdown.clear()
            copy = local.get_metrics()[0]
            self.assertTrue(copy.transforms_applied)
            self.assertTrue(copy.block_breakdown)
            copy.transforms_applied.clear()
            copy.block_breakdown.clear()
            local.get_summary().clear()
            baseline = local.get_metrics()
            self.assertTrue(baseline[0].transforms_applied)
            self.assertTrue(baseline[0].block_breakdown)
            self.assertEqual(other.get_metrics()[0].model, "other")
            self.assertEqual(other.get_metrics(model=model), [])
            self.assertEqual(empty.get_metrics(), [])
            target = local.messages if anthropic else local.chat.completions
            target.simulate(model=model, messages=source)
            self.assertEqual(local.get_stats(), empty.get_stats())
            local.compress(source, optimize=False)
            self.assertEqual(local.get_stats()["session"]["requests_audit"], 1)
            self.assertEqual(local.get_metrics(), baseline)
            self.assertEqual(local.get_summary()["total_tokens_saved"], result.tokens_saved)
            self.assertEqual(local.get_stats()["session"]["tokens_saved_total"], 0)

    def test_session_snapshot_queries_match_pinned_sqlite(self):
        from dataclasses import asdict
        from datetime import datetime
        import inspect
        import headroom
        from headroom.storage import SQLiteStorage
        from headroom_rust_sdk import RustSession
        from verify_metric_history import _records, _reference

        def canonical(value):
            return json.dumps(value, sort_keys=True, allow_nan=False, default=datetime.isoformat)

        records = _records()
        local = RustSession(port=CLIENT.port, metric_records=records)
        for name in ("get_metrics", "get_summary"):
            self.assertEqual(inspect.signature(getattr(RustSession, name)),
                             inspect.signature(getattr(headroom.HeadroomClient, name)))
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "queries.db"
            with _reference(path, None) as client, SQLiteStorage(str(path)) as storage:
                for row in records:
                    storage.save(headroom.RequestMetrics(**asdict(row)))
                lo, hi = records[1].timestamp, records[61].timestamp
                for args in ((), (lo, lo), (lo, hi, "東京", "simulate", 3), (hi, lo), (None, None, "", None, 5)):
                    actual = [asdict(r) for r in local.get_metrics(*args)]
                    expected = [asdict(r) for r in client.get_metrics(*args)]
                    self.assertEqual(canonical(actual), canonical(expected))
                for page in (0, 1, 100, 105, 106):
                    self.assertEqual(canonical([asdict(r) for r in local.get_metrics(limit=page)]),
                                     canonical([asdict(r) for r in client.get_metrics(limit=page)]))
                for start, end in ((None, None), (lo, lo), (lo, hi), (hi, lo), (None, hi), (hi, None)):
                    self.assertEqual(canonical(local.get_summary(start_time=start, end_time=end)),
                                     canonical(client.get_summary(start_time=start, end_time=end)))
                for owner in (local, client):
                    with self.assertRaisesRegex(ValueError, "^limit must be non-negative, got -1$"):
                        owner.get_metrics(limit=-1)

    def test_explicit_cache_plans_after_verified_loopback(self):
        from copy import deepcopy
        import headroom
        import headroom_cache_policy as local
        from headroom_rust_sdk import RustSDK
        from verify_cache_policy import _snapshot

        rust = RustSDK(port=CLIENT.port)
        opts = dict(model="local-estimation-v046", kompress_model="disabled", compress_system_messages=False)
        for anthropic, name in ((True, "AnthropicCacheOptimizer"), (False, "OpenAICacheOptimizer")):
            with self.subTest(policy=name):
                prefix = {"role": "system", "content": "  Stable policy. " * 310 + "Current date: 2026-01-02"}
                source = [prefix] + messages(anthropic)
                original = deepcopy(source)
                expected = headroom.densify(deepcopy(source), **opts)
                result = rust.densify(source, **opts)
                self.assertTrue(result.lossless)
                self.assertGreater(result.tokens_saved, 0)
                self.assertEqual(result.messages, expected.messages)
                baseline = deepcopy(result.messages)
                left, right = getattr(local, name)(), getattr(headroom, name)()
                for _ in range(2):
                    plan = left.optimize(result.messages, local.OptimizationContext())
                    ref = right.optimize(expected.messages, headroom.OptimizationContext())
                    self.assertEqual(_snapshot(plan), _snapshot(ref))
                    self.assertGreater(plan.metrics.cacheable_tokens, 0)
                    self.assertNotEqual(plan.messages[0], prefix)
                    self.assertEqual(plan.messages[1:], baseline[1:])
                    self.assertEqual(result.messages, baseline)
                    self.assertEqual(source, original)

    def test_google_cache_preview_on_verified_history(self):
        from copy import deepcopy
        from dataclasses import asdict
        import headroom
        from headroom_cache_policy import OptimizationContext
        from headroom_google_cache import GoogleCacheOptimizer
        from headroom_rust_sdk import RustSDK
        from verify_cache_policy import _snapshot

        opts = dict(model="local-estimation-v046", kompress_model="disabled", compress_system_messages=False)
        original = [{"role": "system", "content": "static context. " * 8192}, *messages()]
        source = deepcopy(original)
        result = RustSDK(port=CLIENT.port).densify(source, **opts)
        baseline = headroom.densify(deepcopy(source), **opts)
        self.assertTrue(result.lossless)
        self.assertGreater(result.tokens_saved, 0)
        self.assertEqual(result.messages, baseline.messages)
        local, reference = GoogleCacheOptimizer(), headroom.GoogleCacheOptimizer()
        a, b = OptimizationContext(), headroom.OptimizationContext()
        actual = local.optimize(result.messages, a)
        expected = reference.optimize(baseline.messages, b)
        self.assertEqual(_snapshot(actual), _snapshot(expected))
        self.assertEqual(actual.metrics.cacheable_tokens, 32_768)
        self.assertEqual(asdict(local.analyze_cacheability(result.messages, a)),
                         asdict(reference.analyze_cacheability(baseline.messages, b)))
        self.assertEqual(local.prepare_cache_creation(result.messages, a),
                         reference.prepare_cache_creation(baseline.messages, b))
        self.assertEqual(local.export_cache_registry(), [])
        self.assertEqual(result.messages, baseline.messages)
        self.assertEqual(source, original)

    def test_context_through_client_simulation(self):
        import headroom
        from unittest.mock import patch
        from headroom_context import ClientContext, HeadroomConfig, SmartCrusherConfig
        from headroom_rust_sdk import RustSession
        from verify_context import reference_client

        model = "local-estimation-v046"
        for disabled in (True, False):
            cfg = HeadroomConfig(smart_crusher=SmartCrusherConfig(enabled=not disabled))
            cfg.cache_aligner.enabled = not disabled
            with self.assertRaises(ValueError):
                RustSession(port=CLIENT.port, context=ClientContext(config=cfg))
        with self.assertRaises(ValueError):
            RustSession(port=CLIENT.port).simulation_budget(model=model)
        with self.assertRaises(ValueError):
            RustSession(port=CLIENT.port, context=ClientContext()).messages.simulate(model=model, messages=[])
        for anthropic, prefixes, overrides, reserve in (
            (False, {"local": 16_000, "local-estimation": 32_000}, {}, 0),
            (True, {"local": 16_000}, {model: 12_000}, 300),
            (False, {}, {}, None),
        ):
            with self.subTest(overrides=overrides, reserve=reserve), tempfile.TemporaryDirectory() as tmp:
                context = ClientContext(config=HeadroomConfig(model_context_limits=prefixes, output_buffer_tokens=512),
                                        model_context_limits=overrides)
                session = RustSession(port=CLIENT.port, context=context, provider_limit=200_000)
                budget = session.simulation_budget(model=model, headroom_output_buffer_tokens=reserve)
                source = messages(anthropic)
                args = dict(model=model, messages=source, headroom_output_buffer_tokens=reserve)
                local = session.messages if anthropic else session.chat.completions
                actual = local.simulate(**args)
                ref = headroom.HeadroomConfig(model_context_limits=prefixes.copy(), output_buffer_tokens=512,
                                              discover_pipeline_extensions=False)
                ref.cache_optimizer.enabled = False
                with reference_client(tmp, ref, model_context_limits=overrides) as official:
                    target = official.messages if anthropic else official.chat.completions
                    # Observe receipt at the real SDK pipeline, not a stub return value.
                    with patch.object(official._pipeline, "simulate", wraps=official._pipeline.simulate) as observed:
                        expected = target.simulate(**args)
                    observed.assert_called_once()
                    options = observed.call_args.kwargs
                    self.assertEqual((budget.model_limit, budget.output_buffer),
                                     (options["model_limit"], options["output_buffer"]))
                    self.assertGreater(actual.tokens_saved, 0)
                    for name in ("messages_optimized", "tokens_before", "tokens_after", "tokens_saved",
                                 "block_breakdown", "stable_prefix_hash", "estimated_savings"):
                        self.assertEqual(getattr(actual, name), getattr(expected, name), name)
                    self.assertEqual(budget.remaining(actual.tokens_after),
                                     options["model_limit"] - options["output_buffer"] - expected.tokens_after)
                    self.assertEqual(session.get_stats()["session"], official.get_stats()["session"])
                    self.assertEqual(source, messages(anthropic))

    def test_explicit_policy_dispatch_after_sdk_simulation(self):
        from copy import deepcopy
        import headroom
        from headroom_cache_dispatch import ClientCachePreview
        from headroom_rust_sdk import RustSession
        from verify_cache_dispatch import reference_client
        from verify_cache_policy import _snapshot

        model = "local-estimation-v046"
        for name in ("OpenAI", "Anthropic", "Google"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp, reference_client(tmp, name) as ref:
                rust = RustSession(port=CLIENT.port)
                plan = ClientCachePreview(name)
                source = [{"role": "system", "content": "match this   prefix " * 260}, *messages(name == "Anthropic")]
                original = deepcopy(source)
                target = rust.messages if name == "Anthropic" else rust.chat.completions
                official = ref.messages if name == "Anthropic" else ref.chat.completions
                simulation = target.simulate(model=model, messages=source)
                server = official.simulate(model=model, messages=deepcopy(source))
                self.assertGreater(simulation.tokens_saved, 0)
                self.assertEqual(simulation.messages_optimized, server.messages_optimized)
                context = headroom.OptimizationContext(model=model, provider=name.lower(),
                                                       query=ref._extract_query(server.messages_optimized))
                # simulate() does not apply a policy. Compare the explicitly
                # selected SDK optimizer after both independent simulations.
                for _ in range(2):
                    got = plan.preview(simulation.messages_optimized, model=model)
                    expected = ref._cache_optimizer.optimize(deepcopy(server.messages_optimized), context)
                    self.assertEqual(_snapshot(got), _snapshot(expected))
                    self.assertEqual(simulation.messages_optimized, server.messages_optimized)
                self.assertEqual(ref.get_stats()["session"], rust.get_stats()["session"])
                self.assertEqual(source, original)

    def test_pinned_public_surface(self):
        import headroom
        from sdk_surface import inventory

        report = inventory()
        self.assertEqual(report["total"], 88)
        self.assertEqual(report["package_files"], 611)
        self.assertEqual(report["matches"] + report["gaps"], 88)
        self.assertEqual(report["delegated"] + report["partial"] + report["unimplemented"], report["gaps"])
        self.assertEqual([item["name"] for item in report["exports"]], sorted(headroom.__all__))
        client = next(e for e in report["exports"] if e["name"] == "HeadroomClient")
        self.assertEqual(client["status"], "partial")
        self.assertTrue({"get_stats", "get_metrics", "get_summary"} <= client["methods"].keys())
        for name, count in (("SemanticCache", 5), ("SemanticCacheLayer", 3), ("TransformPipeline", 2)):
            entry = next(e for e in report["exports"] if e["name"] == name)
            self.assertEqual(entry["status"], "partial")
            self.assertEqual(len(entry["methods"]), count)

    def test_recent_tools_require_explicit_python_reference(self):
        import headroom
        from headroom_reference import ReferenceSDK
        from headroom_rust_sdk import RustSDK

        reference = ReferenceSDK()
        local = RustSDK(port=CLIENT.port)
        for anthropic, method in ((False, "compress"), (True, "densify")):
            recent = messages(anthropic)[:2]
            self.assertIs(getattr(local, method)(recent).messages, recent)
            checked = getattr(reference, method)(recent, diagnostics=True)
            direct = getattr(headroom, method)(
                recent, model="local-estimation-v046", kompress_model="disabled",
                diagnostics=True, verify_lossless=True, compress_system_messages=False,
            )
            self.assertEqual(checked, direct)
            self.assertIsInstance(checked, headroom.CompressResult)
            self.assertIsInstance(checked.diagnostics[1], headroom.MessageDecision)
            self.assertGreater(checked.tokens_saved, 0)
            self.assertIs(checked.lossless, True)
            self.assertEqual(recent, messages(anthropic)[:2])

    def test_explicit_shared_context_matches_local_reference(self):
        import headroom
        from headroom_reference import ReferenceSDK

        ref = ReferenceSDK()
        for bounds in ({"max_entries": 0}, {"max_entries": 101}, {"ttl": -1}):
            with self.assertRaises(ValueError):
                ref.shared_context(**bounds)
        context = ref.shared_context(max_entries=2)
        self.assertIsInstance(context, headroom.SharedContext)
        official = headroom.SharedContext(model="local-estimation-v046", max_entries=2)
        for key, value in (("rows", RAW), ("note", "first"), ("note", "updated")):
            entry = context.put(key, value, agent="writer")
            upstream = official.put(key, value, agent="writer")
            self.assertEqual(entry.agent, upstream.agent)
            self.assertEqual(entry.transforms, upstream.transforms)
            self.assertEqual(context.get(key), official.get(key))
            self.assertEqual(context.get(key, full=True), value)
            self.assertEqual(context.stats(), official.stats())
        self.assertEqual(context.keys(), ["rows", "note"])  # update at capacity
        self.assertEqual(context.get("note"), "updated")
        self.assertGreater(context.stats().total_tokens_saved, 0)
        self.assertTrue(same_json(expand_compacted(context.get("rows")), ROWS))
        self.assertIsNone(ref.shared_context().get("rows"))
        context.get_entry("rows").timestamp -= 3601  # deterministic expiry
        self.assertIsNone(context.get("rows", full=True))
        self.assertEqual(context.keys(), ["note"])
        context.clear()
        self.assertEqual(context.stats().entries, 0)

    def test_reference_rejects_unknown_runtime_and_unbounded_traffic(self):
        from unittest.mock import patch
        import headroom_reference

        with patch.object(headroom_reference, "_PACKAGE_SHA256", "0" * 64):
            with self.assertRaises(RuntimeError):
                headroom_reference.ReferenceSDK()
        ref = headroom_reference.ReferenceSDK()
        with patch.dict(os.environ, HEADROOM_OFFLINE="0"):
            with self.assertRaises(RuntimeError):
                ref.densify(messages())
        with self.assertRaises(TypeError):
            ref.compress(messages(), endpoint="unused")
        with self.assertRaises(TypeError):
            ref.compress(messages(), hooks=object())
        with self.assertRaises(ValueError):
            ref.compress([{"role": "tool", "content": "x" * (2 * 1024 * 1024)}])
        with self.assertRaises(ValueError):
            ref.compress([{}] * 2049)


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] not in {"--frameworks", "--reference"}):
        raise SystemExit("usage: verify.py /path/to/headroom [--frameworks|--reference]")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    with tempfile.TemporaryDirectory() as tmp:
        os.environ.clear()
        os.environ.update(HOME=tmp, TMPDIR=tmp, HEADROOM_OFFLINE="1", HF_HUB_OFFLINE="1",
                          HEADROOM_TELEMETRY="0", HF_HUB_DISABLE_TELEMETRY="1", OTEL_SDK_DISABLED="true",
                          LANGSMITH_TRACING="false", LANGCHAIN_TRACING_V2="false", LITELLM_LOCAL_MODEL_COST_MAP="True",
                          LITELLM_TELEMETRY="False", AWS_EC2_METADATA_DISABLED="true",
                          PYTHON_DOTENV_DISABLED="1", DO_NOT_TRACK="1")
        sys.addaudithook(audit)
        from verify_analysis import AnalysisTests, PairedAnalysisTests
        from verify_cache_dispatch import CacheDispatchTests, PairedCacheDispatchTests
        from verify_cache_policy import CachePolicyTests, PairedCachePolicyTests
        from verify_context import ContextTests, PairedContextTests
        from verify_hooks import HookTests, PairedHookTests
        from verify_local import LocalTests, PairedTests
        from verify_metric_history import HistoryTests, PairedHistoryTests
        from verify_pipeline import PairedPipelineTests, PipelineTests
        from verify_relevance import PairedRelevanceTests, RelevanceTests
        from verify_semantic_cache import PairedSemanticTests, SemanticTests
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(BridgeTests)
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(AnalysisTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(CacheDispatchTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(CachePolicyTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(ContextTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(HookTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(LocalTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(HistoryTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PipelineTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(RelevanceTests))
        suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(SemanticTests))
        if len(sys.argv) == 3:
            for name, pin in [("headroom-ai", "0.46.0"), ("langchain-core", "1.6.1"),
                              ("litellm", "1.101.3"), ("starlette", "1.3.1"), ("httpx", "0.28.1")]:
                if version(name) != pin:
                    raise SystemExit(f"reference requires {name}=={pin}")
            from headroom.transforms.compaction_codec import expand_compacted, same_json
            suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(FrameworkTests))
            if "--reference" in sys.argv:
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedAnalysisTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedCacheDispatchTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedCachePolicyTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedContextTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedHookTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(ReferenceTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedHistoryTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedPipelineTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedRelevanceTests))
                suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedSemanticTests))

        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        CLIENT = RustCompressor(port=port)
        PairedHookTests.port = port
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
