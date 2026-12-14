"""Compare local policy plans to SDK v0.46; pinned test sources are data only."""

from __future__ import annotations

import ast
from copy import deepcopy
from dataclasses import asdict
from datetime import datetime, timedelta, timezone
from hashlib import sha256
import inspect
import json
from pathlib import Path
import sys
import tempfile
import unittest

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

import headroom_cache_policy as local
import headroom_google_cache as google


def _snapshot(value):
    # Compare enum type names and wire values, not Python class identity.
    record = asdict(value)
    for bp in record.get("metrics", record)["breakpoint_locations"]:
        location = bp["location"]
        bp["location"] = (type(location).__name__, location.name, location.value)
    return record


def _compare(check, name, requests, **config):
    import headroom as sdk

    def client(api):
        module = google if api is local and name == "GoogleCacheOptimizer" else api
        return getattr(module, name)(api.CacheConfig(**config))

    left, right = client(local), client(sdk)
    check.assertEqual(asdict(left.config), asdict(right.config))
    check.assertEqual((left.name, left.provider, left.strategy.value),
                      (right.name, right.provider, right.strategy.value))
    check.assertEqual(_snapshot(left.get_metrics()), _snapshot(right.get_metrics()))
    for source, previous, override in requests:
        original = deepcopy(source)
        args = dict(provider=left.provider, timestamp=datetime(2026, 1, 2), previous_prefix_hash=previous)
        a, b = local.OptimizationContext(**args), sdk.OptimizationContext(**args)
        check.assertEqual(left.estimate_savings(source, a), right.estimate_savings(source, b))
        actual = left.optimize(source, a, local.CacheConfig(**override) if override else None)
        expected = right.optimize(deepcopy(source), b, sdk.CacheConfig(**override) if override else None)
        check.assertEqual(_snapshot(actual), _snapshot(expected))
        check.assertEqual(_snapshot(left.get_metrics()), _snapshot(right.get_metrics()))
        check.assertEqual(left.estimate_savings(source, a), right.estimate_savings(source, b))
        check.assertEqual(source, original)
        check.assertEqual(asdict(a), asdict(b))


def _shared_histories():
    for shared_list in (False, True):
        part = {"type": "text", "text": "日本語   example\nDate: 2026-02-05", "meta": {"id": 7}}
        content = [part, {"type": "image_url"}, part]
        yield [
            {"role": "system", "content": content},
            {"role": "user", "content": content if shared_list else [part]},
            {"role": "assistant", "content": [part]},
        ]


