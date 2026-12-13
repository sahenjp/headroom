"""Synthetic tests: independent local stages vs an explicit SDK pipeline."""

from __future__ import annotations

from copy import deepcopy
from dataclasses import asdict
import inspect
import json
from math import isfinite
import random
from types import SimpleNamespace
import unittest

from headroom_analysis import CacheAligner, CacheAlignerConfig
from headroom_context import HeadroomConfig
from headroom_pipeline import ToolJsonMinifier, TransformPipeline

_MODEL = "local-character-v046"
_TEXT = r' {  "n" : -0, "ratio" : 1.2300e+04, "s" : "東京  \\ \" \u2603 \/ " } '
_EXPECTED = r'{"n":-0,"ratio":1.2300e+04,"s":"東京  \\ \" \u2603 \/ "}'
_STAGES = ("detector", "tools")


def _history(payload=_TEXT):
    return [{"role": "system", "content": "固定"},
            {"role": "user", "content": payload},
            {"role": "tool", "tool_call_id": "earlier", "content": payload},
            {"role": "assistant", "content": payload},
            {"role": "tool", "tool_call_id": "error", "content": payload, "is_error": True},
            {"role": "tool", "tool_call_id": "keep", "content": payload},
            {"role": "tool", "tool_call_id": "rows", "content": payload}]


def _local(stages=_STAGES, diff=True):
    cfg = HeadroomConfig(generate_diff_artifact=diff, discover_pipeline_extensions=False)
    local = {"detector": CacheAligner(CacheAlignerConfig(enabled=True)), "tools": ToolJsonMinifier()}
    return TransformPipeline(cfg, [local[key] for key in stages])


def _stable(test, result):
    # Times aren't reproducible. Check their keys, bounds and diff linkage
    # before comparing every other result field, including skip behavior.
    state = asdict(result)
    for duration in result.timing.values():
        test.assertTrue(isfinite(duration) and duration >= 0)
    if result.diff_artifact is not None:
        for diff in state["diff_artifact"]["transforms"]:
            test.assertEqual(diff.pop("duration_ms"), result.timing[diff["transform_name"]])
    state["timing"] = sorted(state["timing"])
    return state


