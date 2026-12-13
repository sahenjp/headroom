"""Explicit, in-memory replay of redacted fixtures, not a provider response cache.

Exact-match subset of headroom/cache/semantic.py at af9f752c, © 2025
Headroom Contributors, Apache-2.0. No embeddings, callbacks, account
discovery, storage backend or implicit use by any client.
"""

from __future__ import annotations

from collections import OrderedDict
from collections.abc import Callable
from copy import deepcopy
from dataclasses import dataclass, field, replace
from hashlib import sha256
import json
import re
from threading import Lock
from time import monotonic, time
from typing import Any

from headroom_cache_dispatch import _PrivateState, _snapshot
from headroom_cache_policy import (
    AnthropicCacheOptimizer, BaseCacheOptimizer, CacheConfig, CacheMetrics,
    CacheResult, OpenAICacheOptimizer, OptimizationContext,
)
from headroom_google_cache import GoogleCacheOptimizer

__all__ = ["SemanticCache", "SemanticCacheLayer"]


@dataclass(frozen=True, slots=True)
class SemanticCacheConfig:
    similarity_threshold: float = 0.95
    max_entries: int = 1000
    ttl_seconds: int = 300
    use_exact_matching: bool = True

    def __post_init__(self):
        if (type(self.max_entries) is not int or not 1 <= self.max_entries <= 1000
                or type(self.ttl_seconds) is not int or not 1 <= self.ttl_seconds <= 86400
                or type(self.use_exact_matching) is not bool
                or type(self.similarity_threshold) not in (float, int)
                or not 0 <= self.similarity_threshold <= 1):
            raise ValueError("expected 1..1000 entries, 1..86400 seconds and valid cache settings")


@dataclass
class CacheEntry:
    embedding: list[float]
    query: str = field(repr=False)
    response: Any = field(repr=False)
    created_at: float
    last_accessed: float
    access_count: int
    messages_hash: str = field(repr=False)
    namespace: str = field(repr=False)


@dataclass(slots=True, repr=False)
class _Record:
    identity: bytes
    response: str | dict[str, str]
    created_at: float
    inserted: float
    accesses: int = 1


def _plain(mapping):
    return type(mapping) is dict and len(mapping) <= 3 and all(type(k) is str for k in mapping)


def _text(value, bound):
    if type(value) is not str or len(value) > bound or len(value.encode()) > bound:
        raise ValueError("expected bounded UTF-8 fixture text")
    return value


def _reply(response):
    if _plain(response) and response.keys() == {"text"}:
        return {"text": _text(response["text"], 16384)}
    return _text(response, 16384)


def _key(namespace, digest):
    # Return the official 24-character handle for invalidation. A handle
    # alone must never be enough to retrieve or replace an unrelated entry.
    return sha256((namespace + "\0" + digest).encode()).hexdigest()[:24]


def _direct(query, messages_hash, namespace):
    if (type(namespace) is not str or not re.fullmatch(r"[1-9][0-9]{0,17}:[1-9][0-9]{0,17}", namespace)
            or type(messages_hash) is not str or not re.fullmatch(r"[0-9a-f]{64}", messages_hash)):
        raise ValueError("expected tenant:authorization_scope and a full request SHA-256")
    query = _text(query, 131072)
    identity = sha256(f"direct\0{namespace}\0{messages_hash}\0{query}".encode()).digest()
    return _key(namespace, messages_hash), identity


