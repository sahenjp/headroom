"""Offline differential tests for the v0.46.0 local relevance profile."""
from __future__ import annotations

import ast
import dataclasses
import hashlib
import importlib.util
import inspect
import json
import os
import random
import sys
import tempfile
import unittest
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    os.environ.clear()

import headroom_relevance as local

_ID = "4567abcd-0000-4abc-bcdf-0123456789ab"
_FIXTURE = "2085ee8fe3e7a1f4eaf38bf3b09755f081ac84cad673ac0c4de81bedb577062d"


def official():
    if importlib.util.find_spec("fastembed") is not None:
        raise RuntimeError("use the pinned no-model environment")
    import headroom
    return headroom


class RelevanceTests(unittest.TestCase):
    def test_query_order_caps_and_rare_term(self):
        scorer = local.BM25Scorer()
        items = ["topic a", "topic b", "topic c", "topic unique"]
        scores = scorer.score_batch(items, "unique topic")
        self.assertGreater(scores[-1].score, scores[0].score)
        self.assertEqual(scores[-1].matched_terms, ["unique", "topic"])
        words = " ".join(f"term{i}" for i in range(14))
        self.assertEqual(scorer.score(words, words).matched_terms, words.split()[:10])
        self.assertEqual(scorer.score_batch([words], words)[0].matched_terms, words.split()[:5])
        self.assertEqual(scorer.score(_ID, _ID.upper()).matched_terms, [_ID])

    def test_local_factory_and_errors(self):
        self.assertIsInstance(local.create_scorer("BM25"), local.BM25Scorer)
        scorer = local.create_scorer()
        self.assertFalse(scorer.has_embedding_support())
        self.assertIn("BM25 only", scorer.score("test", "test").reason)
        with self.assertRaises(RuntimeError):
            local.create_scorer("embedding")
        with self.assertRaises(ValueError):
            local.create_scorer("other")
        with self.assertRaises(TypeError):
            local.RelevanceScorer()

    def test_scores_do_not_share_state(self):
        a, b = local.RelevanceScore(-4), local.RelevanceScore(4)
        a.matched_terms.append("changed")
        self.assertEqual((a.score, b.score, b.matched_terms), (0.0, 1.0, []))


def compare_scores(case, ours, theirs, items, context):
    # No rounding: include explanation text, term order, and per-call caps.
    for item in items:
        case.assertEqual(dataclasses.asdict(ours.score(item, context)),
                         dataclasses.asdict(theirs.score(item, context)))
    result = [dataclasses.asdict(x) for x in ours.score_batch(items, context)]
    expected = [dataclasses.asdict(x) for x in theirs.score_batch(items, context)]
    case.assertEqual(result, expected)
    case.assertEqual(len(result), len(items))