class PipelineTests(unittest.TestCase):
    def test_exact_lexemes_protection_and_detachment(self):
        source = _history()
        source[0]["content"] = "2026-04-01T10:30:00Z"
        original = deepcopy(source)
        pipeline = _local()
        with self.assertNoLogs("headroom_analysis"):
            result = pipeline.simulate(source, _MODEL, model_limit=8000, frozen_message_count=3,
                                       tool_call_ids=("earlier", "rows", "error"), request_id="r1")
        self.assertEqual(source, original)
        self.assertEqual(result.messages[:-1], original[:-1])
        self.assertEqual(result.messages[-1]["content"], _EXPECTED)
        self.assertEqual(result.transforms_summary, {"tool_json_minifier": 1})
        self.assertEqual(result.warnings, [])
        self.assertEqual(result.diff_artifact.request_id, "r1")
        self.assertEqual(result.diff_artifact.total_tokens_saved, result.tokens_before - result.tokens_after)
        self.assertEqual([d.transform_name for d in result.diff_artifact.transforms],
                         ["cache_aligner", "tool_json_minifier"])
        result.messages[0]["content"] = "detached"
        with self.assertNoLogs("headroom_analysis"):
            replay = pipeline.apply(source, _MODEL, model_limit=8000, record_metrics=False)
        self.assertEqual(source, original)
        self.assertEqual(replay.messages, original)
        self.assertIn("iso8601=1", replay.warnings[0])
        self.assertNotIn(source[0]["content"], replay.warnings[0])
        self.assertEqual(replay.transforms_applied, [])

    def test_skip_ambiguous_unsafe_or_unprofitable_data(self):
        for payload in (' [ 1, ]', ' [ 1 ] [] ', ' "not rows" ', ' [ 1e777 ] ', ' [ NaN ] ',
                        ' { "x" : 3, "x" : 4 } ', r' [ "\ud800" ] ', '[1,2]', '[] ', '[' * 1800):
            with self.subTest(payload=payload[:20]):
                result = _local().simulate(_history(payload), _MODEL, model_limit=8000, tool_call_ids=("rows",))
                self.assertEqual(result.messages, _history(payload))
                self.assertEqual(result.tokens_before, result.tokens_after)
                self.assertEqual(result.transforms_applied, [])

    def test_no_defaults_providers_callbacks_or_foreign_records(self):
        class Foreign:
            def __getattr__(self, name):
                raise AssertionError("unexpected callback")

        class Custom(ToolJsonMinifier):
            pass

        with self.assertRaises(ValueError):
            TransformPipeline()
        with self.assertRaises(ValueError):
            TransformPipeline(transforms=[], provider=Foreign())
        with self.assertRaises(ValueError):
            TransformPipeline(transforms=[CacheAligner(), CacheAligner()])
        for item in (Foreign(), Custom()):
            with self.assertRaises(TypeError):
                TransformPipeline(transforms=[item])
        with self.assertRaises(ValueError):
            TransformPipeline(HeadroomConfig(discover_pipeline_extensions=False, store_url="ignored"),
                              [ToolJsonMinifier()])
        pipeline = _local()
        with self.assertRaises(ValueError):
            pipeline.apply([], _MODEL, model_limit=100)
        for options in ({"record_metrics": True}, {"model": "not-local"}, {"model_limit": False},
                        {"waste_messages": []}, {"extensions": [Foreign()]}, {"frozen_message_count": -1},
                        {"waste_signal_token_limit": 100001}, {"tool_call_ids": ("missing",)},
                        {"tool_call_ids": ("rows", "rows")}, {"tool_call_ids": (Foreign(),)}):
            with self.assertRaises(ValueError):
                pipeline.apply(_history(), **dict(dict(model=_MODEL, model_limit=4000, record_metrics=False),
                                                 **options))
        for source in ([Foreign()], [dict(role="user", content=Foreign())], _history() * 2,
                       [dict(role="system", content=[], metadata=Foreign())], _history("x" * 131073),
                       _history("x" * 90000), [dict(role="tool", content="[]", tool_call_id="k", status="error")]):
            with self.assertRaises((TypeError, ValueError)):
                pipeline.simulate(source, _MODEL, model_limit=4000)

    def test_per_call_opt_in_and_configuration_snapshot(self):
        config = HeadroomConfig(discover_pipeline_extensions=False, generate_diff_artifact=False)
        tool = ToolJsonMinifier()
        detector = CacheAligner(CacheAlignerConfig(enabled=True))
        stages = [tool, detector]
        pipeline = TransformPipeline(config, stages)
        config.generate_diff_artifact = True
        detector.config.enabled = False
        detector.apply = lambda *_: self.fail("called original")
        stages.clear()
        result = pipeline.simulate(_history(), _MODEL, model_limit=8000, tool_call_ids=("rows",))
        self.assertIsNone(result.diff_artifact)
        self.assertIn("cache_aligner", result.timing)
        self.assertEqual(result.messages[-1]["content"], _EXPECTED)
        again = pipeline.simulate(_history(), _MODEL, model_limit=8000)
        self.assertEqual(again.messages, _history())
        self.assertNotIn("tool_json_minifier", again.timing)


class _SDKMinifier:
    """Test-only custom stage backed by the actual v0.46 native minifier."""

    name = "tool_json_minifier"

    @staticmethod
    def _eligible(messages, options):
        for index, row in enumerate(messages):
            if (index >= options.get("frozen_message_count", 0) and row["role"] == "tool"
                    and not row.get("is_error", False)
                    and row["tool_call_id"] in options.get("tool_call_ids", ())):
                yield row

    def should_apply(self, messages, tokenizer, **options):
        return any(self._eligible(messages, options))

    def apply(self, messages, tokenizer, **options):
        from headroom import TransformResult
        from headroom._core import minify_json

        before = tokenizer.count_messages(messages)
        applied = []
        for row in self._eligible(messages, options):
            old = row["content"]
            try:
                new = minify_json(old)
            except ValueError:
                continue
            if new is not None and tokenizer.count_text(new) < tokenizer.count_text(old):
                row["content"] = new
                applied.append(self.name)
        return TransformResult(messages, before, tokenizer.count_messages(messages), applied)


def _reference(stages, diff):
    import headroom
    from headroom.tokenizers.estimator import CharacterCounter

    counter_only = SimpleNamespace(get_token_counter=lambda _: CharacterCounter(4.0))
    config = headroom.HeadroomConfig(generate_diff_artifact=diff, discover_pipeline_extensions=False)
    sdk = {"detector": headroom.CacheAligner(headroom.CacheAlignerConfig(enabled=True)), "tools": _SDKMinifier()}
    return headroom.TransformPipeline(config, [sdk[key] for key in stages], counter_only)


