"""Explicit, in-memory cache *plans* for the v0.46.0 Python API.

Adapted from headroom/cache/{base,anthropic,openai,dynamic_detector}.py,
© 2025 Headroom Contributors, Apache-2.0. No providers, models, network
or cache writes. Never apply these proposed message changes implicitly.
"""

from __future__ import annotations

from abc import ABC, abstractmethod
from collections import Counter
from copy import deepcopy
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from hashlib import md5
import json
import math
import re
from typing import Any, Literal

__all__ = [
    "CacheConfig", "CacheStrategy", "CacheMetrics", "CacheResult", "OptimizationContext",
    "BaseCacheOptimizer", "AnthropicCacheOptimizer", "OpenAICacheOptimizer",
]


class CacheStrategy(Enum):
    PREFIX_STABILIZATION = "prefix_stabilization"
    EXPLICIT_BREAKPOINTS = "explicit_breakpoints"
    CACHED_CONTENT = "cached_content"
    NONE = "none"


class BreakpointLocation(Enum):
    AFTER_SYSTEM = "after_system"
    AFTER_TOOLS = "after_tools"
    AFTER_EXAMPLES = "after_examples"
    CUSTOM = "custom"


@dataclass
class CacheBreakpoint:
    message_index: int
    location: BreakpointLocation
    content_index: int | None = None
    tokens_at_breakpoint: int = 0
    reason: str = ""


_DATES = (
    r"Today is \w+ \d{1,2},? \d{4}\.?",
    r"Current date: \d{4}-\d{2}-\d{2}",
    r"The current time is .+\.",
)


@dataclass
class CacheConfig:
    enabled: bool = True
    strategy: CacheStrategy | None = None
    min_cacheable_tokens: int = 1024
    max_breakpoints: int = 4
    date_patterns: list[str] = field(default_factory=lambda: list(_DATES))
    normalize_whitespace: bool = True
    collapse_blank_lines: bool = True
    dynamic_separator: str = "\n\n---\n\n"
    dynamic_detection_tiers: list[Literal["regex", "ner", "semantic"]] = field(default_factory=lambda: ["regex"])
    semantic_cache_enabled: bool = False
    semantic_similarity_threshold: float = 0.95
    semantic_cache_ttl_seconds: int = 300


@dataclass
class CacheMetrics:
    stable_prefix_tokens: int = 0
    stable_prefix_hash: str = ""
    breakpoints_inserted: int = 0
    breakpoint_locations: list[CacheBreakpoint] = field(default_factory=list)
    prefix_changed_from_previous: bool = False
    previous_prefix_hash: str | None = None
    estimated_cache_hit: bool = False
    estimated_savings_percent: float = 0.0
    cacheable_tokens: int = 0
    non_cacheable_tokens: int = 0
    provider_cache_id: str | None = None
    cache_ttl_remaining_seconds: int | None = None


@dataclass
class OptimizationContext:
    request_id: str = ""
    timestamp: datetime = field(default_factory=datetime.now)
    provider: str = ""
    model: str = ""
    query: str | None = None
    previous_prefix_hash: str | None = None
    metadata: dict[str, Any] = field(default_factory=dict)


@dataclass
class CacheResult:
    messages: list[dict[str, Any]]
    semantic_cache_hit: bool = False
    cached_response: Any | None = None
    metrics: CacheMetrics = field(default_factory=CacheMetrics)
    tokens_before: int = 0
    tokens_after: int = 0
    transforms_applied: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)


def _text_parts(message):
    content = message.get("content", "")
    if isinstance(content, str):
        yield None, content
    elif isinstance(content, list):
        for index, part in enumerate(content):
            if isinstance(part, dict) and part.get("type") == "text":
                yield index, part.get("text", "")


def _set_text(message, index, text):
    if index is None:
        message["content"] = text
    else:
        message["content"][index]["text"] = text


def _policy(config):
    if config.semantic_cache_enabled or config.dynamic_detection_tiers != ["regex"]:
        raise ValueError("only local regex detection without semantic caching is supported")
    if any(pattern not in _DATES for pattern in config.date_patterns):
        raise ValueError("only the built-in date patterns are supported")
    return config


