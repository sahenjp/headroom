"""Opt-in per-client dispatch for v0.46 cache previews. Standard library only.

Adapted from headroom/{config,client,cache/registry}.py, © 2025 Headroom
Contributors, Apache-2.0. No provider client, discovery or shared optimizer.
"""

from __future__ import annotations

from collections import OrderedDict
from copy import deepcopy
from dataclasses import dataclass, replace
from functools import partial
from math import isfinite
from threading import Lock
from types import MappingProxyType
from typing import Any
from weakref import ref

from headroom_cache_policy import (
    AnthropicCacheOptimizer, BaseCacheOptimizer, CacheConfig, CacheResult,
    CacheStrategy, OpenAICacheOptimizer, OptimizationContext, _policy,
)
from headroom_google_cache import GoogleCacheOptimizer

__all__ = ["CacheOptimizerConfig", "CacheOptimizerRegistry"]


@dataclass
class CacheOptimizerConfig:
    enabled: bool = True
    auto_detect_provider: bool = True
    min_cacheable_tokens: int = 1024
    enable_semantic_cache: bool = False
    semantic_cache_similarity: float = 0.95
    semantic_cache_max_entries: int = 1000
    semantic_cache_ttl_seconds: int = 300


_BUILTINS = MappingProxyType({
    "anthropic": AnthropicCacheOptimizer,
    "openai": OpenAICacheOptimizer,
    "google": GoogleCacheOptimizer,
})


def _snapshot(cfg):
    if cfg is None:
        return CacheConfig()
    if type(cfg) is not CacheConfig:
        raise TypeError("expected a local CacheConfig")
    if (any(type(flag) is not bool for flag in (cfg.enabled, cfg.normalize_whitespace,
                                                cfg.collapse_blank_lines, cfg.semantic_cache_enabled))
            or any(type(limit) is not int or limit < 0 for limit in
                   (cfg.min_cacheable_tokens, cfg.max_breakpoints, cfg.semantic_cache_ttl_seconds))
            or type(cfg.semantic_similarity_threshold) not in (int, float)
            or type(cfg.dynamic_separator) is not str
            or (cfg.strategy is not None and type(cfg.strategy) is not CacheStrategy)
            or any(type(items) is not list or any(type(v) is not str for v in items)
                   for items in (cfg.date_patterns, cfg.dynamic_detection_tiers))):
        raise ValueError("expected built-in cache settings")
    # Do not pass through caller-added attributes or share list references.
    return _policy(replace(cfg, date_patterns=cfg.date_patterns.copy(),
                           dynamic_detection_tiers=cfg.dynamic_detection_tiers.copy()))


class _ScopedLookup:
    """Class access is a one-shot lookup. Instance access binds the private cache."""

    def __init__(self, lookup):
        self._lookup = lookup

    def __get__(self, instance, owner):
        return partial(self._lookup, instance)


class _PrivateState:
    # Python's implicit shallow copy would share the mutable cache and lock.
    def __copy__(self):
        raise TypeError("construct a fresh registry or preview for each client")

    def __deepcopy__(self, memo):
        return self.__copy__()


class _LocalAliases(_PrivateState):
    """One registry's mutation API. Store built-in keys only, never caller code."""

    def __init__(self, instances, lock):
        self.names = {name: name for name in _BUILTINS}
        self._instances = instances
        self._lock = lock

    @staticmethod
    def _check(name):
        if type(name) is not str:
            raise TypeError("expected a built-in str")
        if (not 1 <= len(name) <= 128 or not name.isascii() or not name[0].isalnum()
                or any(not c.isalnum() and c not in "-_." for c in name)):
            raise ValueError("expected a short ASCII optimizer name")

    def list_all(self) -> list[str]:
        with self._lock:
            return sorted(self.names)

    def list_providers(self) -> list[str]:
        return sorted({name.partition("-")[0] for name in self.list_all()})

    def is_registered(self, name: str) -> bool:
        with self._lock:
            return type(name) is str and name in self.names

    def _evict(self, name):
        for key in tuple(self._instances):
            if key[0] == name:
                del self._instances[key]

    def register(
        self, name: str, optimizer_class: type[BaseCacheOptimizer], *, override: bool = False,
    ) -> None:
        self._check(name)
        if type(override) is not bool:
            raise TypeError("expected a boolean override")
        target = next((key for key, factory in _BUILTINS.items() if factory is optimizer_class), None)
        if target is None:
            raise TypeError("only built-in local cache optimizers can be registered")
        with self._lock:
            if name in self.names and not override:
                raise ValueError(f"Optimizer '{name}' already registered. Use override=True to replace.")
            if name not in self.names and len(self.names) >= 64:
                raise ValueError("at most 64 optimizer registrations per registry")
            self.names[name] = target
            self._evict(name)

    def unregister(self, name: str) -> None:
        self._check(name)
        with self._lock:
            self.names.pop(name, None)
            self._evict(name)

    def clear(self) -> None:
        with self._lock:
            self.names.clear()
            self._instances.clear()

    def reset_to_defaults(self) -> None:
        with self._lock:
            self.names = {name: name for name in _BUILTINS}
            self._instances.clear()