class CachePolicyTests(unittest.TestCase):
    def test_config_isolation_and_inert_defaults(self):
        cfg = local.CacheConfig(min_cacheable_tokens=10, max_breakpoints=999)
        policy = local.AnthropicCacheOptimizer(cfg)
        self.assertEqual((cfg.min_cacheable_tokens, cfg.max_breakpoints), (10, 999))
        self.assertEqual((policy.config.min_cacheable_tokens, policy.config.max_breakpoints), (1024, 4))
        cfg.date_patterns.clear()
        self.assertEqual(policy.config.date_patterns, local.CacheConfig().date_patterns)
        with self.assertRaises(TypeError):
            local.BaseCacheOptimizer()
        source = [{"role": "system", "content": "  static    text "}]
        result = policy.optimize(source, local.OptimizationContext(), local.CacheConfig(enabled=False))
        self.assertIs(result.messages, source)
        self.assertEqual(result, local.CacheResult(source))
        result.metrics.breakpoint_locations.append(None)
        self.assertEqual(policy.get_metrics(), local.CacheMetrics())

    def test_no_implicit_models_cache_writes_or_replaced_policies(self):
        for cls in (local.OpenAICacheOptimizer, local.AnthropicCacheOptimizer, google.GoogleCacheOptimizer):
            for invalid in (dict(dynamic_detection_tiers=["regex", "ner"]),
                            dict(dynamic_detection_tiers=["semantic"]), dict(semantic_cache_enabled=True),
                            dict(date_patterns=["custom"])):
                with self.assertRaises(ValueError):
                    cls(local.CacheConfig(**invalid))
                with self.assertRaises(ValueError):
                    cls().optimize([], local.OptimizationContext(), local.CacheConfig(**invalid))
        policy = local.AnthropicCacheOptimizer()
        source = [{"role": "system", "content": [
            {"type": "text", "text": "x" * 4096, "cache_control": {"type": "ephemeral", "ttl": "1h"}},
        ]}]
        original = deepcopy(source)
        with self.assertRaises(ValueError):
            policy.optimize(source, local.OptimizationContext())
        self.assertEqual(source, original)
        self.assertEqual(policy.get_metrics(), local.CacheMetrics())

    def test_indentation_labels_and_prefix_minimum(self):
        policy = local.OpenAICacheOptimizer()
        ctx = local.OptimizationContext()
        raw = "\r\n    if ready:\r\n\tcall(  x)  \n"
        self.assertEqual(policy._normalize_whitespace(raw), "    if ready:\n\tcall( x)")
        source = [{"role": "system", "content": "current work and getAuthToken\nstatus: 待機\nTime: 10:12"}]
        result = policy.optimize(source, ctx)
        self.assertIn("current work and getAuthToken", result.messages[0]["content"])
        self.assertTrue(result.messages[0]["content"].endswith("[Current Context]\n待機\n10:12\n"))
        self.assertNotIn("待機", repr(result.metrics))
        for length, expected in ((4095, 0), (4096, 1024), (4607, 1024), (4608, 1152)):
            source = [{"role": "system", "content": "x" * length}]
            self.assertEqual(policy.optimize(source, ctx).metrics.cacheable_tokens, expected)

        # Normalizing system text must not rewrite aliased user or assistant blocks.
        for source in _shared_histories():
            shared_list = source[0]["content"] is source[1]["content"]
            with self.subTest(system_alias="list" if shared_list else "block"):
                original = deepcopy(source)
                result = local.OpenAICacheOptimizer().optimize(source, local.OptimizationContext())
                blocks = result.messages[0]["content"]
                self.assertEqual(result.messages[1:], original[1:])
                self.assertEqual(blocks[0]["text"],
                                 "日本語 example\nDate:\n\n---\n\n[Current Context]\n2026-02-05\n")
                self.assertEqual(blocks[0], blocks[2])
                self.assertIsNot(blocks[0], blocks[2])
                self.assertEqual(blocks[1], original[0]["content"][1])
                self.assertEqual(blocks[0]["meta"], {"id": 7})
                blocks[0]["meta"]["id"] = -1
                self.assertEqual(source, original)

    def test_google_rejects_ambiguous_drafts_and_conflicting_ids(self):
        # New behavior is deliberately stricter than the SDK: a local draft
        # must not forget metadata, an interleaved role, or an unknown cache.
        planner = google.GoogleCacheOptimizer()
        ctx = local.OptimizationContext()
        text = "α" * (4 * google.GOOGLE_MIN_CACHE_TOKENS)
        prefix = {"role": "system", "content": text}
        source = [prefix, {"role": "user", "content": "保つ"}]
        expires = datetime.now(timezone.utc) + timedelta(hours=1)
        with self.assertRaises(ValueError):
            planner.build_request_with_cache(source, "unregistered")
        meta = planner.prepare_cache_creation(source, ctx)["_headroom_metadata"]
        planner.register_cache("a", meta["content_hash"], meta["token_count"], expires)
        with self.assertRaises(ValueError):
            planner.register_cache("a", "other", meta["token_count"], expires)
        with self.assertRaises(ValueError):
            planner.build_request_with_cache([dict(prefix, content=text + "!")], "a")
        for ambiguous in ([dict(prefix, id="retain")], [source[1], prefix], [*source, prefix],
                          [dict(prefix, content=[{"type": "text", "text": text}, {"type": "image"}])]):
            original = deepcopy(ambiguous)
            self.assertIs(planner.optimize(ambiguous, ctx).messages, ambiguous)
            with self.assertRaises(ValueError):
                planner.prepare_cache_creation(ambiguous, ctx)
            with self.assertRaises(ValueError):
                planner.build_request_with_cache(ambiguous, "a")
            self.assertEqual(ambiguous, original)
        draft = planner.build_request_with_cache(source, "a")
        draft["contents"][0]["content"] = "changed"
        self.assertEqual(source[1]["content"], "保つ")
        planner.extend_cache_ttl("a", datetime.now(timezone.utc) + timedelta(seconds=20))
        with self.assertRaises(ValueError):
            planner.build_request_with_cache(source, "a")

    def test_google_metadata_is_local_and_explicit(self):
        cfg = local.CacheConfig(min_cacheable_tokens=1)
        first, second = google.GoogleCacheOptimizer(cfg), google.GoogleCacheOptimizer()
        self.assertEqual(cfg.min_cacheable_tokens, 1)
        self.assertEqual(first.config.min_cacheable_tokens, 32_768)
        metadata = {"tags": ["x"]}
        expires = datetime.now(timezone.utc) + timedelta(hours=1)
        record = first.register_cache("a", "prefix", 42, expires, metadata=metadata)
        metadata["tags"].clear()
        record.metadata["tags"].append("new")
        exported = first.export_cache_registry()
        self.assertEqual(exported[0]["metadata"], {"tags": ["x"]})
        self.assertEqual(second.export_cache_registry(), [])
        self.assertEqual(second.import_cache_registry([{}, *exported, dict(exported[0], expires_at="bad")]), 1)
        exported[0]["metadata"]["tags"].clear()
        self.assertEqual(second.get_cache_by_id("a").metadata, {"tags": ["x"]})
        self.assertTrue(first.remove_cache("a"))
        self.assertIsNone(first.get_cache_by_id("a"))
        self.assertEqual(second.get_statistics()["active_caches"], 1)