class BaseCacheOptimizer(ABC):
    """The only retained request state is a short hash and the latest metrics."""

    def __init__(self, config: CacheConfig | None = None):
        self.config = deepcopy(_policy(config or CacheConfig()))
        self._latest = None
        self._previous_prefix_hash = None

    @property
    @abstractmethod
    def name(self) -> str: ...

    @property
    @abstractmethod
    def provider(self) -> str: ...

    @property
    @abstractmethod
    def strategy(self) -> CacheStrategy: ...

    @abstractmethod
    def optimize(
        self, messages: list[dict[str, Any]], context: OptimizationContext, config: CacheConfig | None = None,
    ) -> CacheResult: ...

    def get_metrics(self) -> CacheMetrics:
        return self._latest if self._latest is not None else CacheMetrics()

    def estimate_savings(self, messages: list[dict[str, Any]], context: OptimizationContext) -> float:
        return self.optimize(messages, context).metrics.estimated_savings_percent

    def _record_metrics(self, metrics):
        self._latest = metrics
        self._previous_prefix_hash = metrics.stable_prefix_hash

    def _compute_prefix_hash(self, content):
        # Wire-compatible label only. Not an integrity check or an authorization key.
        return md5(content.encode(), usedforsecurity=False).hexdigest()[:12]

    def _extract_system_content(self, messages):
        return "\n".join(text for m in messages if m.get("role") == "system" for _, text in _text_parts(m))

    def _count_tokens_estimate(self, text):
        return len(text) // 4


# The fixed priorities are distinct from the slots they refer to. A tools
# record can share a slot with a message and still gets its own plan entry.
_POSITIONS = {
    "system": (BreakpointLocation.AFTER_SYSTEM, "System prompts are highly cacheable"),
    "tools": (BreakpointLocation.AFTER_TOOLS, "Tool definitions are static and cacheable"),
    "examples": (BreakpointLocation.AFTER_EXAMPLES, "Few-shot examples are typically static"),
    "other": (BreakpointLocation.CUSTOM, "Content is large enough for caching"),
}


def _section(messages, i, system):
    kind = messages[i].get("role", "")
    if kind not in {"user", "assistant"}:
        return kind
    if system is not None and i <= system + 4:
        if kind == "user" and i + 1 < len(messages) and messages[i + 1].get("role") == "assistant":
            return "examples"
        if kind == "assistant" and i and messages[i - 1].get("role") == "user":
            return "examples"
    content = messages[i].get("content")
    markers = ("example:", "for example", "e.g.", "sample:")
    if isinstance(content, str) and any(marker in content.lower() for marker in markers):
        return "examples"
    return kind


def _stabilize(text, cfg):
    ops, dates = [], []
    for pattern in cfg.date_patterns:
        found = re.findall(pattern, text)
        if found:
            dates.extend(found)
            text = re.sub(pattern, "", text)
            ops.append("extracted_dates")
    if cfg.normalize_whitespace:
        normalized = re.sub(r"[ \t]+", " ", text)
        if normalized != text:
            ops.append("normalized_spaces")
        text = normalized
    if cfg.collapse_blank_lines:
        text, changes = re.subn(r"\n{3,}", "\n\n", text)
        if changes:
            ops.append("collapsed_blank_lines")
    suffix = cfg.dynamic_separator + " ".join(dates) if dates else ""
    return text.strip() + suffix, list(set(ops))