class PairedRelevanceTests(unittest.TestCase):
    def test_shapes_and_config(self):
        sdk = official()
        for symbol in local.__all__:
            ours, theirs = getattr(local, symbol), getattr(sdk, symbol)
            self.assertIsNot(ours, theirs)
            if symbol == "create_scorer":
                for tier in ("hybrid", "BM25"):
                    self.assertEqual(type(ours(tier)).__name__, type(theirs(tier)).__name__)
                for tier, error in (("embedding", RuntimeError), ("missing", ValueError)):
                    for factory in (ours, theirs):
                        with self.assertRaises(error):
                            factory(tier)
            else:
                self.assertEqual(str(inspect.signature(ours)), str(inspect.signature(theirs)))
        self.assertEqual(dataclasses.asdict(local.RelevanceScorerConfig()),
                         dataclasses.asdict(sdk.RelevanceScorerConfig()))
        for value in (-1.5, -0.0, 0.625, 2.5, float("nan")):
            self.assertEqual(dataclasses.asdict(local.RelevanceScore(value)),
                             dataclasses.asdict(sdk.RelevanceScore(value)))

    def test_corpus_and_single_scores(self):
        sdk = official()
        rng = random.Random(4605)
        terms = [_ID, "other", "12345", "００１０", "AB_CD", "", "ç", "mix",
                 "例題", "0007", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]
        for options in ({}, {"k1": 2.1, "b": 0.3, "max_score": 5.5}, {"normalize_score": False}):
            ours = local.create_scorer("bm25", **options)
            theirs = sdk.create_scorer("bm25", **options)
            for n in range(96):
                items = [" ".join(rng.choices(terms, k=rng.randrange(28))) for _ in range(n % 12)]
                context = " ".join(rng.choices(terms, k=n % 24))
                compare_scores(self, ours, theirs, items, context)

    def test_hybrid_with_and_without_an_explicit_local_peer(self):
        sdk = official()

        class Peer:
            # Supplied deterministic values exercise fusion only, not inference.
            def score(self, item, context):
                return local.RelevanceScore((len(item) % 11) / 10)

            def score_batch(self, items, context):
                return [self.score(item, context) for item in items]

        items = ["", _ID, "1034 shared", "example.org search 1234", "word word", "case_17"]
        queries = ["", "word", _ID, "1034", "1034 1234", "case_17",
                   "user@example.org", "api.example.org", "テスト", "a@b.dev"]
        for alpha, adaptive in ((0.2, True), (0.85, False), (1.1, True)):
            for peer in (None, Peer()):
                opts = {"alpha": alpha, "adaptive": adaptive, "embedding_scorer": peer}
                ours, theirs = local.HybridScorer(**opts), sdk.HybridScorer(**opts)
                self.assertEqual(ours.has_embedding_support(), theirs.has_embedding_support())
                for query in queries:
                    self.assertEqual(ours._compute_alpha(query), theirs._compute_alpha(query))
                    compare_scores(self, ours, theirs, items, query)


def pinned_cases(path):
    """Read only literals from a verified upstream source, never execute it."""
    with path.open("rb") as handle:
        raw = handle.read(14412)
    if hashlib.sha256(raw).hexdigest() != _FIXTURE:
        raise ValueError("expected tests/test_relevance.py from af9f752c")
    suite = next(node for node in ast.parse(raw).body
                 if isinstance(node, ast.ClassDef) and node.name == "TestBM25Scorer")
    for test in suite.body:
        if not isinstance(test, ast.FunctionDef):
            continue
        values = {}
        for node in test.body:
            if not isinstance(node, ast.Assign):
                continue
            key = node.targets[0].id
            if key in {"item", "items", "context"}:
                values[key] = ast.literal_eval(node.value)
            call = node.value
            if (isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute)
                    and call.func.attr in {"score", "score_batch"}):
                args = [values[arg.id] if isinstance(arg, ast.Name) else ast.literal_eval(arg)
                        for arg in call.args]
                items = [args[0]] if call.func.attr == "score" else args[0]
                yield items, args[1]


def main(source):
    from headroom_reference import isolate_worker, verify_runtime

    with tempfile.TemporaryDirectory() as tmp:
        blocked = isolate_worker(tmp)
        verify_runtime()
        suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
        if not unittest.TextTestRunner().run(suite).wasSuccessful():
            raise SystemExit(1)
        cases = list(pinned_cases(source))
        if len(cases) != 8:
            raise RuntimeError("unexpected fixture coverage")
        sdk = official()
        for tier in ("bm25", "hybrid"):
            ours, theirs = local.create_scorer(tier), sdk.create_scorer(tier)
            for items, query in cases:
                compare_scores(unittest.TestCase(), ours, theirs, items, query)
        if blocked:
            raise RuntimeError("unexpected I/O")
        print(json.dumps({"fixture_sha256": _FIXTURE, "fixtures": len(cases),
                          "items": sum(len(rows) for rows, _ in cases),
                          "profiles": ["bm25", "hybrid-no-model"]}, sort_keys=True))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: python -I -B verify_relevance.py /path/to/tests/test_relevance.py")
    main(Path(sys.argv[1]).resolve(strict=True))