class SemanticCache(_PrivateState):
    """Bounded exact LRU for one local owner. Never infer a scope or hash.

    Direct access requires a numeric 'tenant:authorization_scope' namespace
    and a complete request digest, even for a unique-looking query.
    """

    def __init__(
        self, config: SemanticCacheConfig | None = None,
        embedding_fn: Callable[[str], list[float]] | None = None,
    ):
        if embedding_fn is not None or (config is not None and type(config) is not SemanticCacheConfig):
            raise TypeError("only a local config without callbacks is supported")
        self._config = SemanticCacheConfig() if config is None else replace(config)
        self._items = OrderedDict()
        self._lock = Lock()
        self._hits = self._misses = self._evictions = 0

    def __reduce_ex__(self, protocol):
        raise TypeError("response caches are local and cannot be serialized")

    @property
    def config(self):
        return self._config

    def _expire(self, now):
        expired = [key for key, row in self._items.items()
                   if now - row.inserted > self._config.ttl_seconds]
        for key in expired:
            del self._items[key]

    def _store(self, key, identity, response):
        value = _reply(response)
        with self._lock:
            now = monotonic()
            self._expire(now)
            old = self._items.get(key)
            if old is not None and old.identity != identity:
                raise ValueError("conflicting cache handle")
            if old is None and len(self._items) == self._config.max_entries:
                self._items.popitem(last=False)
                self._evictions += 1
            self._items[key] = _Record(identity, value, time(), now)
            self._items.move_to_end(key)
        return key

    def _lookup(self, key, identity, query="", messages_hash="", namespace=""):
        with self._lock:
            self._expire(monotonic())
            row = self._items.get(key)
            if row is None or not self._config.use_exact_matching or row.identity != identity:
                self._misses += 1
                return None
            self._items.move_to_end(key)
            self._hits += 1
            row.accesses += 1
            return CacheEntry([], query, _reply(row.response), row.created_at, time(),
                              row.accesses, messages_hash, namespace)

    def put(
        self, query: str, response: Any, messages_hash: str | None = None, namespace: str = "",
    ) -> str:
        return self._store(*_direct(query, messages_hash, namespace), response)

    def get(
        self, query: str, messages_hash: str | None = None, namespace: str = "",
    ) -> CacheEntry | None:
        return self._lookup(*_direct(query, messages_hash, namespace), query, messages_hash, namespace)

    def invalidate(self, key: str) -> bool:
        key = _text(key, 256)
        with self._lock:
            return self._items.pop(key, None) is not None

    def clear(self) -> None:
        with self._lock:
            self._items.clear()

    def get_stats(self) -> dict[str, Any]:
        with self._lock:
            total = self._hits + self._misses
            return dict(entries=len(self._items), max_entries=self._config.max_entries,
                        hits=self._hits, misses=self._misses, hit_rate=self._hits / total if total else 0.0,
                        evictions=self._evictions)


def _history(messages):
    # Whitelist plain text and text blocks. Don't serialize arbitrary
    # provider fields, client objects, credentials or metadata as a key.
    if type(messages) is not list or not 1 <= len(messages) <= 512:
        raise ValueError("expected 1..512 synthetic messages")
    left = 131072
    result = []
    for msg in messages:
        if not _plain(msg) or msg.keys() != {"role", "content"}:
            raise ValueError("expected only role and content")
        role, content = msg["role"], msg["content"]
        if type(role) is not str or role not in ("user", "system", "assistant", "tool"):
            raise ValueError("unsupported role")
        if type(content) is list:
            if not 1 <= len(content) <= 32:
                raise ValueError("expected 1..32 text blocks")
            blocks = []
            for part in content:
                if (not _plain(part) or part.keys() != {"type", "text"}
                        or type(part["type"]) is not str or part["type"] != "text"):
                    raise ValueError("only literal text blocks are supported")
                value = _text(part["text"], left)
                left -= len(value.encode())
                blocks.append({"type": "text", "text": value})
            content = blocks
        else:
            left -= len(_text(content, left).encode())
        result.append({"role": role, "content": content})
    return result