class AnthropicCacheOptimizer(BaseCacheOptimizer):
    """Preview explicit breakpoints on a copy. Never send a request."""

    def __init__(self, config: CacheConfig | None = None):
        super().__init__(config)
        self.config.max_breakpoints = min(4, self.config.max_breakpoints)
        self.config.min_cacheable_tokens = max(1024, self.config.min_cacheable_tokens)

    @property
    def name(self) -> str:
        return "anthropic-cache-optimizer"

    @property
    def provider(self) -> str:
        return "anthropic"

    @property
    def strategy(self) -> CacheStrategy:
        return CacheStrategy.EXPLICIT_BREAKPOINTS

    def get_cache_write_cost_multiplier(self) -> float:
        return 1.25

    def get_cache_read_cost_multiplier(self) -> float:
        return 0.10

    def get_cache_ttl_seconds(self) -> int:
        return 300

    def _plan(self, messages, limit):
        cfg = _policy(self.config)
        if not 0 <= limit <= 4:
            raise ValueError("expected zero to four breakpoints")
        system = next((i for i, msg in enumerate(messages) if msg.get("role") == "system"), None)
        groups = {kind: [] for kind in _POSITIONS}
        total = 0

        def consider(kind, i, index, tokens):
            location, reason = _POSITIONS[kind]
            groups[kind].append(CacheBreakpoint(i, location, index, tokens, reason))

        for i, message in enumerate(messages):
            kind = _section(messages, i, system)
            if "tools" in message:
                tokens = self._count_tokens_estimate(json.dumps(message["tools"]))
                total += tokens
                consider("tools", i, None, tokens)
            for index, text in _text_parts(message):
                tokens = self._count_tokens_estimate(text)
                total += tokens
                if tokens < cfg.min_cacheable_tokens:
                    continue
                if kind in ("system", "tools", "examples"):
                    consider(kind, i, index, tokens)
                elif kind != "user" and not any(re.search(pattern, text) for pattern in cfg.date_patterns):
                    consider("other", i, index, tokens)
        choices = [entry for group in groups.values() for entry in group]
        warnings = []
        if not choices:
            warnings.append("No sections meet caching requirements")
        elif len(choices) > limit:
            warnings.append(f"Reached maximum breakpoints ({limit})")
        selected = choices[:limit]
        return total, sum(item.tokens_at_breakpoint for item in selected), selected, warnings

    def estimate_savings(self, messages: list[dict[str, Any]], context: OptimizationContext) -> float:
        total, cached, _, _ = self._plan(messages, self.config.max_breakpoints)
        return 90.0 * (cached / total) if cached else 0.0

    def optimize(
        self, messages: list[dict[str, Any]], context: OptimizationContext, config: CacheConfig | None = None,
    ) -> CacheResult:
        cfg = _policy(config or self.config)
        if not cfg.enabled:
            return CacheResult(messages)
        output, changes = deepcopy(messages), []
        total, cached, choices, warnings = self._plan(output, cfg.max_breakpoints)
        for message in output:
            if message.get("role") == "system":
                for index, old in _text_parts(message):
                    new, labels = _stabilize(old, cfg)
                    if old != new:
                        _set_text(message, index, new)
                        changes.extend(labels)
        for choice in choices:
            msg = output[choice.message_index]
            parts = msg.get("content", "")
            if isinstance(parts, str):
                parts = msg["content"] = [{"type": "text", "text": parts}]
            if isinstance(parts, list) and parts:
                part = parts[choice.content_index if choice.content_index is not None else -1]
                if isinstance(part, dict):
                    mark = {"type": "ephemeral"}
                    if "cache_control" in part and part["cache_control"] != mark:
                        raise ValueError("refusing to overwrite an existing cache policy")
                    part["cache_control"] = mark
        if choices:
            changes.append(f"inserted_{len(choices)}_cache_breakpoints")

        prefix = []
        for msg in output:
            content = msg.get("content", "")
            if isinstance(content, list):
                prefix.extend(p["text"] for p in content if isinstance(p, dict)
                              and "cache_control" in p and p.get("text"))
            elif msg.get("role") == "system" and isinstance(content, str):
                prefix.append(content)
        digest = self._compute_prefix_hash("\n".join(prefix))
        hit = (context.previous_prefix_hash or self._previous_prefix_hash) == digest
        metrics = CacheMetrics(
            stable_prefix_tokens=cached, stable_prefix_hash=digest, breakpoints_inserted=len(choices),
            breakpoint_locations=choices, prefix_changed_from_previous=not hit,
            previous_prefix_hash=self._previous_prefix_hash, estimated_cache_hit=hit,
            estimated_savings_percent=90.0 if hit and cached else 0.0,
            cacheable_tokens=cached, non_cacheable_tokens=total - cached,
            cache_ttl_remaining_seconds=self.get_cache_ttl_seconds() if hit else None,
        )
        self._record_metrics(metrics)
        return CacheResult(output, metrics=metrics, tokens_before=total, tokens_after=total,
                           transforms_applied=changes, warnings=warnings)


