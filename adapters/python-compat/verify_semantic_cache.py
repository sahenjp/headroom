"""Offline exact replay; real pinned public SDK methods, synthetic text only."""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from copy import copy, deepcopy
from dataclasses import asdict, replace
from datetime import datetime
from hashlib import sha256
import inspect
from pathlib import Path
import pickle
import random
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import headroom_semantic_cache as local
from verify_cache_policy import _snapshot


def _context(api=local, provider="anthropic", tenant=1, scope=7, **kw):
    return api.OptimizationContext(provider=provider, model="offline-v1",
                                   metadata=dict(tenant_id=tenant, authorization_scope_id=scope), **kw)


def _messages(first="Static policy. " * 360):
    return [{"role": "system", "content": first},
            {"role": "user", "content": [{"type": "text", "text": "続けて"}]}]


class SemanticTests(unittest.TestCase):
    def test_only_explicit_complete_partitions(self):
        layer = local.SemanticCacheLayer(local.AnthropicCacheOptimizer())
        ctx = _context()
        for bad in (None, local.OptimizationContext(), replace(ctx, provider="openai"),
                    replace(ctx, model=""), replace(ctx, previous_prefix_hash="prior"),
                    replace(ctx, metadata={"tenant_id": 1}), _context(scope=True), _context(tenant=0),
                    replace(ctx, metadata={**ctx.metadata, "other": "example"})):
            with self.assertRaises(ValueError):
                layer.store_response(_messages(), "fixture", bad)
            with self.assertRaises(ValueError):
                layer.process(_messages(), bad)
        for digest, namespace in ((None, ""), ("a" * 64, ""), ("a" * 24, "1:2"),
                                  ("a" * 64, "01:2"), ("a" * 64, "other")):
            with self.assertRaises(ValueError):
                layer.cache.put("test", "fixture", digest, namespace)
            with self.assertRaises(ValueError):
                layer.cache.get("test", digest, namespace)
        self.assertEqual(layer.cache.get_stats()["entries"], 0)
        self.assertEqual(layer.cache.get_stats()["misses"], 0)

    def test_no_foreign_objects_embeddings_or_ignored_fields(self):
        class Foreign:
            def __call__(self, *_):
                raise AssertionError("callback ran")

            def __deepcopy__(self, *_):
                raise AssertionError("foreign copy ran")

            def __str__(self):
                raise AssertionError("foreign conversion ran")

        optimizer = local.AnthropicCacheOptimizer()
        for obj in (Foreign(), local.SemanticCacheConfig()):
            with self.assertRaises(TypeError):
                local.SemanticCacheLayer(obj)
        with self.assertRaises(TypeError):
            local.SemanticCacheLayer(optimizer, embedding_fn=Foreign())
        with self.assertRaises(TypeError):
            local.SemanticCache(embedding_fn=Foreign())
        for kw in ({"ttl_seconds": 0}, {"ttl_seconds": True}, {"max_entries": 0},
                   {"max_entries": 1001}, {"similarity_threshold": float("nan")}):
            with self.assertRaises(ValueError):
                local.SemanticCacheLayer(optimizer, **kw)
        layer = local.SemanticCacheLayer(optimizer, max_entries=1)
        layer.store_response(_messages(), "kept", _context())
        for candidate in ([], _messages(Foreign()), _messages("x" * 131073), _messages("\ud800"),
                          _messages([{"type": "image"}]), [{"role": "user", "content": "x", "extra": "x"}]):
            with self.assertRaises(ValueError):
                layer.store_response(candidate, "new", _context())
        for response in (Foreign(), {"text": Foreign()}, {"text": "x", "extra": 1}, "x" * 16385):
            with self.assertRaises(ValueError):
                layer.store_response(_messages("different"), response, _context())
        for owner in (layer, layer.cache):
            for fn in (copy, deepcopy, pickle.dumps):
                with self.assertRaises(TypeError):
                    fn(owner)
        self.assertEqual(layer.process(_messages(), _context()).cached_response, "kept")
        self.assertEqual(layer.cache.get_stats()["evictions"], 0)

    def test_response_and_planner_isolation(self):
        planner = local.AnthropicCacheOptimizer()
        planner.optimize(_messages(), _context())
        a, b = (local.SemanticCacheLayer(planner) for _ in range(2))
        messages = _messages()
        response = {"text": "alpha"}
        self.assertIsNone(a.process(messages, _context()).metrics.previous_prefix_hash)
        self.assertIsNotNone(a.process(messages, _context()).metrics.previous_prefix_hash)
        a.store_response(messages, response, _context())
        response.clear()
        got = a.process(messages, _context())
        got.cached_response.clear()
        got.messages[0].clear()
        self.assertEqual(a.process(messages, _context()).cached_response, {"text": "alpha"})
        self.assertEqual(messages, _messages())
        for obj, ctx in ((a, _context(tenant=2)), (a, _context(scope=8)), (b, _context())):
            result = obj.process(messages, ctx)
            self.assertFalse(result.semantic_cache_hit)
            self.assertIsNone(result.metrics.previous_prefix_hash)
        for tenant in range(10, 19):
            a.process(_messages("other"), _context(tenant=tenant))
        self.assertIsNone(a.process(_messages("other"), _context()).metrics.previous_prefix_hash)

    def test_short_handle_cannot_substitute_an_identity(self):
        with patch.object(local, "_key", return_value="f" * 24):
            layer = local.SemanticCacheLayer(local.OpenAICacheOptimizer())
            ctx = _context(provider="openai")
            messages = _messages("original")
            layer.store_response(messages, "original reply", ctx)
            for other, changed in ((messages, _context(provider="openai", scope=99)),
                                   (_messages("new history"), ctx)):
                self.assertFalse(layer.process(other, changed).semantic_cache_hit)
                with self.assertRaises(ValueError):
                    layer.store_response(other, "wrong", changed)
            self.assertIsNone(layer.cache.get("original", "f" * 64, "1:7"))
            self.assertEqual(layer.process(messages, ctx).cached_response, "original reply")

    def test_requires_explicit_fill_and_full_request_identity(self):
        layer = local.SemanticCacheLayer(local.OpenAICacheOptimizer())
        ctx = _context(provider="openai")
        for _ in range(2):
            self.assertFalse(layer.process(_messages(), ctx).semantic_cache_hit)
        self.assertEqual(layer.cache.get_stats()["entries"], 0)
        layer.store_response(_messages(), "saved", ctx)
        self.assertFalse(layer.process(_messages("different first message"), ctx).semantic_cache_hit)
        self.assertTrue(layer.process(_messages(), ctx).semantic_cache_hit)
        digest = sha256(b"fixture").hexdigest()
        direct = local.SemanticCache()
        direct.put("continue", "saved", digest, "1:7")
        self.assertIsNone(direct.get("query changed", digest, "1:7"))
        self.assertIsNone(direct.get("continue", digest, "1:8"))
        self.assertEqual(direct.get("continue", digest, "1:7").response, "saved")

    def test_concurrent_scopes(self):
        layer = local.SemanticCacheLayer(local.GoogleCacheOptimizer(), max_entries=16)
        messages = _messages("same history")

        def replay(i):
            ctx = _context(provider="google", tenant=i % 4 + 1, scope=i // 4 + 1)
            layer.store_response(messages, str(i), ctx)
            for _ in range(8):
                self.assertEqual(layer.process(messages, ctx).cached_response, str(i))

        with ThreadPoolExecutor(max_workers=4) as workers:
            list(workers.map(replay, range(16)))
        self.assertEqual(layer.cache.get_stats(), dict(entries=16, max_entries=16, hits=128,
                                                      misses=0, hit_rate=1.0, evictions=0))


class PairedSemanticTests(unittest.TestCase):
    def test_signatures_and_stable_clock_lifecycle(self):
        import headroom as sdk
        from headroom.cache.semantic import SemanticCacheConfig

        for cls, methods in (("SemanticCache", ("get", "put", "clear", "invalidate", "get_stats")),
                             ("SemanticCacheLayer", ("process", "store_response", "get_stats"))):
            a, b = getattr(local, cls), getattr(sdk, cls)
            self.assertIsNot(a, b)
            self.assertEqual(inspect.signature(a), inspect.signature(b))
            for method in methods:
                self.assertEqual(inspect.signature(getattr(a, method)), inspect.signature(getattr(b, method)))
        import headroom.cache.semantic as official

        for enabled in (True, False):
            cfg = dict(max_entries=2, ttl_seconds=10, use_exact_matching=enabled)
            a, b = local.SemanticCache(local.SemanticCacheConfig(**cfg)), sdk.SemanticCache(SemanticCacheConfig(**cfg))
            now = 10.0

            def clock():
                return now

            with (patch.object(official, "time", SimpleNamespace(time=clock)),
                  patch.object(local, "time", clock), patch.object(local, "monotonic", clock)):
                for when, op, i in ((10, "put", 1), (11, "put", 2), (12, "put", 1),
                                    (13, "get", 2), (14, "put", 3), (14, "get", 1),
                                    (15, "get", 3), (16, "get", 2), (21, "get", 2),
                                    (21.01, "get", 2), (24, "get", 3), (24.1, "get", 3)):
                    now = when
                    args = ("a", f"{i:064x}", "1:4")
                    if op == "put":
                        self.assertEqual(a.put("a", str(when), *args[1:]), b.put("a", str(when), *args[1:]))
                    else:
                        actual, expected = a.get(*args), b.get(*args)
                        self.assertEqual(asdict(actual) if actual else None, asdict(expected) if expected else None)
                    self.assertEqual(a.get_stats(), b.get_stats())
            self.assertEqual(a.get_stats()["evictions"], 1)

    def test_seeded_public_traces(self):
        import headroom as sdk
        from headroom.cache.semantic import SemanticCacheConfig

        rng = random.Random(460)
        left = local.SemanticCache(local.SemanticCacheConfig(max_entries=7))
        right = sdk.SemanticCache(SemanticCacheConfig(max_entries=7))
        keys = []
        for _ in range(2048):
            slot = rng.randrange(6)
            query = ("", "continue", "確認")[slot % 3]
            digest = sha256(str(slot).encode()).hexdigest()
            namespace = rng.choice(("1:2", "1:3", "2:3"))
            op = rng.randrange(100)
            if op < 40:
                reply = {"text": str(rng.randrange(1_000_000))}
                key = left.put(query, reply, digest, namespace)
                self.assertEqual(key, right.put(query, reply, digest, namespace))
                keys.append(key)
            elif op < 95:
                actual = left.get(query, digest, namespace)
                expected = right.get(query, digest, namespace)

                def value(entry):
                    return (entry.query, entry.messages_hash, entry.namespace, entry.response,
                            entry.embedding, entry.access_count) if entry else None

                self.assertEqual(value(actual), value(expected))
            elif op < 99 and keys:
                key = rng.choice(keys)
                self.assertEqual(left.invalidate(key), right.invalidate(key))
            else:
                left.clear()
                right.clear()
            self.assertEqual(left.get_stats(), right.get_stats())
        self.assertGreater(left.get_stats()["hits"], 100)
        self.assertGreater(left.get_stats()["evictions"], 100)

    def test_scope_reordering_and_request_history_updates(self):
        import headroom as sdk

        # Same final query, different system prompts. Entries coexist at
        # capacity; updating one must not evict the other.
        a = local.SemanticCacheLayer(local.OpenAICacheOptimizer(), max_entries=2)
        b = sdk.SemanticCacheLayer(sdk.OpenAICacheOptimizer(), max_entries=2)
        x, y = (_context(api, "openai") for api in (local, sdk))
        for first, reply in (("one", "A"), ("two", "B"), ("one", "A2")):
            self.assertEqual(a.store_response(_messages(first), reply, x), b.store_response(_messages(first), reply, y))
        for first, reply in (("one", "A2"), ("two", "B")):
            history = [dict(reversed(list(m.items()))) for m in _messages(first)]
            meta = {"authorization_scope_id": 7, "tenant_id": 1}
            got = a.process(history, replace(x, metadata=meta))
            self.assertEqual(got.cached_response, reply)
            self.assertEqual(_snapshot(got), _snapshot(b.process(history, replace(y, metadata=meta))))
        self.assertEqual(a.get_stats(), b.get_stats())
        self.assertEqual(a.cache.get_stats()["evictions"], 0)

    def test_layer_hits_context_partition_and_planner_miss(self):
        import headroom as sdk

        for provider, name in (("openai", "OpenAICacheOptimizer"), ("anthropic", "AnthropicCacheOptimizer"),
                               ("google", "GoogleCacheOptimizer")):
            left = local.SemanticCacheLayer(getattr(local, name)())
            right = sdk.SemanticCacheLayer(getattr(sdk, name)())
            messages = _messages()
            x, y = (_context(api, provider) for api in (local, sdk))
            # Reuse the same namespace on misses so the planners have the
            # same prefix history. Also compare fresh per-scope misses below.
            for _ in range(2):
                self.assertEqual(_snapshot(left.process(messages, x)), _snapshot(right.process(messages, y)))
            for history in (messages, _messages("different system"),
                            [{"role": "tool", "content": "empty user query"}]):
                for response in ({"text": "fixture"}, "replacement"):
                    key = left.store_response(history, response, x)
                    self.assertEqual(key, right.store_response(history, response, y))
                    args = dict(request_id="fresh", timestamp=datetime(2026, 1, 1), query="other")
                    actual = left.process(history, replace(x, **args))
                    expected = right.process(history, replace(y, **args))
                    self.assertTrue(actual.semantic_cache_hit)
                    self.assertEqual(_snapshot(actual), _snapshot(expected))
                    self.assertEqual(left.get_stats(), right.get_stats())
                self.assertEqual(left.cache.invalidate(key), right.cache.invalidate(key))
            self.assertEqual(left.store_response(messages, "fixture", x), right.store_response(messages, "fixture", y))
            for changes in (dict(model="offline-v2"), dict(metadata={**x.metadata, "tenant_id": 2}),
                            dict(metadata={**x.metadata, "authorization_scope_id": 8}),
                            dict(metadata={**x.metadata, "variant_id": 3})):
                got = left.process(messages, replace(x, **changes))
                ref = right.process(messages, replace(y, **changes))
                self.assertFalse(got.semantic_cache_hit)
                self.assertEqual((got.semantic_cache_hit, got.cached_response),
                                 (ref.semantic_cache_hit, ref.cached_response))
                fresh = sdk.SemanticCacheLayer(getattr(sdk, name)())
                self.assertEqual(_snapshot(got), _snapshot(fresh.process(messages, replace(y, **changes))))
            self.assertEqual(left.get_stats(), right.get_stats())


if __name__ == "__main__":
    if not __debug__ or sys.argv[1:] not in ([], ["--reference"]):
        raise SystemExit("usage: python -IB verify_semantic_cache.py [--reference]")
    from headroom_reference import isolate_worker, verify_runtime

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(SemanticTests)
    with tempfile.TemporaryDirectory() as tmp:
        blocked = isolate_worker(tmp)
        if sys.argv[1:]:
            verify_runtime()
            suite.addTests(unittest.defaultTestLoader.loadTestsFromTestCase(PairedSemanticTests))
        if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() or blocked:
            raise SystemExit(1)