class CacheOptimizerRegistry(_PrivateState):
    """Class lookups stay read-only. Instances can name built-in local plans."""

    def __init__(self):
        self._instances = OrderedDict()
        self._lock = Lock()
        self._aliases = _LocalAliases(self._instances, self._lock)
        self.register = self._aliases.register
        self.unregister = self._aliases.unregister
        self.clear = self._aliases.clear
        self.reset_to_defaults = self._aliases.reset_to_defaults
        self.list_all = self._aliases.list_all
        self.list_providers = self._aliases.list_providers
        self.is_registered = self._aliases.is_registered

    @staticmethod
    def list_all() -> list[str]:
        return sorted(_BUILTINS)

    @staticmethod
    def list_providers() -> list[str]:
        return sorted(_BUILTINS)

    @staticmethod
    def is_registered(name: str) -> bool:
        return type(name) is str and name in _BUILTINS

    @_ScopedLookup
    def get(
        self, provider: str, tier: str = "oss", config: CacheConfig | None = None, *, cached: bool = True,
    ) -> BaseCacheOptimizer:
        if type(provider) is not str or type(tier) is not str or type(cached) is not bool:
            raise TypeError("expected built-in provider, tier and cache flag")
        if self is None:
            factory = _BUILTINS.get(provider)
            if factory is None:
                raise KeyError(f"No optimizer registered for '{provider}'. Available: {list(_BUILTINS)}")
            return factory(_snapshot(config))

        with self._lock:
            names = self._aliases.names
            # A missing tier and the explicit OSS lookup share one registration.
            name = provider
            if tier != "oss" and len(provider) + len(tier) < 128:
                candidate = f"{provider}-{tier}"
                if candidate in names:
                    name = candidate
            if name not in names:
                raise KeyError(f"No optimizer registered for '{name}'. Available: {list(names)}")
            factory = _BUILTINS[names[name]]
            settings = _snapshot(config)
            if not cached:
                return factory(settings)
            key = (name, id(config))
            record = self._instances.get(key)
            if record and (record[0] is None or record[0]() is config) and record[1] == settings:
                self._instances.move_to_end(key)
                return record[2]
            planner = factory(settings)
            # Guard against id() reuse without owning the caller's config.
            # Invalidate its planner on edits rather than reusing stale state.
            self._instances[key] = (ref(config) if config is not None else None, settings, planner)
            self._instances.move_to_end(key)
            if len(self._instances) > 16:
                self._instances.popitem(last=False)
            return planner


def _history(messages):
    # Only copy a bounded plain JSON tree. A foreign object's copy hooks must
    # not execute just because a caller requested a local preview.
    if type(messages) is not list or len(messages) > 2048 or any(type(m) is not dict for m in messages):
        raise ValueError("expected at most 2048 JSON messages")
    budget = 2 * 1024 * 1024

    def copy_value(value, depth):
        nonlocal budget
        budget -= 1 + (len(value) if type(value) is str else 0)
        if depth > 64 or budget < 0:
            raise ValueError("history exceeds preview limits")
        if type(value) is dict and all(type(k) is str for k in value):
            return {copy_value(k, depth + 1): copy_value(v, depth + 1) for k, v in value.items()}
        if type(value) is list:
            return [copy_value(v, depth + 1) for v in value]
        if value is None or type(value) in (bool, int, str) or (type(value) is float and isfinite(value)):
            return value
        raise ValueError("expected plain JSON history")

    return copy_value(messages, 0)


def _query(messages):
    for msg in reversed(messages):
        if msg.get("role") != "user":
            continue
        content = msg.get("content", "")
        if isinstance(content, str):
            return content
        if isinstance(content, list):
            for part in content:
                if isinstance(part, dict) and part.get("type") == "text":
                    return str(part.get("text") or "")
            return ""
    return ""


class ClientCachePreview(_PrivateState):
    """One client/conversation. Preview only; never use a plan as verified compression."""

    def __init__(self, provider: str, config: CacheOptimizerConfig | None = None):
        if type(provider) is not str:
            raise TypeError("expected an explicit provider name")
        if config is not None and type(config) is not CacheOptimizerConfig:
            raise TypeError("expected a local CacheOptimizerConfig")
        cfg = config or CacheOptimizerConfig()
        if (type(cfg.enabled) is not bool or type(cfg.auto_detect_provider) is not bool
                or type(cfg.min_cacheable_tokens) is not int or cfg.min_cacheable_tokens < 0
                or cfg.enable_semantic_cache is not False):
            raise ValueError("expected local cache settings without semantic caching")
        # Match the v0.46 client: enabled + explicit provider.name.lower().
        # auto_detect_provider is a config field, not a model-name detector.
        name = provider.lower()
        self._provider = name if cfg.enabled and CacheOptimizerRegistry.is_registered(name) else None
        self._minimum = cfg.min_cacheable_tokens
        self._models = OrderedDict()
        self._lock = Lock()

    def preview(
        self, messages: list[dict[str, Any]], *, model: str, headroom_mode: str = "optimize",
    ) -> CacheResult | None:
        if type(headroom_mode) is not str or headroom_mode not in ("optimize", "audit", "simulate"):
            raise ValueError("expected optimize, audit or simulate")
        if not self._provider or headroom_mode != "optimize":
            return None
        if type(model) is not str or not 0 < len(model) <= 256:
            raise ValueError("expected a short, explicit model name")
        history = _history(messages)
        context = OptimizationContext(provider=self._provider, model=model, query=_query(history))
        with self._lock:
            planner = self._models.get(model)
            if planner is None:
                planner = CacheOptimizerRegistry.get(
                    self._provider, config=CacheConfig(min_cacheable_tokens=self._minimum), cached=False,
                )
            result = planner.optimize(history, context)
            self._models[model] = planner
            self._models.move_to_end(model)
            if len(self._models) > 8:
                self._models.popitem(last=False)
            # Messages already belong to a private copy; don't leak a mutable
            # reference to the planner's last metrics through the result.
            return replace(result, metrics=deepcopy(result.metrics))