class PairedPipelineTests(unittest.TestCase):
    def _compare(self, source, *, stages=_STAGES, diff=True, method="simulate", **opts):
        reference = _reference(stages, diff)
        local = _local(stages, diff)
        if method == "apply":
            opts["record_metrics"] = False
        inputs = dict(model=_MODEL, model_limit=64000, request_id="abc", **opts)
        original = deepcopy(source)
        expected = getattr(reference, method)(source, **inputs)
        self.assertEqual(source, original)
        actual = getattr(local, method)(source, **inputs)
        self.assertEqual(source, original)
        self.assertEqual(_stable(self, actual), _stable(self, expected))
        return actual

    def test_exposed_signatures_limit_errors_and_empty_pipeline(self):
        import headroom

        for method in (None, "apply", "simulate"):
            a, b = TransformPipeline, headroom.TransformPipeline
            if method:
                a, b = getattr(a, method), getattr(b, method)
            self.assertEqual(inspect.signature(a), inspect.signature(b))
        for pipeline in (_local(), _reference(_STAGES, True)):
            with self.assertRaisesRegex(ValueError, "model_limit is required"):
                pipeline.simulate([], _MODEL)
        self._compare([], stages=(), diff=False)
        self._compare(_history(), stages=("detector",))
        self._compare(_history(), stages=("tools",))
        self._compare(_history()[1:], stages=_STAGES, tool_call_ids=("rows",))

    def test_live_frozen_error_and_system_warnings(self):
        source = _history()
        source[0]["content"] = "volatile 2026-04-01T10:30:00Z"
        for method in ("simulate", "apply"):
            for order in (_STAGES, _STAGES[::-1]):
                with self.assertLogs("headroom.transforms.cache_aligner", level="WARNING"):
                    live = self._compare(source, method=method, stages=order,
                                         tool_call_ids=("rows", "earlier", "error"))
                self.assertEqual(len(live.warnings), 1)
                self.assertEqual(live.transforms_summary, {"tool_json_minifier": 2})
                for n in (1, 3, len(source), len(source) + 1):
                    result = self._compare(source, method=method, stages=order, frozen_message_count=n,
                                           tool_call_ids=("rows", "earlier", "error"))
                    self.assertEqual(result.messages[:n], source[:n])
                    self.assertEqual(result.warnings, [])

    def test_actual_boundary_for_waste_detection(self):
        for saved in (100, 101):
            source = [{"role": "tool", "tool_call_id": "rows", "content": "[" + " " * (4 * saved) + "1]"}]
            inputs = dict(tool_call_ids=("rows",), stages=("tools",))
            result = self._compare(source, **inputs)
            self.assertEqual(result.tokens_before - result.tokens_after, saved)
            for offset in (-1, 0, 1):
                checked = self._compare(source, **inputs, waste_signal_token_limit=result.tokens_before + offset)
                self.assertEqual(checked.waste_signals is not None, saved > 100 and offset >= 0)

    def test_seeded_native_json_stage_and_diagnostic_fields(self):
        rng = random.Random(460)
        changed = 0
        for i in range(128):
            rows = [{"key": j, "value": rng.choice(["\n\t", " 雪 ", '" \\ "', "😀", None, True, -0.0])}
                    for j in range(1 + rng.randrange(40))]
            raw = json.dumps(rows if i % 2 else {"data": rows}, indent=rng.randrange(5),
                             ensure_ascii=bool(i % 3))
            original = [{"role": "tool", "tool_call_id": "rows", "content": raw}]
            result = self._compare(original, diff=bool(i % 2), tool_call_ids=("rows",))
            changed += result.tokens_after < result.tokens_before
            self.assertEqual(json.loads(result.messages[0]["content"]), json.loads(raw))
        self.assertEqual(changed, 128)

    def test_stricter_than_native_minifier_on_ambiguous_input(self):
        from headroom._core import minify_json

        for raw in (' { "x" : 1, "x" : 2 } ', ' [ 1e777 ] ', r' [ "\ud800" ] '):
            native = minify_json(raw)
            self.assertIsInstance(native, str)
            self.assertNotEqual(native, raw)
            source = _history(raw)
            result = _local().simulate(source, _MODEL, model_limit=8000, tool_call_ids=("rows",))
            self.assertEqual(result.messages, source)
