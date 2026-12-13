"""Local and paired lifecycle tests run by verify.py, with its isolated environment."""

from __future__ import annotations

from copy import deepcopy
from dataclasses import asdict, replace
import inspect
import json
import os
import unittest
from unittest.mock import patch

import headroom_hooks as local


def history(blocks, label):
    # Each fresh comparison has its own text. A warm SDK router can emit
    # earlier cache-hit markers, whereas this loopback path is stateless.
    rows = [{"id": i, "region": label, "status": "正常", "count": i % 3} for i in range(105)]
    body = json.dumps(rows, ensure_ascii=False)
    if blocks:
        pair = [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "rows", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": body}]},
        ]
    else:
        pair = [
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "t", "type": "function", "function": {"name": "rows", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "t", "content": body},
        ]
    return pair + [{"role": "user", "content": str(i)} for i in range(4)]


def recorder(api, veto):
    class Hooks(api.CompressionHooks):
        def __init__(self):
            self.calls = []

        def pre_compress(self, messages, ctx):
            self.calls.append(("pre", asdict(ctx), deepcopy(messages)))
            return messages

        def compute_biases(self, messages, ctx):
            self.calls.append(("bias", asdict(ctx), deepcopy(messages)))
            return {1: 0.1}

        def protect_messages(self, messages, ctx):
            self.calls.append(("protect", asdict(ctx), deepcopy(messages)))
            return veto

        def on_pipeline_event(self, event):
            self.calls.append((event.stage.value, asdict(event)))

        def post_compress(self, event):
            self.calls.append(("post", asdict(event)))

    return Hooks()


class HookTests(unittest.TestCase):
    def test_trusted_dispatch_without_discovery(self):
        seen = []

        class Mutate:
            def on_pipeline_event(self, event):
                event.metadata["visited"] = 1
                seen.append("first")

        class Fail:
            def on_pipeline_event(self, event):
                raise RuntimeError("discard this failure, not the next extension")

        class Replace:
            def on_pipeline_event(self, event):
                seen.append("last")
                return replace(event, model="replacement")

        last = Replace()
        with patch.dict(os.environ, HEADROOM_PIPELINE_EXTENSIONS="*"), \
                patch("importlib.metadata.entry_points", side_effect=AssertionError) as discover:
            manager = local.PipelineExtensionManager(hooks=Mutate(), extensions=[Fail(), object()])
            discover.assert_not_called()
        manager.add(last)
        manager.add(last)
        result = manager.emit(local.PipelineStage.INPUT_RECEIVED, operation="compress")
        self.assertEqual((seen, result.model, result.metadata), (["first", "last"], "replacement", {"visited": 1}))
        self.assertTrue(manager.enabled)
        self.assertFalse(local.PipelineExtensionManager(discover=False).enabled)

    def test_no_shared_defaults_and_legacy_veto(self):
        ctx = local.CompressContext()
        hook = local.CompressionHooks()
        source = history(True, "defaults")
        self.assertIs(hook.pre_compress(source, ctx), source)
        self.assertEqual(hook.compute_biases(source, ctx), {})
        self.assertEqual(local.collect_protected(hook, source, ctx), set())
        self.assertIsNone(local.collect_protected(object(), source, ctx))
        ctx.tool_calls.append("rows")
        self.assertEqual(local.CompressContext().tool_calls, [])
        event = local.CompressEvent()
        event.transforms_applied.append("test")
        self.assertIsNone(hook.post_compress(event))
        self.assertEqual(local.CompressEvent().transforms_applied, [])
        self.assertEqual(local.summarize_routing_markers(["router:noop", "other"]), ["router:noop"])