class PairedCachePolicyTests(unittest.TestCase):
    def test_independent_records_and_strategies(self):
        import headroom
        from headroom.cache import base

        for item in (*local.__all__, "CacheBreakpoint", "BreakpointLocation"):
            ours = getattr(local, item)
            theirs = getattr(headroom, item) if item in local.__all__ else getattr(base, item)
            self.assertIsNot(ours, theirs)
            self.assertEqual(inspect.signature(ours), inspect.signature(theirs))
        for name in ("CacheStrategy", "BreakpointLocation"):
            self.assertEqual([(k.name, k.value) for k in getattr(local, name)],
                             [(k.name, k.value) for k in getattr(base, name)])
        for name in ("get_cache_write_cost_multiplier", "get_cache_read_cost_multiplier", "get_cache_ttl_seconds"):
            self.assertEqual(getattr(local.AnthropicCacheOptimizer(), name)(),
                             getattr(headroom.AnthropicCacheOptimizer(), name)())

    def test_breakpoint_priorities_overrides_and_repeat_requests(self):
        text = "例: " * 1370
        history = [
            {"role": "system", "content": [{"type": "text", "text": text}, {"type": "image"}]},
            {"role": "user", "content": "Example: " + text, "tools": [{"name": "sample"}]},
            {"role": "assistant", "content": text},
            {"role": "system", "content": "Today is January 7, 2026.\n\n\n" + text},
            {"role": "user", "content": "next"},
            {"role": "assistant", "content": "Current date: 2026-03-04 " + text},
            {"role": "tool", "content": text},
        ]
        steps = [(history, None, None), (history, None, None),
                 (history, "different", {"max_breakpoints": 2}),
                 (history, None, {"enabled": False}), (history, None, {"max_breakpoints": 0}),
                 ([{"role": "user", "content": text}], None, None), ([], None, None)]
        _compare(self, "AnthropicCacheOptimizer", steps, max_breakpoints=8, min_cacheable_tokens=9)

    def test_regex_overlap_blocks_and_metrics(self):
        requests = []
        for text in ("  First\r\n    second\t value\n\n\nend", "status: ready, name=日本; 12:13:14",
                     "date: 2026-03-04T15:01:42.111Z 21:02 AM",
                     "12345678-1234-1234-1234-123456789012 and 2026-03-04",
                     "beta v2.3.5-dev, 1765507200, abcd7q15qz3, " + "a" * 32, "x" * 4608):
            history = [
                {"role": "system", "content": text},
                {"role": "system", "content": [{"type": "text", "text": text}, {"type": "image_url"}]},
                {"role": "user", "content": "unchanged"},
            ]
            requests.extend([(history, None, None), (history, None, None),
                             (history, "new", {"dynamic_separator": "\n*-*\n", "normalize_whitespace": False})])
        requests.extend((source, None, None) for source in _shared_histories())
        _compare(self, "OpenAICacheOptimizer", requests, collapse_blank_lines=False)

    def test_google_thresholds_mixed_content_and_explicit_drafts(self):
        import headroom as sdk
        from headroom.cache import google as upstream

        for cls in ("CacheabilityAnalysis", "CachedContentInfo"):
            self.assertIsNot(getattr(google, cls), getattr(upstream, cls))
            self.assertEqual(inspect.signature(getattr(google, cls)), inspect.signature(getattr(upstream, cls)))
        left, right = google.GoogleCacheOptimizer(), sdk.GoogleCacheOptimizer()
        a, b = local.OptimizationContext(), sdk.OptimizationContext()
        histories = [[], [{"content": ["text", {"type": "image"}, {"type": "text", "text": "保つ"}]}],
                     [{"role": "system", "content": ["ひ", {"type": "text", "text": "two"}]},
                      {"role": "user", "content": None}, {"role": "system", "content": "more"}]]
        for size in (131071, 131072, 131075, 131076):
            source = [{"role": "system", "content": "文" * size}, {"role": "user", "content": "question"}]
            histories.append(source)
            for ttl in (30, 604_800, 604_810):
                self.assertEqual(left.prepare_cache_creation(source, a, ttl), right.prepare_cache_creation(source, b, ttl))
        _compare(self, "GoogleCacheOptimizer", [(item, "previous", {"enabled": False}) for item in histories])
        for source in histories:
            self.assertEqual(asdict(left.analyze_cacheability(source, a)), asdict(right.analyze_cacheability(source, b)))
        self.assertFalse(left.export_cache_registry())

    def test_google_registered_prefix_ttl_metrics_and_replacement(self):
        import headroom as sdk
        from headroom.cache import google as upstream
        from unittest.mock import patch

        # Use the same instant for exact second-boundary comparisons. The
        # ordinary clock and offset-aware values are also tested separately.
        class Clock(datetime):
            @classmethod
            def now(cls, tz=None):
                return cls.fromtimestamp(1_800_000_000, tz)

        source = [{"role": "system", "content": "system " * 20_000}, {"role": "user", "content": "u"}]
        original = deepcopy(source)
        with patch.object(google, "datetime", Clock), patch.object(upstream, "datetime", Clock):
            left, right = google.GoogleCacheOptimizer(), sdk.GoogleCacheOptimizer()
            digest = left.analyze_cacheability(source, local.OptimizationContext()).content_hash
            for index, seconds in enumerate((59, 60, 299, 300, 301, 0, -10)):
                cache_id = "fixture-" + str(index)
                expiry = Clock.now(timezone(timedelta(hours=9))) + timedelta(seconds=seconds)
                for planner in (left, right):
                    planner.register_cache(cache_id, digest, 35_000, expiry, model="fixture", metadata={"i": index})
                self.assertEqual(left.export_cache_registry(), right.export_cache_registry())
                self.assertIsNone(left.get_cache_by_id("fixture-" + str(index - 1)))
                args = dict(previous_prefix_hash=digest)
                actual = left.optimize(source, local.OptimizationContext(**args))
                expected = right.optimize(source, sdk.OptimizationContext(**args))
                self.assertEqual(_snapshot(actual), _snapshot(expected))
                self.assertEqual(_snapshot(left.get_metrics()), _snapshot(right.get_metrics()))
                self.assertEqual(left.get_statistics(), right.get_statistics())
                self.assertIs(actual.messages, source)
                if seconds >= 60:
                    self.assertEqual(left.build_request_with_cache(source, cache_id),
                                     right.build_request_with_cache(source, cache_id))
                self.assertEqual(source, original)
            self.assertEqual(left.get_statistics()["caches_expired"], 2)

    def test_google_registry_round_trip_cleanup_and_expiry(self):
        import headroom as sdk

        for tz in (None, timezone.utc, timezone(timedelta(hours=-4))):
            now = datetime.now(tz)
            first, second = google.GoogleCacheOptimizer(), sdk.GoogleCacheOptimizer()
            records = [
                google.CachedContentInfo(key, key + "-hash", now, now + timedelta(seconds=seconds), 32_800).to_dict()
                for key, seconds in (("long", 7200), ("gone", -120), ("short", 1800))
            ]
            for planner in (first, second):
                self.assertEqual(planner.import_cache_registry(records), 2)
                self.assertEqual(planner.import_cache_registry([records[1]], skip_expired=False), 1)
                self.assertTrue(planner.get_cache_by_id("gone").is_expired)
                self.assertGreaterEqual(planner.get_cache_by_id("long").age_seconds, 0)
                self.assertEqual([r.cache_id for r in planner.list_caches()], ["short", "long"])
                self.assertEqual([r.cache_id for r in planner.list_caches(include_expired=True)],
                                 ["gone", "short", "long"])
                self.assertEqual(planner.cleanup_expired_caches(), ["gone"])
                self.assertIsNone(planner.get_reusable_cache("short-hash", min_ttl_seconds=7200))
                self.assertTrue(planner.remove_cache("long"))
                self.assertFalse(planner.remove_cache("long"))
                self.assertEqual(planner.extend_cache_ttl("short", now).expires_at, now)
            self.assertEqual(first.get_statistics(), second.get_statistics())
            self.assertEqual(first.export_cache_registry(), second.export_cache_registry())


