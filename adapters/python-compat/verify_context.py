"""Local v0.46 config and model-budget tests. No plugin or provider transport."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, fields, FrozenInstanceError
import inspect
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from headroom_context import ClientContext, HeadroomConfig, HeadroomMode, SmartCrusherConfig


class ContextTests(unittest.TestCase):
    def test_private_snapshots_and_fresh_defaults(self):
        a = HeadroomConfig(model_context_limits={"demo": 16384})
        b = HeadroomConfig()
        for attr in ("pipeline_extensions", "model_context_limits", "cache_aligner", "cache_optimizer",
                     "smart_crusher", "prefix_freeze", "ccr"):
            self.assertIsNot(getattr(a, attr), getattr(b, attr))
        a.smart_crusher.anchor.max_anchor_slots = 123
        a.smart_crusher.relevance.tier = "bm25"
        self.assertEqual(b.smart_crusher.anchor.max_anchor_slots, 12)
        self.assertEqual(b.smart_crusher.relevance.tier, "hybrid")
        overrides = {"demo": 12000, "demo-new": 32000}
        first = ClientContext(config=a, model_context_limits=overrides)
        second = ClientContext(config=a)
        self.assertEqual(a.model_context_limits, {"demo": 16384})
        overrides.clear()
        a.model_context_limits.clear()
        a.smart_crusher.enabled = False
        a.output_buffer_tokens = 1
        self.assertTrue(first.smart_crusher_enabled)
        self.assertEqual(first.resolve("demo-new-v2").model_limit, 32000)
        self.assertEqual(first.resolve("demo").output_buffer, 4000)
        self.assertEqual(second.resolve("demo-new-v2").model_limit, 16384)
        with self.assertRaises(FrozenInstanceError):
            first.output_buffer_tokens = 3
        with ThreadPoolExecutor(max_workers=4) as pool:
            counts = list(pool.map(lambda plan: plan.resolve("demo").model_limit, [first, second] * 10))
        self.assertEqual(counts, [12000, 16384] * 10)

    def test_priority_buffer_and_shortfall(self):
        settings = HeadroomConfig(output_buffer_tokens=127, default_mode=HeadroomMode.SIMULATE,
                                  model_context_limits={"d": 500, "demo": 1000, "demo-v2": 2000})
        policy = ClientContext(config=settings, default_mode="optimize")
        self.assertEqual(policy.mode, HeadroomMode.SIMULATE)
        self.assertEqual(policy.resolve("demo-v2", provider_limit=8).model_limit, 2000)
        self.assertEqual(policy.resolve("demo-v2-extra").model_limit, 2000)
        self.assertEqual(policy.resolve("demo-ä").model_limit, 1000)
        self.assertEqual(policy.resolve("Demo", provider_limit=99).model_limit, 99)
        self.assertEqual(policy.resolve("d", headroom_output_buffer_tokens=0).remaining(374), -1)
        self.assertEqual(policy.resolve("d", headroom_output_buffer_tokens=100).remaining(400), 0)
        self.assertEqual(ClientContext(config=HeadroomConfig(output_buffer_tokens=0))
                         .resolve("other", provider_limit=25).remaining(10), 15)
        with self.assertRaises(ValueError):
            ClientContext(default_mode="invalid", config=settings)

    def test_no_plugins_ambient_flags_or_custom_objects(self):
        class Foreign:
            def __bool__(self):
                raise AssertionError("executed a foreign value")

            def __deepcopy__(self, memo):
                raise AssertionError("executed a copy hook")

        with patch.dict(os.environ, {"HEADROOM_ROLLOUT_CHANNEL": "dev", "OMLX_TARGET_API_URL": "ignored",
                                     "HEADROOM_FEATURES": "tool_result_interceptors"}):
            cfg = HeadroomConfig(intercept_tool_results=True)
        self.assertIsNone(cfg.omlx_target_api_url)
        self.assertFalse(cfg.rollout.is_enabled("tool-result-interceptors"))
        self.assertEqual(cfg.rollout.to_dict()["features"][-1]["decision"], "blocked_by_channel")
        cfg.pipeline_extensions.append(Foreign())
        with self.assertRaises(ValueError):
            ClientContext(config=cfg)
        with self.assertRaises(TypeError):
            ClientContext(config=Foreign())
        for limits in (Foreign(), {"demo": False}, {"demo": 0}, {"a": Foreign()}, {1: 10},
                       {"a" * 257: 1}, {str(i): 1 for i in range(4097)}):
            with self.assertRaises(ValueError):
                ClientContext(model_context_limits=limits)
        ctx = ClientContext()
        for kwargs in ({}, {"provider_limit": 0}, {"provider_limit": True},
                       {"provider_limit": 1, "headroom_output_buffer_tokens": Foreign()},
                       {"provider_limit": 1, "headroom_output_buffer_tokens": -1}):
            with self.assertRaises(ValueError):
                ctx.resolve("model", **kwargs)


def reference_client(root, cfg, **kwargs):
    """Exercise the pinned public client with isolated storage and a local estimator."""
    import headroom
    from headroom.tokenizers.estimator import EstimatingTokenCounter

    class Local(headroom.Provider):
        name = "local-budget"

        def get_token_counter(self, model):
            return EstimatingTokenCounter()

        def get_context_limit(self, model):
            return 200_000

        def supports_model(self, model):
            return True

    return headroom.HeadroomClient(original_client=None, provider=Local(), config=cfg,
                                   store_url="sqlite://" + str(Path(root) / "projection.db"), **kwargs)


class PairedContextTests(unittest.TestCase):
    def test_nested_config_and_stable_rollout(self):
        import headroom as sdk
        from headroom.rollout import resolve_rollout

        for ours, theirs in ((HeadroomConfig, sdk.HeadroomConfig), (SmartCrusherConfig, sdk.SmartCrusherConfig)):
            self.assertIsNot(ours, theirs)
            self.assertEqual(inspect.signature(ours), inspect.signature(theirs))
            self.assertEqual([f.name for f in fields(ours)], [f.name for f in fields(theirs)])
        self.assertEqual(asdict(SmartCrusherConfig()), asdict(sdk.SmartCrusherConfig()))
        for intercept, legacy in ((False, None), (False, False), (True, True)):
            args = dict(content_router_enabled=legacy, intercept_tool_results=intercept, output_buffer_tokens=3011,
                        model_context_limits={"α": 1000}, discover_pipeline_extensions=False)
            actual = HeadroomConfig(**args)
            requested = ("tool_result_interceptors",) if intercept else ()
            expected = sdk.HeadroomConfig(**args, rollout=resolve_rollout({}, requested=requested))
            left, right = asdict(actual), asdict(expected)
            left["rollout"], right["rollout"] = actual.rollout.to_dict(), expected.rollout.to_dict()
            self.assertEqual(left, right)
            self.assertNotIn("content_router_enabled", left)
            for item in right["rollout"]["features"]:
                name = item["name"]
                self.assertEqual(actual.rollout.is_enabled(name), expected.rollout.is_enabled(name))
                self.assertEqual(actual.rollout.is_available(name), expected.rollout.is_available(name))
            with self.assertRaises(KeyError):
                actual.rollout.is_enabled("unknown")

    def test_exact_prefix_case_and_explicit_precedence(self):
        import headroom as sdk

        pairs = [("α", 32), ("α-v2", 64), ("α-v2.1", 96), ("Demo", 128)]
        for limits in (dict(pairs), dict(reversed(pairs)), dict(pairs + [("", 17)]), {"Demo": 0, "α": -1}):
            a, b = HeadroomConfig(model_context_limits=limits), sdk.HeadroomConfig(model_context_limits=limits)
            for model in ("α", "α-v2", "α-v2.1-2026", "Demo", "demo", "demo-v1", "β", ""):
                self.assertEqual(a.get_context_limit(model), b.get_context_limit(model))
        for enabled, align, mode in ((True, False, "audit"), (False, True, "optimize"), (True, True, "simulate")):
            cfg = HeadroomConfig(default_mode=HeadroomMode(mode), model_context_limits={"prefix": 8100})
            cfg.smart_crusher.enabled, cfg.cache_aligner.enabled = enabled, align
            context = ClientContext(config=cfg, default_mode="optimize", model_context_limits={"prefix-v": 7000})
            ref = sdk.HeadroomConfig(default_mode=sdk.HeadroomMode(mode), model_context_limits={"prefix": 8100},
                                     discover_pipeline_extensions=False)
            ref.smart_crusher.enabled, ref.cache_aligner.enabled = enabled, align
            with tempfile.TemporaryDirectory() as tmp, reference_client(
                tmp, ref, default_mode="optimize", model_context_limits={"prefix-v": 7000}
            ) as official:
                actual = official.get_stats()
                self.assertEqual(context.mode.value, actual["config"]["mode"])
                self.assertEqual(actual["transforms"], dict(smart_crusher_enabled=context.smart_crusher_enabled,
                                                            cache_aligner_enabled=context.cache_aligner_enabled))
                self.assertEqual(official.validate_setup()["config"]["ok"], mode != "simulate")
                for model in ("prefix", "prefix-v2", "other"):
                    self.assertEqual(context.resolve(model, provider_limit=200_000).model_limit,
                                     official._get_context_limit(model))


if __name__ == "__main__":
    from headroom_reference import isolate_worker, verify_runtime

    if len(sys.argv) != 1 or not __debug__:
        raise SystemExit("usage: python -IB verify_context.py")
    with tempfile.TemporaryDirectory() as tmp:
        blocked = isolate_worker(tmp)
        verify_runtime()
        suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
        if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() or blocked:
            raise SystemExit(1)
