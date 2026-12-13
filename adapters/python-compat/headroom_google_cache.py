"""Local v0.46 Google cache estimates and explicit in-memory metadata.

Adapted from headroom/cache/google.py, © 2025 Headroom Contributors,
Apache-2.0. No Google client, network, storage, or automatic plan application.
"""

from __future__ import annotations

from copy import deepcopy
from dataclasses import asdict, dataclass, field
from datetime import datetime, timedelta
from typing import Any

from headroom_cache_policy import (
    BaseCacheOptimizer, CacheConfig, CacheMetrics, CacheResult, CacheStrategy,
    OptimizationContext, _policy,
)

__all__ = ["GoogleCacheOptimizer"]

# Pinned SDK conventions, NOT current service limits, prices or guarantees.
GOOGLE_MIN_CACHE_TOKENS = 32_768
GOOGLE_CACHE_DISCOUNT = 0.75
GOOGLE_DEFAULT_TTL_SECONDS = 3600
GOOGLE_MAX_TTL_SECONDS = 604_800


@dataclass
class CachedContentInfo:
    cache_id: str
    content_hash: str
    created_at: datetime
    expires_at: datetime
    token_count: int
    model: str | None = None
    display_name: str | None = None
    metadata: dict[str, Any] = field(default_factory=dict)

    @property
    def is_expired(self) -> bool:
        return datetime.now(self.expires_at.tzinfo) >= self.expires_at

    @property
    def ttl_remaining_seconds(self) -> int:
        remaining = self.expires_at - datetime.now(self.expires_at.tzinfo)
        return max(0, int(remaining.total_seconds()))

    @property
    def age_seconds(self) -> int:
        return int((datetime.now(self.created_at.tzinfo) - self.created_at).total_seconds())

    def to_dict(self) -> dict[str, Any]:
        return {**asdict(self), "created_at": self.created_at.isoformat(), "expires_at": self.expires_at.isoformat()}

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> CachedContentInfo:
        return cls(data["cache_id"], data["content_hash"], datetime.fromisoformat(data["created_at"]),
                   datetime.fromisoformat(data["expires_at"]), data["token_count"], data.get("model"),
                   data.get("display_name"), deepcopy(data.get("metadata", {})))


@dataclass
class CacheabilityAnalysis:
    is_cacheable: bool
    total_tokens: int
    cacheable_tokens: int
    tokens_below_minimum: int = 0
    estimated_hourly_storage_cost_usd: float = 0.0
    estimated_savings_per_request_percent: float = 0.0
    recommendations: list[str] = field(default_factory=list)
    content_hash: str = ""


def _text(content):
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    parts = []
    for block in content:
        if isinstance(block, str):
            parts.append(block)
        elif isinstance(block, dict) and block.get("type") == "text":
            parts.append(block.get("text", ""))
    return "\n".join(parts)


def _plain_prefix(messages):
    # Projection is opt-in and cannot represent interleaved roles, metadata
    # or non-text blocks. Don't silently drop any of them from a draft.
    if (not messages or set(messages[0]) != {"role", "content"}
            or messages[0]["role"] != "system" or not isinstance(messages[0]["content"], str)
            or any(m.get("role") == "system" for m in messages[1:])):
        raise ValueError("expected one leading plain-text system message")
    return messages[0]["content"]