# v0.46 uses ordered detectors. A structural label must not swallow a
# previously detected date, and an entropy span must not split either.
_SHAPES = tuple(map(re.compile, (
    r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}",
    r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?",
    r"\d{4}-\d{2}-\d{2}(?!\d)",
    r"(?<![0-9])\d{10,13}(?![0-9])",
    r"(?<![0-9])\d{1,2}:\d{2}(?::\d{2})?(?:\s*(?:AM|PM|am|pm))?(?![0-9])",
    r"\bv\d+\.\d+(?:\.\d+)?(?:-[a-zA-Z0-9.]+)?",
    r"\b(?:sk|pk|api|key|token|bearer|auth)[-_][a-zA-Z0-9]{16,}",
    r"\b[a-z]{2,6}_(?=[a-zA-Z0-9]*\d)[a-zA-Z0-9]{8,}",
    *(rf"\b[0-9a-fA-F]{{{size}}}\b" for size in (32, 40, 64)),
    r"eyJ[a-zA-Z0-9_-]+\.eyJ[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+",
)))
_LABELS = (
    "date time timestamp datetime created updated modified expires last current today now "
    "id uuid guid session request trace span transaction correlation token key secret "
    "user username email name phone address customer client employee member "
    "version build commit branch revision status state count total balance remaining load "
    "queue active pending order ticket case invoice reference"
).split()
_LABELED = re.compile(r"\b(?:" + "|".join(_LABELS) + r")(?!\w)\s*[:=]\s*([^\n,;]+)", re.IGNORECASE)
_IDENTIFIER = re.compile(r"\b[a-zA-Z0-9_-]{8,}\b")


def _volatile_id(text):
    letters = text.replace("-", "").replace("_", "")
    if not letters or letters.isalpha() or text.isdigit():
        return False
    length = len(text)
    entropy = 0.0
    for count in Counter(text).values():
        p = count / length
        entropy -= p * math.log2(p)
    return entropy / math.log2(length) >= 0.7


def _split_dynamic(text):
    # Linear occupancy map instead of rescanning every prior span for every match.
    occupied = bytearray(len(text))
    spans = []
    for detector in (*_SHAPES, _LABELED, _IDENTIFIER):
        for match in detector.finditer(text):
            if occupied.find(b"\x01", match.start(), match.end()) != -1:
                continue
            if detector is _IDENTIFIER and not _volatile_id(match.group()):
                continue
            start, end = match.span(1 if detector is _LABELED else 0)
            value = text[start:end].strip()
            if end - start < 2 or not value:
                continue
            occupied[start:end] = b"\x01" * (end - start)
            spans.append((start, end, value))
    if not spans:
        return text, []

    static, dynamic, cursor = [], [], 0
    for start, end, value in sorted(spans):
        static.append(text[cursor:start])
        dynamic.append(value)
        cursor = end
    static.append(text[cursor:])
    stripped = [line.rstrip() for line in "".join(static).split("\n")]
    return re.sub(r"\n{3,}", "\n\n", "\n".join(stripped)).strip(), dynamic