class PairedHookTests(unittest.TestCase):
    port: int  # populated by the loopback test runner

    def test_stage_dispatch_and_outcome(self):
        import headroom as sdk
        from headroom.pipeline import OutcomeSnapshot

        self.assertEqual(inspect.signature(OutcomeSnapshot), inspect.signature(local.OutcomeSnapshot))
        for outcome_cls in (local.OutcomeSnapshot, OutcomeSnapshot):
            labels = {"project": "offline"}
            measured = outcome_cls(output_tokens=10, stop_reason="length", attribution=labels)
            labels.clear()
            self.assertIsNone(measured.visible_output_tokens)
            self.assertTrue(measured.truncated)
            self.assertEqual(replace(measured, thinking_tokens=11).visible_output_tokens, 0)
            self.assertEqual(replace(measured, thinking_tokens=2).visible_output_tokens, 8)
            self.assertEqual(deepcopy(measured), measured)
            self.assertEqual(asdict(measured)["attribution"], {"project": "offline"})
            with self.assertRaises(TypeError):
                measured.attribution.update(project="other")

        def dispatch(api, snapshot):
            class Rename:
                def on_pipeline_event(self, event):
                    event.messages[0]["content"] = event.stage.value
                    return replace(event, request_id="updated")

            ext = Rename()
            manager = api.PipelineExtensionManager(hooks=ext, discover=False)
            manager.add(ext)
            return [asdict(manager.emit(
                stage, operation="test", messages=[{"content": ""}], outcome=snapshot(),
                headers={"local": "yes"}, metadata={"source": "explicit"},
            )) for stage in api.CANONICAL_PIPELINE_STAGES]

        self.assertEqual(dispatch(local, local.OutcomeSnapshot), dispatch(sdk, OutcomeSnapshot))

    def test_real_sdk_and_rust_lifecycle(self):
        import headroom as sdk
        from headroom_rust_sdk import RustSDK

        rust = RustSDK(port=self.port)
        opts = dict(model="local-estimation-v046", kompress_model="disabled",
                    verify_lossless=True, diagnostics=True)
        for blocks in (False, True):
            for operation in ("compress", "densify"):
                for protect in (False, True):
                    with self.subTest(blocks=blocks, operation=operation, protect=protect):
                        source = history(blocks, f"{operation}-{blocks}-{protect}")
                        original = deepcopy(source)
                        veto = ["1", 1] if protect else [99]
                        expected, actual = recorder(sdk, veto), recorder(local, veto)
                        reference = getattr(sdk, operation)(deepcopy(source), hooks=expected, **opts)
                        result = getattr(rust, operation)(source, hooks=actual, **opts)
                        names = ["pre", "bias", "protect", "input_received", "input_routed", "input_compressed"]
                        if not protect:
                            names.append("post")
                        self.assertEqual([name for name, *_ in actual.calls], names)
                        self.assertEqual(actual.calls, expected.calls)
                        self.assertEqual(result, reference)
                        self.assertEqual(result.tokens_saved > 0, not protect)
                        self.assertIs(result.lossless, True)
                        self.assertEqual(original, source)
                        if protect:
                            self.assertIs(result.messages[1], source[1])
                        elif operation == "densify":
                            # INPUT_COMPRESSED is pre-factoring, post_compress is final.
                            self.assertGreater(actual.calls[-2][1]["metadata"]["tokens_after"], result.tokens_after)

    def test_legacy_and_unused_hooks(self):
        from headroom_rust_sdk import RustSDK

        class Legacy:
            def pre_compress(self, messages, ctx):
                return messages

            def compute_biases(self, messages, ctx):
                return {}

            def post_compress(self, event):
                event.transforms_applied.clear()

        source = history(False, "legacy")
        rust = RustSDK(port=self.port)
        result = rust.densify(source, hooks=Legacy())
        self.assertGreater(result.tokens_saved, 0)
        self.assertTrue(result.transforms_applied)
        hooks = recorder(local, None)
        self.assertIs(rust.compress(source, optimize=False, hooks=hooks).messages, source)
        self.assertEqual(rust.densify([], hooks=hooks).messages, [])
        self.assertEqual(hooks.calls, [])

    def test_rewrites_and_failed_veto_do_not_lose_input(self):
        from headroom_rust_sdk import RustSDK

        class Rewrite(local.CompressionHooks):
            def pre_compress(self, messages, ctx):
                messages[0]["flag"] = 1  # bool and int compare equal in Python
                return messages

        class Broken(local.CompressionHooks):
            def protect_messages(self, messages, ctx):
                raise ValueError("unknown protection")

        class ReplaceView(local.CompressionHooks):
            def on_pipeline_event(self, event):
                return replace(event, messages=event.messages[:-1])

        class AlterAfterCompression(local.CompressionHooks):
            def on_pipeline_event(self, event):
                if event.stage == local.PipelineStage.INPUT_COMPRESSED:
                    event.messages[1]["content"] = ""

        class FailAfterCompression(local.CompressionHooks):
            def post_compress(self, event):
                raise RuntimeError("failure")

        rust = RustSDK(port=self.port)
        original = history(False, "untouched")
        original[0]["flag"] = True
        for hooks in (Rewrite(), Broken(), ReplaceView(), AlterAfterCompression(), FailAfterCompression()):
            with self.subTest(hook=type(hooks).__name__):
                source = deepcopy(original)
                result = rust.densify(source, hooks=hooks)
                self.assertIs(result.messages, source)
                self.assertEqual(result.tokens_saved, 0)
                self.assertIsNone(result.lossless)
                self.assertEqual(json.dumps(source), json.dumps(original))

    def test_veto_excludes_only_that_message_from_candidate_generation(self):
        from headroom_rust_compat import RustCompressor
        from headroom_rust_sdk import RustSDK

        source = history(False, "redacted")[:2] + history(True, "compressible")
        source[0]["tool_calls"][0]["id"] = source[1]["tool_call_id"] = "first"
        real = RustCompressor._request
        sent = []

        def observe(client, messages, model):
            sent.append(deepcopy(messages))
            return real(client, messages, model)

        with patch.object(RustCompressor, "_request", observe):
            result = RustSDK(port=self.port).densify(source, hooks=recorder(local, [1]))
        self.assertEqual(len(sent), 1)
        self.assertNotIn("redacted", json.dumps(sent[0]))
        self.assertEqual(source[2:], sent[0][2:])
        self.assertIs(result.messages[1], source[1])
        self.assertNotEqual(result.messages[3], source[3])
        self.assertGreater(result.tokens_saved, 0)
        self.assertTrue(result.lossless)


    def test_two_wires_preserve_independent_tables_and_positions(self):
        from headroom_rust_sdk import RustSDK, expand_compacted

        rust = RustSDK(port=self.port)
        for reverse in (False, True):
            first = history(reverse, "first")
            second = history(not reverse, "second")
            source = first[:2] + second
            original = deepcopy(source)
            result = rust.densify(source, hooks=local.CompressionHooks())
            self.assertIs(result.lossless, True)
            for idx, blocks in [(1, reverse), (3, not reverse)]:
                before, after = source[idx]["content"], result.messages[idx]["content"]
                if blocks:
                    before, after = before[0]["content"], after[0]["content"]
                self.assertEqual(expand_compacted(after), json.loads(before))
            self.assertEqual(source, original)
            self.assertEqual(result.messages[4:], original[4:])