class GoogleCacheOptimizer(BaseCacheOptimizer):
    """One instance per conversation and model. Only track caller-supplied metadata."""

    def __init__(self, config: CacheConfig | None = None):
        super().__init__(config)
        self.config.min_cacheable_tokens = max(GOOGLE_MIN_CACHE_TOKENS, self.config.min_cacheable_tokens)
        self._entries: dict[str, CachedContentInfo] = {}
        self._created = self._reused = self._expired = 0

    @property
    def name(self) -> str:
        return "google-cached-content"

    @property
    def provider(self) -> str:
        return "google"

    @property
    def strategy(self) -> CacheStrategy:
        return CacheStrategy.CACHED_CONTENT

    def analyze_cacheability(
        self, messages: list[dict[str, Any]], context: OptimizationContext,
    ) -> CacheabilityAnalysis:
        parts = [(m.get("role", "unknown"), _text(m.get("content"))) for m in messages]
        static = "\n\n".join(text for role, text in parts if role == "system" and text)
        full = "\n\n".join(f"{role}: {text}" for role, text in parts if text)
        tokens = self._count_tokens_estimate(static)
        missing = max(0, GOOGLE_MIN_CACHE_TOKENS - tokens)
        if missing:
            tips = [
                f"Add {missing:,} more tokens to static content to enable caching",
                "Consider adding detailed examples or documentation to system prompt",
            ]
        else:
            # The SDK renders its rough cost only in prose, not the numeric field.
            hourly = tokens / 1000 * 0.001
            savings = tokens / 1000 * 0.01 * GOOGLE_CACHE_DISCOUNT
            tips = [
                "Content is cacheable. Create cache with google-generativeai SDK",
                f"Estimated storage cost: ~${hourly:.4f}/hour",
                f"Break-even: ~{int(hourly / savings)} requests/hour",
            ]
        return CacheabilityAnalysis(
            not missing, self._count_tokens_estimate(full), tokens, missing,
            estimated_savings_per_request_percent=0.0 if missing else GOOGLE_CACHE_DISCOUNT * 100,
            recommendations=tips, content_hash=self._compute_prefix_hash(static),
        )

    def optimize(
        self, messages: list[dict[str, Any]], context: OptimizationContext, config: CacheConfig | None = None,
    ) -> CacheResult:
        # Unlike the other two policies, v0.46 runs Google analysis even when
        # config.enabled=False. This never changes messages or populates a cache.
        _policy(config or self.config)
        info = self.analyze_cacheability(messages, context)
        entry = self.get_reusable_cache(info.content_hash)
        previous = context.previous_prefix_hash
        metrics = CacheMetrics(
            stable_prefix_tokens=info.cacheable_tokens, stable_prefix_hash=info.content_hash,
            previous_prefix_hash=previous, prefix_changed_from_previous=bool(previous and previous != info.content_hash),
            cacheable_tokens=info.cacheable_tokens, non_cacheable_tokens=info.total_tokens - info.cacheable_tokens,
            estimated_savings_percent=info.estimated_savings_per_request_percent,
            estimated_cache_hit=bool(entry and info.is_cacheable),
        )
        warnings = []
        steps = ["content_analysis"]
        if not info.is_cacheable:
            warnings.append(f"Content has {info.cacheable_tokens:,} tokens, needs {info.tokens_below_minimum:,} "
                            "more to meet Google's 32K minimum for caching")
        if entry:
            self._reused += 1
            steps.append("cache_lookup")
            metrics.provider_cache_id = entry.cache_id
            seconds = metrics.cache_ttl_remaining_seconds = entry.ttl_remaining_seconds
            if seconds < 300:
                warnings.append(f"Existing cache expires in {seconds}s - consider extending TTL")
        self._record_metrics(metrics)
        return CacheResult(messages, metrics=metrics, tokens_before=info.total_tokens,
                           tokens_after=info.total_tokens, transforms_applied=steps, warnings=warnings)

    def _store(self, info):
        if (not isinstance(info.cache_id, str) or not info.cache_id or not isinstance(info.content_hash, str)
                or not info.content_hash or type(info.token_count) is not int or info.token_count < 0
                or not isinstance(info.expires_at, datetime) or not isinstance(info.metadata, dict)):
            raise ValueError("expected valid cache metadata")
        if any(entry.cache_id == info.cache_id and key != info.content_hash for key, entry in self._entries.items()):
            raise ValueError("cache id already registered to a different prefix")
        self._entries[info.content_hash] = deepcopy(info)

    def register_cache(
        self, cache_id: str, content_hash: str, token_count: int, expires_at: datetime, *,
        model: str | None = None, display_name: str | None = None, metadata: dict[str, Any] | None = None,
    ) -> CachedContentInfo:
        info = CachedContentInfo(cache_id, content_hash, datetime.now(), expires_at, token_count,
                                 model, display_name, deepcopy(metadata or {}))
        self._store(info)
        self._created += 1
        return info

    def get_reusable_cache(self, content_hash: str, *, min_ttl_seconds: int = 60) -> CachedContentInfo | None:
        info = self._entries.get(content_hash)
        if info is not None:
            if info.is_expired:
                del self._entries[content_hash]
                self._expired += 1
            elif info.ttl_remaining_seconds >= min_ttl_seconds:
                return deepcopy(info)
        return None

    def _by_id(self, cache_id):
        return next((entry for entry in self._entries.values() if entry.cache_id == cache_id), None)

    def get_cache_by_id(self, cache_id: str) -> CachedContentInfo | None:
        return deepcopy(self._by_id(cache_id))

    def extend_cache_ttl(self, cache_id: str, new_expires_at: datetime) -> CachedContentInfo | None:
        info = self._by_id(cache_id)
        if info is not None:
            if not isinstance(new_expires_at, datetime):
                raise ValueError("expected datetime expiry")
            info.expires_at = new_expires_at
        return deepcopy(info)

    def remove_cache(self, cache_id: str) -> bool:
        info = self._by_id(cache_id)
        if info is None:
            return False
        del self._entries[info.content_hash]
        return True

    def cleanup_expired_caches(self) -> list[str]:
        expired = [entry for entry in self._entries.values() if entry.is_expired]
        for entry in expired:
            del self._entries[entry.content_hash]
        self._expired += len(expired)
        return [entry.cache_id for entry in expired]

    def list_caches(self, *, include_expired: bool = False) -> list[CachedContentInfo]:
        entries = [deepcopy(entry) for entry in self._entries.values() if include_expired or not entry.is_expired]
        return sorted(entries, key=lambda entry: entry.expires_at.timestamp())

    def get_statistics(self) -> dict[str, Any]:
        active = [entry for entry in self._entries.values() if not entry.is_expired]
        return dict(active_caches=len(active), total_cached_tokens=sum(x.token_count for x in active),
                    caches_created=self._created, caches_reused=self._reused, caches_expired=self._expired,
                    cache_hit_rate=self._reused / max(1, self._reused + self._created))

    def export_cache_registry(self) -> list[dict[str, Any]]:
        return [entry.to_dict() for entry in self._entries.values()]

    def import_cache_registry(self, cache_data: list[dict[str, Any]], *, skip_expired: bool = True) -> int:
        imported = 0
        for record in cache_data:
            try:
                info = CachedContentInfo.from_dict(record)
                if skip_expired and info.is_expired:
                    continue
                self._store(info)
            except (KeyError, ValueError, TypeError):
                continue
            imported += 1
        return imported

    def prepare_cache_creation(
        self, messages: list[dict[str, Any]], context: OptimizationContext, ttl_seconds: int = GOOGLE_DEFAULT_TTL_SECONDS,
    ) -> dict[str, Any] | None:
        info = self.analyze_cacheability(messages, context)
        if not info.is_cacheable:
            return None
        return {
            "contents": _plain_prefix(messages), "ttl": timedelta(seconds=min(ttl_seconds, GOOGLE_MAX_TTL_SECONDS)),
            "display_name": "headroom-cache-" + info.content_hash[:8],
            "_headroom_metadata": dict(content_hash=info.content_hash, token_count=info.cacheable_tokens,
                                       created_by="headroom"),
        }

    def build_request_with_cache(self, messages: list[dict[str, Any]], cache_id: str) -> dict[str, Any]:
        """Preview only. A short digest cannot verify the actual contents of a remote cache."""
        prefix = _plain_prefix(messages)
        info = self.get_reusable_cache(self._compute_prefix_hash(prefix))
        if info is None or info.cache_id != cache_id or info.token_count != self._count_tokens_estimate(prefix):
            raise ValueError("no matching local cache metadata with sufficient TTL")
        return {
            "cached_content": cache_id, "contents": deepcopy(messages[1:]),
            "_headroom_note": "Use cached_content parameter with GenerativeModel to leverage the cache",
        }
