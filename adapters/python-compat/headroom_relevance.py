"""Independent local scorer interfaces for the v0.46.0 no-model profile.

Implements the public contracts and ranking rules from headroom/relevance
and headroom/config.py (af9f752c, Apache-2.0; see README for attribution).
This module does not inspect installed ML packages, load weights or contact
providers. Only explicitly supplied, trusted scorers can add a semantic term.
"""

from __future__ import annotations

import math
import os
import re
from abc import ABC, abstractmethod
from collections import Counter
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, Literal

if TYPE_CHECKING:
    from headroom import EmbeddingScorer

__all__ = ["RelevanceScore", "RelevanceScorer", "RelevanceScorerConfig",
           "BM25Scorer", "HybridScorer", "create_scorer"]

# This is a configuration label, never resolved as a path or downloaded.
_MODEL_LABEL = os.environ.get("HEADROOM_SENTENCE_TRANSFORMER", "all-MiniLM-L6-v2")
_UUID = r"[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}"
_ID = r"\b\d{4,}\b"
_TERMS = re.compile(_UUID + "|" + _ID + r"|[a-z0-9_]+")
_HOST = re.compile(r"\b[a-z0-9][-a-z0-9]*\.[a-z0-9][-a-z0-9]*(?:\.[a-z]{2,})?\b")
_EMAIL = re.compile(r"\b[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z|]{2,}\b")


@dataclass
class RelevanceScorerConfig:
    tier: Literal["bm25", "embedding", "hybrid"] = "hybrid"
    bm25_k1: float = 1.5
    bm25_b: float = 0.75
    embedding_model: str = field(default_factory=lambda: _MODEL_LABEL)
    hybrid_alpha: float = 0.5
    adaptive_alpha: bool = True
    relevance_threshold: float = 0.25


@dataclass
class RelevanceScore:
    score: float
    reason: str = ""
    matched_terms: list[str] = field(default_factory=list)

    def __post_init__(self) -> None:
        self.score = max(0.0, min(1.0, self.score))


class RelevanceScorer(ABC):
    @abstractmethod
    def score(self, item: str, context: str) -> RelevanceScore: ...

    @abstractmethod
    def score_batch(self, items: list[str], context: str) -> list[RelevanceScore]: ...

    @classmethod
    def is_available(cls) -> bool:
        return True


class BM25Scorer(RelevanceScorer):
    """Rank one item with neutral IDF, or a batch with corpus IDF."""

    def __init__(self, k1: float = 1.5, b: float = 0.75,
                 normalize_score: bool = True, max_score: float = 10.0):
        self.k1, self.b = k1, b
        self.normalize_score, self.max_score = normalize_score, max_score

    def _tokenize(self, text: str) -> list[str]:
        return _TERMS.findall(text.lower()) if text else []

    def _compute_idf(self, term: str, doc_count: int, doc_freq: int) -> float:
        if doc_freq <= 0:
            return 0.0
        odds = (doc_count - doc_freq + 0.5) / (doc_freq + 0.5)
        return math.log(odds + 1.0)

    def _bm25_score(self, doc_tokens: list[str], query_tokens: list[str],
                    avg_doc_len: float | None = None, idf_map: dict[str, float] | None = None,
                    query_freq: Counter[str] | None = None) -> tuple[float, list[str]]:
        if not doc_tokens or not query_tokens:
            return 0.0, []
        counts = Counter(doc_tokens)
        query = Counter(query_tokens) if query_freq is None else query_freq
        # Query order matters to both the explanation and floating-point sum.
        hits = [key for key in query if key in counts]
        raw = 0.0
        for key in hits:
            n = counts[key]
            weight = (idf_map or {}).get(key, math.log(2.0))
            scaled = self.b * len(doc_tokens) / (avg_doc_len or len(doc_tokens))
            denominator = n + self.k1 * (1 - self.b + scaled)
            raw += weight * (n * (self.k1 + 1)) / denominator * query[key]
        return raw, hits

    def _result(self, value, hits, *, batch):
        value = min(1.0, value / self.max_score) if self.normalize_score else value
        if any(len(key) >= 8 for key in hits):
            value = min(1.0, value + 0.3)
        size = len(hits)
        if batch:
            detail = f"{size} terms" if hits else "no matches"
        elif size == 0:
            detail = "no term matches"
        elif size == 1:
            detail = f"matched '{hits[0]}'"
        else:
            preview = ", ".join(hits[:3]) + ("..." if size > 3 else "")
            detail = f"matched {size} terms ({preview})"
        return RelevanceScore(value, "BM25: " + detail, hits[:5 if batch else 10])

    def score(self, item: str, context: str) -> RelevanceScore:
        result = self._bm25_score(self._tokenize(item), self._tokenize(context))
        return self._result(*result, batch=False)

    def score_batch(self, items: list[str], context: str) -> list[RelevanceScore]:
        terms = self._tokenize(context)
        if not terms:
            return [RelevanceScore(0.0, "BM25: empty context") for _ in items]
        query = Counter(terms)
        # Two passes keep auxiliary storage bounded by one document plus
        # the query rather than retaining all tokens in the corpus.
        frequencies = Counter()
        length = 0
        for item in items:
            row = self._tokenize(item)
            length += len(row)
            frequencies.update({term for term in row if term in query})
            del row
        average = length / max(1, len(items))
        weights = {key: self._compute_idf(key, len(items), n) for key, n in frequencies.items()}
        return [self._result(*self._bm25_score(self._tokenize(item), terms, average, weights, query),
                             batch=True) for item in items]


