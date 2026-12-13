"""Independent, local v0.46 SDK diagnostics; no SDK, transport or telemetry.

Public records, cache detection and prefix rules adapted from headroom/config.py,
transforms/cache_aligner.py and utils.py (Headroom v0.46.0),
© 2025 Headroom Contributors, Apache-2.0.
"""

from __future__ import annotations

import base64
from collections import Counter
from copy import deepcopy
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from hashlib import sha256
import json
import logging
from typing import Any, Literal
from uuid import UUID

from headroom_local import Tokenizer, WasteSignals
from headroom_parser import parse_messages

__all__ = [
    "CacheAligner", "CacheAlignerConfig", "CachePrefixMetrics", "DiffArtifact",
    "TransformDiff", "TransformResult", "HeadroomMode", "RequestMetrics",
]


class HeadroomMode(str, Enum):
    AUDIT = "audit"
    OPTIMIZE = "optimize"
    SIMULATE = "simulate"


@dataclass
class CacheAlignerConfig:
    enabled: bool = False
    use_dynamic_detector: bool = True
    detection_tiers: list[Literal["regex", "ner", "semantic"]] = field(default_factory=lambda: ["regex"])
    extra_dynamic_labels: list[str] = field(default_factory=list)
    entropy_threshold: float = 0.7
    date_patterns: list[str] = field(default_factory=lambda: [
        r"Current [Dd]ate:?\s*\d{4}-\d{2}-\d{2}",
        r"Today is \w+,?\s+\w+ \d+",
        r"Today's date:?\s*\d{4}-\d{2}-\d{2}",
        r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}",
    ])
    normalize_whitespace: bool = True
    collapse_blank_lines: bool = True
    dynamic_tail_separator: str = "\n\n---\n[Dynamic Context]\n"


@dataclass
class CachePrefixMetrics:
    stable_prefix_bytes: int
    stable_prefix_tokens_est: int
    stable_prefix_hash: str
    prefix_changed: bool
    previous_hash: str | None = None


@dataclass
class TransformDiff:
    transform_name: str
    tokens_before: int
    tokens_after: int
    tokens_saved: int
    items_removed: int = 0
    items_kept: int = 0
    details: str = ""
    duration_ms: float = 0.0


@dataclass
class DiffArtifact:
    request_id: str
    original_tokens: int
    optimized_tokens: int
    total_tokens_saved: int
    transforms: list[TransformDiff] = field(default_factory=list)


@dataclass
class MessageDecision:
    message_index: int
    role: str
    tokens_before: int
    tokens_after: int
    action: str


@dataclass
class TransformResult:
    messages: list[dict[str, Any]]
    tokens_before: int
    tokens_after: int
    transforms_applied: list[str]
    markers_inserted: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    diff_artifact: DiffArtifact | None = None
    cache_metrics: CachePrefixMetrics | None = None
    timing: dict[str, float] = field(default_factory=dict)
    waste_signals: WasteSignals | None = None
    message_decisions: list[MessageDecision] = field(default_factory=list)

    @property
    def transforms_summary(self) -> dict[str, int]:
        return dict(Counter(self.transforms_applied))


@dataclass
class RequestMetrics:
    request_id: str
    timestamp: datetime
    model: str
    stream: bool
    mode: str
    tokens_input_before: int
    tokens_input_after: int
    tokens_output: int | None = None
    block_breakdown: dict[str, int] = field(default_factory=dict)
    waste_signals: dict[str, int] = field(default_factory=dict)
    stable_prefix_hash: str = ""
    cache_alignment_score: float = 0.0
    cached_tokens: int | None = None
    cache_optimizer_used: str | None = None
    cache_optimizer_strategy: str | None = None
    cacheable_tokens: int = 0
    breakpoints_inserted: int = 0
    estimated_cache_hit: bool = False
    estimated_savings_percent: float = 0.0
    semantic_cache_hit: bool = False
    transforms_applied: list[str] = field(default_factory=list)
    tool_units_dropped: int = 0
    turns_dropped: int = 0
    messages_hash: str = ""
    error: str | None = None


def _label(token):
    if len(token) == 36 and token.count("-") == 4:
        try:
            UUID(token)
            return "uuid"
        except ValueError:
            pass
    # This is shape detection, not authentication. Never emit the token.
    if token.count(".") == 2:
        pieces = token.split(".")
        if min(map(len, pieces)) >= 4:
            try:
                for piece in pieces:
                    base64.urlsafe_b64decode(piece.encode("ascii") + b"=" * (-len(piece) % 4))
                return "jwt"
            except ValueError:
                pass
    if len(token) >= 8 and ("-" in token or "T" in token):
        try:
            datetime.fromisoformat(token[:-1] + "+00:00" if token.endswith("Z") else token)
            return "iso8601"
        except ValueError:
            pass
    if len(token) in (32, 40, 64):
        try:
            int(token, 16)
            return "hex_hash"
        except ValueError:
            pass
    return None