_FIXTURES = {
    "test_google.py": (
        "GoogleCacheOptimizer", "63bc1a6a53bd9dbff09b25c0d1d2da8b4738818ffc81c299b3676456ae3972f6", 5,
    ),
    "test_openai.py": (
        "OpenAICacheOptimizer", "ac0208e9af6c64be187950d8df6bad4fc3ab1d2cdbae7073b62628891b98940c", 15,
    ),
    "test_anthropic.py": (
        "AnthropicCacheOptimizer", "a19786db579ab161c64929cd2fff6f50855850e898757561fb8e7cd934c9e25e", 9,
    ),
}


def _literal(node, values):
    if isinstance(node, ast.Constant) and type(node.value) in (int, str):
        return node.value
    if isinstance(node, ast.Name):
        return values[node.id]
    if isinstance(node, ast.List):
        return [_literal(item, values) for item in node.elts]
    if isinstance(node, ast.Dict):
        return {_literal(k, values): _literal(v, values) for k, v in zip(node.keys, node.values, strict=True)}
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Mult):
        text, count = _literal(node.left, values), _literal(node.right, values)
        if (type(count) is int and 0 <= count <= 15_000 and isinstance(text, str)
                and len(text) * count <= 256 * 1024):
            return text * count
    raise ValueError("expected a bounded literal fixture")