def _scope(context, provider):
    if type(context) is not OptimizationContext:
        raise ValueError("pass an explicit scoped local context")
    model, meta = context.model, context.metadata
    if (type(context.provider) is not str or context.provider != provider
            or type(model) is not str or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}", model)
            or not _plain(meta)):
        raise ValueError("expected matching provider, model and numeric partition")
    fields = meta.copy()
    if (fields.keys() not in ({"tenant_id", "authorization_scope_id"},
                              {"tenant_id", "authorization_scope_id", "variant_id"})
            or any(type(v) is not int or not 1 <= v < 10**18 for v in fields.values())):
        raise ValueError("supply non-secret numeric tenant_id, authorization_scope_id and optional variant_id")
    # Request ID, timestamp and extracted query are not identity fields.
    # A prefix hint is diagnostic only and must not seed another planner.
    if context.previous_prefix_hash is not None:
        raise ValueError("explicit prefix overrides are unsupported")
    return json.dumps(dict(provider=provider, model=model, metadata=fields), sort_keys=True)


def _request(messages, context, provider):
    namespace = _scope(context, provider)
    history = _history(messages)
    digest = sha256(json.dumps(history, sort_keys=True).encode()).hexdigest()
    identity = sha256(f"layer\0{namespace}\0{digest}".encode()).digest()
    return history, sha256(namespace.encode()).digest(), _key(namespace, digest[:24]), identity


class SemanticCacheLayer(_PrivateState):
    """Explicit, per-instance exact response preview for redacted fixtures.

    On a miss only the selected built-in local cache plan runs. It never
    fills the response cache. Supply a fixture explicitly via store_response.
    """

    def __init__(
        self, provider_optimizer: BaseCacheOptimizer, similarity_threshold: float = 0.95,
        max_entries: int = 1000, ttl_seconds: int = 300,
        embedding_fn: Callable[[str], list[float]] | None = None,
    ):
        if not any(type(provider_optimizer) is cls for cls in
                   (AnthropicCacheOptimizer, GoogleCacheOptimizer, OpenAICacheOptimizer)):
            raise TypeError("expected a built-in local cache planner")
        settings = SemanticCacheConfig(similarity_threshold, max_entries, ttl_seconds)
        self._cache = SemanticCache(settings, embedding_fn)
        self._factory = type(provider_optimizer)
        self._settings = _snapshot(provider_optimizer.config)
        self._name = provider_optimizer.name
        self._provider = provider_optimizer.provider
        self._planners = OrderedDict()
        self._lock = Lock()

    def __reduce_ex__(self, protocol):
        raise TypeError("response layers are local and cannot be serialized")

    @property
    def cache(self):
        return self._cache

    def store_response(
        self, messages: list[dict[str, Any]], response: Any, context: OptimizationContext | None = None,
    ) -> str:
        _, _, key, identity = _request(messages, context, self._provider)
        return self.cache._store(key, identity, response)

    def process(
        self, messages: list[dict[str, Any]], context: OptimizationContext, config: CacheConfig | None = None,
    ) -> CacheResult:
        history, namespace, key, identity = _request(messages, context, self._provider)
        overrides = _snapshot(config) if config is not None else None
        cached = self.cache._lookup(key, identity)
        if cached is not None:
            return CacheResult(history, semantic_cache_hit=True, cached_response=cached.response,
                               metrics=CacheMetrics(estimated_cache_hit=True, estimated_savings_percent=100.0),
                               transforms_applied=["semantic_cache_hit"])
        # Prefix hints are private to the same complete scope, too. Start
        # with fresh planners, not the caller's history or Google registry.
        with self._lock:
            planner = self._planners.get(namespace)
            if planner is None:
                planner = self._factory(self._settings)
            result = planner.optimize(history, OptimizationContext(), overrides)
            self._planners[namespace] = planner
            self._planners.move_to_end(namespace)
            if len(self._planners) > 8:
                self._planners.popitem(last=False)
            return replace(result, metrics=deepcopy(result.metrics))

    def get_stats(self) -> dict[str, Any]:
        return {"semantic_cache": self.cache.get_stats(), "provider_optimizer": self._name}