def _systems(messages):
    return (m["content"] for m in messages if m.get("role") == "system"
            and isinstance(m.get("content"), str))


def _volatile(messages):
    return Counter(label for text in _systems(messages) for part in text.split()
                   if (label := _label(part.strip(".,;:!?\"'()[]{}<>"))))


def _digest(text):
    return sha256(text.encode("utf-8", errors="surrogatepass")).hexdigest()[:16]


def _canonical(value, *, ascii_only=True):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=ascii_only)


def compute_messages_hash(messages: list[dict[str, Any]]) -> str:
    return _digest(_canonical(messages))


def compute_prefix_hash(messages: list[dict[str, Any]], prefix_count: int | None = None) -> str:
    if not messages:
        return _digest("")
    if prefix_count is None:
        # The client hashes the leading system messages plus the first live turn.
        for prefix_count, msg in enumerate(messages, 1):
            if msg.get("role") != "system":
                break
    return compute_messages_hash(messages[:prefix_count])


class CacheAligner:
    """Measure prefix drift. A detector never edits or injects a prompt."""

    name = "cache_aligner"

    def __init__(self, config: CacheAlignerConfig | None = None):
        self.config = config or CacheAlignerConfig()
        self._previous_prefix_hash = None

    def should_apply(self, messages: list[dict[str, Any]], tokenizer: Tokenizer, **kwargs: Any) -> bool:
        policy = kwargs.get("compression_policy")
        return bool(self.config.enabled and (policy is None or policy.cache_aligner_enabled)
                    and any(_systems(messages)))

    def get_alignment_score(self, messages: list[dict[str, Any]]) -> float:
        return max(0.0, 100.0 - 10 * _volatile(messages).total())

    def apply(self, messages: list[dict[str, Any]], tokenizer: Tokenizer, **kwargs: Any) -> TransformResult:
        return self._measure(messages, tokenizer, kwargs.get("frozen_message_count", 0), log=True)

    def _measure(self, messages, tokenizer, frozen, *, log):
        before = tokenizer.count_messages(messages)
        detached = deepcopy(messages)
        frozen = max(0, frozen)
        findings = _volatile(detached[frozen:])
        warnings = []
        if findings:
            counts = ", ".join(f"{key}={value}" for key, value in sorted(findings.items()))
            warnings.append(f"CacheAligner: detected volatile content in system prompt ({counts}); "
                            "cache prefix unstable. Move dynamic values out of the system prompt "
                            "to recover cache hits.")
            if log:
                logging.getLogger(__name__).warning(warnings[0])

        # The detector's hash covers all system text on the first turn,
        # and the frozen transcript plus any trailing systems on later turns.
        if frozen:
            trailing = [m for m in detached[frozen:] if m.get("role") == "system"]
            scope = _canonical(dict(frozen_prefix=detached[:frozen], trailing_system=trailing), ascii_only=False)
        else:
            scope = "\n---\n".join(_systems(detached))
        previous, current = self._previous_prefix_hash, _digest(scope)
        metrics = CachePrefixMetrics(len(scope.encode()), tokenizer.count_text(scope), current,
                                     previous is not None and current != previous, previous)
        self._previous_prefix_hash = current
        return TransformResult(detached, before, tokenizer.count_messages(detached), [],
                               markers_inserted=["stable_prefix_hash:" + current],
                               warnings=warnings, cache_metrics=metrics)


def describe_result(messages, result, tokenizer, *, request_id, timestamp, model):
    """Summarize one trusted local lossless result; no provider or I/O.

    Recount for consistency, not authenticity. This is a diagnostic helper,
    not a decoder, proof of losslessness, or replay of upstream pipeline timing.
    """
    before = tokenizer.count_messages(messages)
    after = tokenizer.count_messages(result.messages)
    saved = before - after
    if (result.lossless is not True or saved < 0 or len(messages) != len(result.messages)
            or (before, after, saved) != (result.tokens_before, result.tokens_after, result.tokens_saved)):
        raise ValueError("expected a consistent, verified lossless result")
    _, breakdown, waste = parse_messages(messages, tokenizer, result.messages)
    transforms = list(result.transforms_applied)
    metrics = RequestMetrics(
        request_id, timestamp, model, False, HeadroomMode.OPTIMIZE.value, before, after,
        block_breakdown=breakdown, waste_signals=waste.to_dict(),
        stable_prefix_hash=compute_prefix_hash(result.messages),
        cache_alignment_score=CacheAligner().get_alignment_score(messages),
        transforms_applied=transforms, messages_hash=compute_messages_hash(messages),
    )
    diff = TransformDiff("rust_lossless", before, after, saved, details=", ".join(transforms))
    return metrics, DiffArtifact(request_id, before, after, saved, [diff])