def _fixtures(root):
    check = unittest.TestCase()
    report = {}
    for file, (cls, digest, count) in _FIXTURES.items():
        raw = (root / "test_cache" / file).read_bytes()
        if sha256(raw).hexdigest() != digest:
            raise ValueError("expected pinned fixture file " + file)
        requests = []
        for fn in ast.walk(ast.parse(raw)):
            if not isinstance(fn, ast.FunctionDef):
                continue
            values = {}
            for node in fn.body:
                if not isinstance(node, ast.Assign) or not isinstance(node.targets[0], ast.Name):
                    continue
                key = node.targets[0].id
                if isinstance(node.value, ast.Constant) and isinstance(node.value.value, str):
                    values[key] = node.value.value
                if key in {"messages", "messages1", "messages2"}:
                    override = dict(enabled=False) if fn.name == "test_optimize_disabled" else None
                    requests.append((_literal(node.value, values), None, override))
        check.assertEqual(len(requests), count)
        _compare(check, cls, requests)
        report[file] = dict(sha256=digest, histories=len(requests))
    return report


if __name__ == "__main__":
    from headroom_reference import isolate_worker, verify_runtime

    if len(sys.argv) != 2 or not __debug__:
        raise SystemExit("usage: python -IB verify_cache_policy.py /path/to/pinned/tests")
    root = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        blocked = isolate_worker(tmp)
        verify_runtime()
        suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
        if not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful():
            raise SystemExit(1)
        result = _fixtures(root)
        if blocked:
            raise SystemExit("unexpected external I/O")
        print(json.dumps(result, sort_keys=True))
