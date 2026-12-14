"""Offline registry lifecycle checks: python3 -IBS verify_registry.py."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sys
import unittest


class RegistryTests(unittest.TestCase):
    def test_tiers_and_reports(self):
        local = sdk.CacheOptimizerRegistry()
        base = local.get("openai")
        self.assertIs(local.get("openai", tier="enterprise"), base)
        local.register("openai-enterprise", sdk.GoogleCacheOptimizer)
        self.assertIs(local.get("openai", tier="oss"), base)
        paid = local.get("openai", tier="enterprise")
        self.assertIs(paid, local.get("openai-enterprise"))
        self.assertIsNot(paid, local.get("google"))
        self.assertIsNot(paid, local.get("openai", tier="enterprise", cached=False))
        self.assertEqual(paid.provider, "google")
        self.assertEqual(local.list_providers(), ["anthropic", "google", "openai"])
        self.assertIn("openai-enterprise", local.list_all())
        local.register("demo-fast-v2", sdk.AnthropicCacheOptimizer)
        self.assertIn("demo", local.list_providers())
        self.assertIs(local.get("demo", tier="fast-v2"), local.get("demo-fast-v2"))
        self.assertRaises(KeyError, local.get, "demo")
        local.unregister("openai-enterprise")
        self.assertIs(local.get("openai", tier="enterprise"), base)

    def test_exact_invalidation(self):
        local = sdk.CacheOptimizerRegistry()
        local.register("lab", sdk.GoogleCacheOptimizer)
        local.register("lab-fast", sdk.GoogleCacheOptimizer)
        a, b = sdk.CacheConfig(), sdk.CacheConfig()
        configs = (None, a, b)
        original = [local.get("lab", config=cfg) for cfg in configs]
        tier = local.get("lab", tier="fast", config=a)
        with self.assertRaisesRegex(ValueError, "already registered"):
            local.register("lab", sdk.OpenAICacheOptimizer)
        for cfg, prev in zip(configs, original, strict=True):
            self.assertIs(local.get("lab", config=cfg), prev)
        local.register("lab", sdk.GoogleCacheOptimizer, override=True)
        for cfg, prev in zip(configs, original, strict=True):
            self.assertIsNot(local.get("lab", config=cfg), prev)
        local.register("lab", sdk.OpenAICacheOptimizer, override=True)
        self.assertEqual(local.get("lab", config=a).provider, "openai")
        self.assertIs(tier, local.get("lab-fast", config=a))
        a.min_cacheable_tokens += 1
        self.assertIsNot(tier, local.get("lab-fast", config=a))
        local.unregister("lab")
        local.unregister("lab")
        self.assertRaises(KeyError, local.get, "lab")
        self.assertEqual(local.get("lab", tier="fast").provider, "google")

    def test_registry_lifetime(self):
        kind = sdk.CacheOptimizerRegistry
        local, separate = kind(), kind()
        builtin = local.get("openai")
        other = separate.get("openai")
        local.register("openai", sdk.GoogleCacheOptimizer, override=True)
        local.register("local", sdk.GoogleCacheOptimizer)
        self.assertEqual(local.get("openai").provider, "google")
        for owner in (kind, separate):
            self.assertFalse(owner.is_registered("local"))
            self.assertEqual(owner.get("openai").provider, "openai")
        for name in ("register", "unregister", "clear", "reset_to_defaults"):
            self.assertFalse(hasattr(kind, name))
        self.assertIsNot(kind.get("openai"), kind.get("openai"))
        local.clear()
        self.assertEqual(local.list_all(), [])
        self.assertRaises(KeyError, local.get, "openai")
        local.register("openai", sdk.OpenAICacheOptimizer)
        restored = local.get("openai")
        self.assertIsNot(restored, builtin)
        local.reset_to_defaults()
        self.assertIsNot(restored, local.get("openai"))
        self.assertIs(other, separate.get("openai"))
        self.assertEqual(local.list_all(), kind.list_all())

    def test_only_exact_local_builtins(self):
        class Foreign:
            def __eq__(self, other):
                raise AssertionError("foreign comparison")

            def __call__(self, *args):
                raise AssertionError("foreign factory")

        class Subclass(sdk.OpenAICacheOptimizer):
            pass

        local = sdk.CacheOptimizerRegistry()
        original = local.get("openai")
        for value in (Foreign(), Foreign, Subclass, original, "openai", None):
            self.assertRaises(TypeError, local.register, "openai", value, override=True)
        self.assertRaises(TypeError, local.register, "openai", sdk.GoogleCacheOptimizer, override=1)
        self.assertRaises(TypeError, local.register, Foreign(), sdk.OpenAICacheOptimizer)
        self.assertRaises(TypeError, local.unregister, Foreign())
        self.assertRaises(KeyError, local.get, "missing", config=Foreign())
        self.assertRaises(TypeError, local.get, "openai", config=Foreign())
        self.assertIs(original, local.get("openai"))
        for name in ("", "-", "a b", "日本", "A" * 129):
            self.assertRaises(ValueError, local.register, name, sdk.GoogleCacheOptimizer)
        local.register("A" * 128, sdk.GoogleCacheOptimizer)
        self.assertIs(local.get("A" * 128), local.get("A" * 128))
        local.register("B" * 126 + "-x", sdk.AnthropicCacheOptimizer)
        self.assertIs(local.get("B" * 126, tier="x"), local.get("B" * 126 + "-x"))

    def test_capacity_and_reuse(self):
        local = sdk.CacheOptimizerRegistry()
        for i in range(61):
            local.register(f"test{i}", sdk.AnthropicCacheOptimizer)
        self.assertEqual(len(local.list_all()), 64)
        self.assertRaises(ValueError, local.register, "extra", sdk.OpenAICacheOptimizer)
        local.register("test0", sdk.GoogleCacheOptimizer, override=True)
        self.assertEqual(local.get("test0").provider, "google")
        local.unregister("test0")
        local.register("extra", sdk.OpenAICacheOptimizer)
        self.assertEqual(len(local.list_all()), 64)

    def test_duplicate_registration_is_atomic(self):
        reg = sdk.CacheOptimizerRegistry()

        def insert(_):
            try:
                reg.register("dup", sdk.OpenAICacheOptimizer)
                return True
            except ValueError:
                return False

        with ThreadPoolExecutor(max_workers=4) as pool:
            self.assertEqual(sum(pool.map(insert, range(16))), 1)
            resolved = list(pool.map(reg.get, ["dup"] * 16))
        self.assertTrue(all(planner is resolved[0] for planner in resolved))


if __name__ == "__main__":
    if not (sys.flags.isolated and sys.flags.no_site and sys.dont_write_bytecode and __debug__):
        raise SystemExit("run with python3 -IBS")
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from verify_native import NoBridge

    sys.meta_path.insert(0, NoBridge())
    import headroom_native as sdk

    unittest.main()
