"""Offline v0.46 cache dispatch: selected public contracts, no external hooks."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from copy import copy, deepcopy
from dataclasses import asdict
from datetime import datetime, timedelta, timezone
import inspect
from pathlib import Path
import sys
import tempfile
import unittest

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from headroom_cache_dispatch import CacheOptimizerConfig, CacheOptimizerRegistry, ClientCachePreview, _query
from headroom_cache_policy import CacheConfig, OptimizationContext
from verify_cache_policy import _snapshot


def _sample():
    return [
        {"role": "system", "content": "The policy   is static. " * 220},
        {"role": "user", "content": [{"type": "image"}, {"type": "text", "text": "question"}]},
    ]


class CacheDispatchTests(unittest.TestCase):
    def test_no_class_or_client_aliases(self):
        get = CacheOptimizerRegistry.get
        self.assertIsNot(get("openai"), get("openai"))
        local = CacheOptimizerRegistry()
        for owner in (local, ClientCachePreview("openai")):
            for clone in (copy, deepcopy):
                with self.assertRaisesRegex(TypeError, "fresh"):
                    clone(owner)
        cfg = CacheConfig(min_cacheable_tokens=1)
        first = local.get("google", config=cfg)
        first.register_cache("fixture", "hash", 100, datetime.now(timezone.utc) + timedelta(hours=1))
        self.assertEqual(cfg.min_cacheable_tokens, 1)
        self.assertIs(first, local.get("google", tier="enterprise", config=cfg))
        for isolated in (CacheOptimizerRegistry().get("google", config=cfg), get("google", config=cfg),
                         local.get("google", config=cfg, cached=False), local.get("google", config=deepcopy(cfg))):
            self.assertEqual(isolated.export_cache_registry(), [])
        cfg.min_cacheable_tokens = 40_000
        self.assertEqual(local.get("google", config=cfg).export_cache_registry(), [])
        self.assertEqual(local.get("google", config=cfg).config.min_cacheable_tokens, 40_000)
        with self.assertRaises(ValueError):
            cfg.semantic_cache_enabled = True
            local.get("google", config=cfg)

    def test_no_discovery_foreign_objects_or_semantic_cache(self):
        class Foreign:
            def __deepcopy__(self, memo):
                raise AssertionError("unexpected copy hook")

        self.assertFalse(hasattr(CacheOptimizerRegistry, "register"))
        with self.assertRaises(KeyError):
            CacheOptimizerRegistry.get("module.factory")
        with self.assertRaises(TypeError):
            CacheOptimizerRegistry.get("openai", config=Foreign())
        with self.assertRaises(ValueError):
            CacheOptimizerRegistry.get("openai", config=CacheConfig(date_patterns=[Foreign()]))
        with self.assertRaises(ValueError):
            ClientCachePreview("openai", CacheOptimizerConfig(enable_semantic_cache=True))
        planner = ClientCachePreview("openai")
        recursive = []
        recursive.append(recursive)
        for history in ([{"content": Foreign()}], [{"loop": recursive}], [{"nested": {1: "value"}}],
                        [{"x": float("nan")}], [{"content": "a" * (2 * 1024 * 1024)}], [{}] * 2049):
            with self.assertRaises(ValueError):
                planner.preview(history, model="local")
        self.assertIsNone(ClientCachePreview("module.factory").preview([], model="local"))
        self.assertIsNone(ClientCachePreview("google", CacheOptimizerConfig(enabled=False)).preview([], model="local"))
        for mode in ("audit", "simulate"):
            self.assertIsNone(planner.preview(_sample(), model="local", headroom_mode=mode))
        self.assertIsNone(planner.preview(_sample(), model="local").metrics.previous_prefix_hash)

    def test_private_prefixes_and_bounded_eviction(self):
        cfg = CacheOptimizerConfig()
        first, second = ClientCachePreview("OpenAI", cfg), ClientCachePreview("OpenAI", cfg)
        cfg.enabled = False
        history = _sample()
        result = first.preview(history, model="a")
        digest = result.metrics.stable_prefix_hash
        result.metrics.stable_prefix_hash = "edited"
        result.messages[0]["content"] = "edited"
        self.assertEqual(history, _sample())
        self.assertIsNone(second.preview(history, model="a").metrics.previous_prefix_hash)
        self.assertIsNone(first.preview(history, model="b").metrics.previous_prefix_hash)
        self.assertEqual(first.preview(history, model="a").metrics.previous_prefix_hash, digest)
        for index in range(7):
            first.preview(history, model=str(index))
        self.assertEqual(first.preview(history, model="a").metrics.previous_prefix_hash, digest)
        self.assertIsNone(first.preview(history, model="b").metrics.previous_prefix_hash)
        registry = CacheOptimizerRegistry()
        configs = [CacheConfig() for _ in range(17)]
        entries = [registry.get("openai", config=cfg) for cfg in configs]
        self.assertIsNot(entries[0], registry.get("openai", config=configs[0]))

    def test_concurrent_preview_isolation(self):
        factory = CacheOptimizerRegistry()
        cfg = CacheConfig()
        clients = [ClientCachePreview("openai") for _ in range(4)]
        history = _sample()

        def run(i):
            optimizer = factory.get("anthropic", config=cfg)
            metrics = clients[i % 4].preview(history, model="local").metrics
            return optimizer, metrics.previous_prefix_hash

        with ThreadPoolExecutor(max_workers=4) as pool:
            calls = list(pool.map(run, range(16)))
        self.assertTrue(all(optimizer is calls[0][0] for optimizer, _ in calls))
        for i in range(4):
            self.assertEqual(sum(previous is None for _, previous in calls[i::4]), 1)
        self.assertEqual(history, _sample())


def reference_client(root, provider_name, **settings):
    """An actual SDK client with a local estimator, isolated storage and no transport."""
    import headroom
    from headroom.tokenizers.estimator import EstimatingTokenCounter

    class Local(headroom.Provider):
        name = provider_name

        def get_token_counter(self, model):
            return EstimatingTokenCounter()

        def get_context_limit(self, model):
            return 200_000

        def supports_model(self, model):
            return model == "local-estimation-v046"

    config = headroom.HeadroomConfig(
        default_mode=headroom.HeadroomMode.OPTIMIZE, discover_pipeline_extensions=False,
        cache_optimizer=headroom.CacheOptimizerConfig(**settings),
    )
    return headroom.HeadroomClient(original_client=None, provider=Local(), config=config, store_url="sqlite://" +
                                   str(Path(root) / "dispatch.db"))


class PairedCacheDispatchTests(unittest.TestCase):
    def test_builtin_dispatch_names_tiers_and_errors(self):
        import headroom as sdk

        local, pinned = CacheOptimizerRegistry(), sdk.CacheOptimizerRegistry
        self.assertIsNot(type(local), pinned)
        for name in ("list_providers", "list_all", "get", "is_registered"):
            self.assertEqual(inspect.signature(getattr(local, name)), inspect.signature(getattr(pinned, name)))
        self.assertEqual(local.list_providers(), pinned.list_providers())
        self.assertEqual(local.list_all(), pinned.list_all())
        for name in (*local.list_all(), "OpenAI", "unknown-provider"):
            self.assertEqual(local.is_registered(name), pinned.is_registered(name))
            if not local.is_registered(name):
                with self.assertRaises(KeyError) as actual:
                    local.get(name)
                with self.assertRaises(KeyError) as expected:
                    pinned.get(name)
                self.assertEqual(actual.exception.args, expected.exception.args)
                continue
            a, b = CacheConfig(min_cacheable_tokens=2048), sdk.CacheConfig(min_cacheable_tokens=2048)
            left, right = local.get(name, config=a), pinned.get(name, config=b)
            self.assertIsNot(type(left), type(right))
            self.assertEqual(asdict(left.config), asdict(right.config))
            self.assertEqual((left.name, left.provider, left.strategy.value),
                             (right.name, right.provider, right.strategy.value))
            for tier in ("oss", "enterprise"):
                for cached in (True, False):
                    self.assertEqual(local.get(name, tier, a, cached=cached) is left,
                                     pinned.get(name, tier, b, cached=cached) is right)
            self.assertEqual(_snapshot(left.optimize(_sample(), OptimizationContext())),
                             _snapshot(right.optimize(_sample(), sdk.OptimizationContext())))

    def test_real_client_selection_config_and_query(self):
        import headroom as sdk

        self.assertIsNot(CacheOptimizerConfig, sdk.CacheOptimizerConfig)
        self.assertEqual(inspect.signature(CacheOptimizerConfig), inspect.signature(sdk.CacheOptimizerConfig))
        self.assertEqual(asdict(CacheOptimizerConfig()), asdict(sdk.CacheOptimizerConfig()))
        for provider, settings in (("OpenAI", {}), ("Google", {"min_cacheable_tokens": 27}),
                                   ("anthropic", {"min_cacheable_tokens": 2048, "auto_detect_provider": False}),
                                   ("unknown", {}), ("openai", {"enabled": False})):
            local = ClientCachePreview(provider, CacheOptimizerConfig(**settings))
            with tempfile.TemporaryDirectory() as tmp, reference_client(tmp, provider, **settings) as client:
                picked = client.get_stats()["config"]["cache_optimizer"]
                for source in (_sample(), [{"role": "user", "content": "original"},
                                           {"role": "assistant", "content": "answer"},
                                           {"role": "user", "content": [{"type": "text", "text": "last"}]}],
                               [{"role": "user", "content": [{"type": "image"}]}], []):
                    self.assertEqual(_query(source), client._extract_query(source))
                    plan = local.preview(source, model="local-estimation-v046")
                    if picked is None:
                        self.assertIsNone(plan)
                    else:
                        context = sdk.OptimizationContext(provider=provider.lower(), model="local-estimation-v046",
                                                          query=client._extract_query(source))
                        expected = client._cache_optimizer.optimize(deepcopy(source), context)
                        self.assertEqual(_snapshot(plan), _snapshot(expected))
                self.assertEqual(client.get_stats()["session"]["requests_total"], 0)


if __name__ == "__main__":
    from headroom_reference import isolate_worker, verify_runtime

    if len(sys.argv) != 1 or not __debug__:
        raise SystemExit("usage: python -IB verify_cache_dispatch.py")
    with tempfile.TemporaryDirectory() as tmp:
        blocked = isolate_worker(tmp)
        verify_runtime()
        suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
        if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() or blocked:
            raise SystemExit(1)