class HybridScorer(RelevanceScorer):
    """Use the SDK's no-model boost or blend a caller-supplied local score."""

    def __init__(self, alpha: float = 0.5, adaptive: bool = True,
                 bm25_scorer: BM25Scorer | None = None,
                 embedding_scorer: EmbeddingScorer | None = None):
        self.base_alpha, self.adaptive = alpha, adaptive
        self.bm25 = bm25_scorer or BM25Scorer()
        self.embedding = embedding_scorer
        self._embedding_available = embedding_scorer is not None

    def has_embedding_support(self) -> bool:
        return self._embedding_available

    def _compute_alpha(self, context: str) -> float:
        if not self.adaptive:
            return self.base_alpha
        lowered = context.lower()
        if re.search(_UUID, lowered):
            floor = 0.85
        elif ids := re.findall(_ID, context):
            floor = 0.75 if len(ids) > 1 else 0.65
        elif _HOST.search(lowered) or ("@" in lowered and _EMAIL.search(lowered)):
            floor = 0.6
        else:
            floor = 0.3
        return max(0.3, min(0.9, max(self.base_alpha, floor)))

    @staticmethod
    def _boost(hit):
        value = hit.score
        if hit.matched_terms:
            value = max(value, 0.3)
            if len(hit.matched_terms) > 1:
                value = min(1.0, value + 0.2)
        return RelevanceScore(value, "Hybrid (BM25 only, boosted): " + hit.reason, hit.matched_terms)

    @staticmethod
    def _blend(hit, other, alpha, label):
        reason = f"Hybrid (α={alpha:.2f}): BM25={hit.score:.2f}, {label}={other.score:.2f}"
        value = alpha * hit.score + (1 - alpha) * other.score
        return RelevanceScore(value, reason, hit.matched_terms)

    def score(self, item: str, context: str) -> RelevanceScore:
        lexical = self.bm25.score(item, context)
        if not self._embedding_available or self.embedding is None:
            return self._boost(lexical)
        other = self.embedding.score(item, context)
        return self._blend(lexical, other, self._compute_alpha(context), "Semantic")

    def score_batch(self, items: list[str], context: str) -> list[RelevanceScore]:
        if not items:
            return []
        lexical = self.bm25.score_batch(items, context)
        if not self._embedding_available or self.embedding is None:
            return [self._boost(hit) for hit in lexical]
        other = self.embedding.score_batch(items, context)
        alpha = self._compute_alpha(context)
        return [self._blend(hit, peer, alpha, "Emb") for hit, peer in zip(lexical, other)]


def create_scorer(tier: str = "hybrid", **kwargs: Any) -> RelevanceScorer:
    """Local factory. An explicit request for embedding inference never falls back."""
    key = tier.lower()
    if key == "embedding":
        raise RuntimeError("No embedding backend in the local adapter; provide a trusted HybridScorer input")
    choices = {"bm25": BM25Scorer, "hybrid": HybridScorer}
    if key not in choices:
        raise ValueError(f"Unknown scorer tier: {key}. Valid tiers: ['bm25', 'embedding', 'hybrid']")
    return choices[key](**kwargs)