class OpenAICacheOptimizer(BaseCacheOptimizer):
    """Offline regex-only preview. Savings reproduce SDK estimates, not invoices."""

    MIN_TOKENS_FOR_CACHING = 1024
    CACHE_DISCOUNT_PERCENT = 50.0

    @property
    def name(self) -> str:
        return "openai-prefix-stabilizer"

    @property
    def provider(self) -> str:
        return "openai"

    @property
    def strategy(self) -> CacheStrategy:
        return CacheStrategy.PREFIX_STABILIZATION

    def _normalize_whitespace(self, content, collapse_blank_lines=True):
        normalized = []
        for line in content.replace("\r\n", "\n").replace("\r", "\n").split("\n"):
            prefix = line[:len(line) - len(line.lstrip())]
            normalized.append(prefix + " ".join(line.split()) if line.strip() else "")
        result = "\n".join(normalized).strip("\n")
        return re.sub(r"\n{3,}", "\n\n", result) if collapse_blank_lines else result

    def _estimate_total_tokens(self, messages):
        total = 0
        for message in messages:
            total += sum(self._count_tokens_estimate(text) for _, text in _text_parts(message))
            parts = message.get("content")
            if isinstance(parts, list):
                total += sum(85 for p in parts if isinstance(p, dict) and p.get("type") == "image_url")
        return total

    def estimate_savings(self, messages: list[dict[str, Any]], context: OptimizationContext) -> float:
        total = self._estimate_total_tokens(messages)
        if total < self.MIN_TOKENS_FOR_CACHING:
            return 0.0
        prefix = self._extract_system_content(messages)
        ratio = min(1.0, self._count_tokens_estimate(prefix) / total)
        hit = self._compute_prefix_hash(prefix) == self._previous_prefix_hash
        return ratio * self.CACHE_DISCOUNT_PERCENT * (1.0 if hit else 0.5)

    def optimize(
        self, messages: list[dict[str, Any]], context: OptimizationContext, config: CacheConfig | None = None,
    ) -> CacheResult:
        cfg = _policy(config or self.config)
        if not cfg.enabled:
            return CacheResult(messages)
        output, changes, warnings = deepcopy(messages), [], []
        any_dynamic = False
        for message in output:
            if message.get("role") != "system":
                continue
            blocks = isinstance(message.get("content"), list)
            if blocks:
                # deepcopy preserves aliases. Give each system text occurrence
                # its own slot so a shared user block isn't rewritten and a
                # repeated date isn't extracted twice from the same object.
                message["content"] = [
                    dict(part) if isinstance(part, dict) and part.get("type") == "text" else part
                    for part in message["content"]
                ]
            for index, text in _text_parts(message):
                static, dynamic = _split_dynamic(text)
                if dynamic:
                    any_dynamic = True
                    if not blocks:
                        changes.extend([f"extracted_{len(dynamic)}_dynamic_elements", "tier_regex"])
                if cfg.normalize_whitespace:
                    # v0.46 always collapses blank lines in block-form systems.
                    static = self._normalize_whitespace(static, blocks or cfg.collapse_blank_lines)
                    if not blocks:
                        changes.append("normalized_whitespace")
                if dynamic:
                    context_text = "\n".join(dynamic)
                    static = static.rstrip() + cfg.dynamic_separator + f"[Current Context]\n{context_text}\n"
                _set_text(message, index, static)
            if blocks and any_dynamic:
                changes.append("processed_content_blocks")

        prefix = self._extract_system_content(output)
        digest = self._compute_prefix_hash(prefix)
        previous = context.previous_prefix_hash or self._previous_prefix_hash
        changed = previous is not None and previous != digest
        before = self._estimate_total_tokens(messages)
        after = self._estimate_total_tokens(output)
        stable = self._count_tokens_estimate(prefix)
        minimum = self.MIN_TOKENS_FOR_CACHING
        cacheable = stable // 128 * 128 if stable >= minimum else 0
        discount = (cacheable / after) * self.CACHE_DISCOUNT_PERCENT if after and not changed else 0.0
        metrics = CacheMetrics(
            stable_prefix_tokens=stable, stable_prefix_hash=digest, previous_prefix_hash=previous,
            prefix_changed_from_previous=changed, estimated_cache_hit=not changed,
            estimated_savings_percent=discount, cacheable_tokens=cacheable,
            non_cacheable_tokens=max(0, after - stable),
        )
        if after < minimum:
            warnings.append(f"Prompt has ~{after} tokens, below OpenAI's {minimum} "
                            "token minimum for caching. Consider adding more static context.")
        if changed:
            warnings.append("Prefix changed from previous request - cache miss likely. "
                            "Consider reviewing what content is changing between requests.")
        self._record_metrics(metrics)
        return CacheResult(output, metrics=metrics, tokens_before=before, tokens_after=after,
                           transforms_applied=list(set(changes)), warnings=warnings)
