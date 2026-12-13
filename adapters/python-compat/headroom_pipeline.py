"""Explicit, in-memory text pipeline. No SDK import or provider selection.

Pipeline result contracts from headroom/transforms/pipeline.py and character
counts from tokenizers/{base,estimator}.py, v0.46.0 (af9f752c), © 2025
Headroom Contributors, Apache-2.0. ToolJsonMinifier is a custom stage,
not the default router. Only opt in for tools that return JSON *data*.
"""

from __future__ import annotations

import json
from time import perf_counter
from typing import Any, Never

from headroom_analysis import CacheAligner, CacheAlignerConfig, DiffArtifact, TransformDiff, TransformResult
from headroom_context import HeadroomConfig
from headroom_local import Tokenizer
from headroom_parser import parse_messages

__all__ = ["TransformPipeline"]


class ToolJsonMinifier:
    """Select tool outputs by passing tool_call_ids=(...) on each call."""

    __slots__ = ()
    name = "tool_json_minifier"


Transform = ToolJsonMinifier | CacheAligner
Provider = Never  # The local profile accepts None only.


class _Characters:
    """The SDK's CharacterCounter(4), for role + content text only."""

    def count_text(self, text):
        return max(1, (len(text) + 2) // 4) if text else 0

    def count_message(self, message):
        return 4 + self.count_text(message["role"]) + self.count_text(message["content"])

    def count_messages(self, messages):
        return 3 + sum(map(self.count_message, messages))


def _unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON key")
    return obj


def _minify(text):
    if not text.lstrip(" \r\n\t").startswith(("[", "{")):
        return text
    try:
        value = json.loads(text, object_pairs_hook=_unique)
        # Reject non-finite numbers, overflows and unpaired surrogate escapes.
        # Never use the re-serialized form: it can change numbers and escapes.
        json.dumps(value, ensure_ascii=False, allow_nan=False).encode()
    except (ValueError, RecursionError, OverflowError):
        return text
    out = []
    quoted = escaped = False
    for ch in text:
        if not quoted and ch in " \r\n\t":
            continue
        out.append(ch)
        if escaped:
            escaped = False
        elif ch == "\\":
            escaped = True
        elif ch == '"':
            quoted = not quoted
    return "".join(out)


def _id(value):
    return type(value) is str and 0 < len(value) <= 128 and value.isascii() and value.isprintable() and " " not in value


def _snapshot(messages, tool_ids):
    if type(messages) is not list or len(messages) > 2048:
        raise ValueError("expected at most 2048 text messages")
    if (type(tool_ids) is not tuple or len(tool_ids) > 2048 or not all(map(_id, tool_ids))
            or len(set(tool_ids)) != len(tool_ids)):
        raise ValueError("expected a tuple of unique short tool call IDs")
    copied, seen, size = [], set(), 0
    for item in messages.copy():
        if type(item) is not dict or len(item) > 4:
            raise TypeError("expected plain messages")
        msg = item.copy()
        if any(type(k) is not str for k in msg):
            raise TypeError("expected plain message keys")
        role, text = msg.get("role"), msg.get("content")
        if (type(role) is not str or role not in ("system", "user", "assistant", "tool")
                or type(text) is not str or len(text) > 131072):
            raise ValueError("expected plain role and bounded text")
        if role == "tool":
            key = msg.get("tool_call_id")
            if (not _id(key) or key in seen or type(msg.get("is_error", False)) is not bool
                    or msg.keys() - {"role", "content", "tool_call_id", "is_error"}):
                raise ValueError("expected a unique tool ID and optional boolean is_error")
            seen.add(key)
        elif len(msg) != 2:
            raise ValueError("unexpected message metadata")
        n = len(text.encode())
        size += n
        if n > 131072 or size > 524288:
            raise ValueError("text exceeds 128 KiB per message or 512 KiB in total")
        copied.append(msg)
    if not seen.issuperset(tool_ids):
        raise ValueError("unknown tool call ID")
    return copied


def _elapsed(start):
    return (perf_counter() - start) * 1000


class TransformPipeline:
    """Preview explicit local stages, not the default SDK pipeline."""

    def __init__(
        self,
        config: HeadroomConfig | None = None,
        transforms: list[Transform] | None = None,
        provider: Provider | None = None,
    ):
        if provider is not None or type(transforms) is not list or len(transforms) > 2:
            raise ValueError("supply explicit local stages without a provider")
        if config is None:
            config = HeadroomConfig(discover_pipeline_extensions=False)
        if (type(config) is not HeadroomConfig or type(config.generate_diff_artifact) is not bool
                or config.store_url is not None or config.omlx_target_api_url is not None
                or config.discover_pipeline_extensions is not False or config.intercept_tool_results is not False
                or type(config.pipeline_extensions) is not list or config.pipeline_extensions):
            raise ValueError("disable storage, endpoints, extensions and interceptors")
        self._diff = config.generate_diff_artifact
        # Snapshot declarations, never retain or invoke caller-supplied methods.
        names = []
        seen = set()
        for stage in transforms.copy():
            if type(stage) is CacheAligner and type(stage.config) is CacheAlignerConfig:
                if type(stage.config.enabled) is not bool:
                    raise ValueError("expected a boolean cache detector switch")
                enabled = stage.config.enabled
            elif type(stage) is ToolJsonMinifier:
                enabled = True
            else:
                raise TypeError("expected only local cache detector or tool JSON declarations")
            name = type(stage).name
            if name in seen:
                raise ValueError("duplicate stage")
            seen.add(name)
            if enabled:
                names.append(name)
        self._names = tuple(names)

    def simulate(self, messages: list[dict[str, Any]], model: str, **kwargs: Any) -> TransformResult:
        return self.apply(messages, model, record_metrics=False, **kwargs)

    def apply(self, messages: list[dict[str, Any]], model: str, **kwargs: Any) -> TransformResult:
        if any(type(key) is not str for key in kwargs):
            raise TypeError("expected plain option names")
        limit = kwargs.pop("model_limit", None)
        if limit is None:
            raise ValueError("model_limit is required. Provide it via kwargs or "
                             "configure model_context_limits in HeadroomClient.")
        frozen = kwargs.pop("frozen_message_count", 0)
        threshold = kwargs.pop("waste_signal_token_limit", 100000)
        request_id = kwargs.pop("request_id", "")
        selected = kwargs.pop("tool_call_ids", ())
        if (kwargs.pop("record_metrics", None) is not False or kwargs
                or type(model) is not str or model != "local-character-v046"
                or type(limit) is not int or limit <= 0 or type(frozen) is not int or frozen < 0
                or type(threshold) is not int or not 0 <= threshold <= 100000
                or type(request_id) is not str or len(request_id) > 128
                or not request_id.isascii() or not request_id.isprintable()):
            raise ValueError("expected the offline character profile and record_metrics=False")
        start = perf_counter()
        original = _snapshot(messages, selected)
        if selected and ToolJsonMinifier.name not in self._names:
            raise ValueError("tool selection requires an explicit minifier")
        targets = set(selected)
        current = [row.copy() for row in original]
        timing = {"_deep_copy": _elapsed(start)}
        counter = Tokenizer(_Characters(), model)
        start = perf_counter()
        before = counter.count_messages(original)
        timing["_initial_token_count"] = _elapsed(start)
        started = perf_counter()
        labels, markers, warnings, diffs = [], [], [], []
        for name in self._names:
            if name == CacheAligner.name:
                detector = CacheAligner(CacheAlignerConfig(enabled=True))
                if not detector.should_apply(current, counter):
                    continue
                start = perf_counter()
                result = detector._measure(current, counter, frozen, log=False)
                markers.extend(result.markers_inserted)
                warnings.extend(result.warnings)
            else:
                rows = [row for row in current[frozen:] if row.get("tool_call_id") in targets
                        and not row.get("is_error")]
                if not rows:
                    continue
                start = perf_counter()
                initial = counter.count_messages(current)
                changed = []
                for row in rows:
                    text = row["content"]
                    compact = _minify(text)
                    if counter.count_text(compact) < counter.count_text(text):
                        row["content"] = compact
                        changed.append(name)
                result = TransformResult(current, initial, counter.count_messages(current), changed)
            timing[name] = _elapsed(start)
            current = result.messages
            labels.extend(result.transforms_applied)
            if self._diff:
                diffs.append(TransformDiff(name, result.tokens_before, result.tokens_after,
                                           result.tokens_before - result.tokens_after,
                                           details=", ".join(result.transforms_applied), duration_ms=timing[name]))
        start = perf_counter()
        after = counter.count_messages(current)
        timing["_final_token_count"] = _elapsed(start)
        timing["pipeline_total"] = _elapsed(started)
        diff = DiffArtifact(request_id, before, after, before - after, diffs) if self._diff else None
        waste = None
        if before - after > 100 and before <= threshold:
            _, _, signals = parse_messages(original, counter, compressed_messages=current)
            if signals.total():
                waste = signals
        return TransformResult(current, before, after, labels, markers, warnings, diff,
                               timing=timing, waste_signals=waste)
