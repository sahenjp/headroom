"""Read-only local request history for the v0.46 client and report diagnostics.

Usage: pass the RequestMetrics records from headroom_analysis.describe_result
to MetricHistory, then call get_metrics(), get_summary() or report_data().
report_preview() adds the unpriced report period and recommendations.
No SDK import, file access, prices, model calls or implicit collection.
Adapted from headroom/{client,storage/sqlite,reporting/generator}.py,
af9f752c, © 2025 Headroom Contributors, Apache-2.0.
"""

from __future__ import annotations

from dataclasses import dataclass, field, fields
from datetime import datetime, timezone
import json
from math import fsum, isfinite
from typing import Any

from headroom_analysis import RequestMetrics


_LABELS = (
    ("json_bloat", "Tool JSON Bloat"),
    ("html_noise", "HTML Noise"),
    ("base64", "Base64 Blobs"),
    ("whitespace", "Whitespace"),
    ("dynamic_date", "Dynamic Dates"),
    ("reread", "Re-served Tool Results"),
    ("reread_compressed", "Re-served After Compression"),
    ("history_bloat", "History Bloat"),
)


def _utc(value):
    if type(value) is not datetime or (value.tzinfo is not None and type(value.tzinfo) is not timezone):
        raise TypeError("expected a naive UTC or fixed-offset datetime")
    if value.tzinfo is not None:
        value = value.astimezone(timezone.utc).replace(tzinfo=None)
    return value.isoformat(timespec="microseconds")


def _text(value):
    if type(value) is not str or len(value) > 4096:
        raise ValueError("expected a bounded metric label")
    value.encode("utf-8")
    return value


def _count(value):
    if type(value) is not int or not 0 <= value < 2**40:
        raise ValueError("expected a nonnegative metric count below 2**40")
    return value


def _pack(record):
    if type(record) is not RequestMetrics:
        raise TypeError("expected a local RequestMetrics record")
    # Select declared fields only. Never run a foreign object's copy hooks.
    data = {}
    for entry in fields(RequestMetrics):
        key = entry.name
        value = getattr(record, key)
        if key == "timestamp":
            value = _utc(value)
        elif key in ("block_breakdown", "waste_signals"):
            if type(value) is not dict or len(value) > 128:
                raise ValueError("expected a bounded metric mapping")
            value = {_text(k): _count(v) for k, v in value.items()}
        elif key == "transforms_applied":
            if type(value) is not list or len(value) > 256:
                raise ValueError("expected a bounded transform list")
            value = [_text(v) for v in value]
        elif key in ("stream", "estimated_cache_hit", "semantic_cache_hit"):
            if type(value) is not bool:
                raise ValueError("expected a boolean metric flag")
        elif key in ("cache_alignment_score", "estimated_savings_percent"):
            if type(value) not in (int, float) or not 0 <= value <= 100 or not isfinite(value):
                raise ValueError("expected a finite percentage")
            value = float(value)
        elif key in ("tokens_output", "cached_tokens"):
            value = None if value is None else _count(value)
        elif key in ("cacheable_tokens", "breakpoints_inserted", "tool_units_dropped",
                     "turns_dropped", "tokens_input_before", "tokens_input_after"):
            value = _count(value)
        elif key in ("error", "cache_optimizer_used", "cache_optimizer_strategy"):
            value = None if value is None else _text(value)
        elif key in ("request_id", "model", "mode", "messages_hash", "stable_prefix_hash"):
            value = _text(value)
        else:
            raise ValueError("unrecognized metric schema")
        data[key] = value
    raw = json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode()
    if len(raw) > 65536:
        raise ValueError("metric exceeds 64 KiB")
    return data["timestamp"], data["request_id"], data["model"], data["mode"], raw


def _unpack(row):
    values = json.loads(row[-1])
    values["timestamp"] = datetime.fromisoformat(values["timestamp"])
    return RequestMetrics(**values)


def _summary(rows):
    n = len(rows)
    before = sum(r.tokens_input_before for r in rows)
    after = sum(r.tokens_input_after for r in rows)
    signed = before - after
    return {
        "total_requests": n,
        "total_tokens_before": before,
        "total_tokens_after": after,
        "total_tokens_saved": signed,
        "avg_tokens_saved": signed / n if signed else 0,
        "avg_cache_alignment": (fsum(r.cache_alignment_score for r in rows) / n or 0) if n else 0,
        "audit_count": sum(r.mode == "audit" for r in rows),
        "optimize_count": sum(r.mode == "optimize" for r in rows),
    }


@dataclass(frozen=True, slots=True, init=False)
class MetricHistory:
    """Immutable snapshot. Supply unique IDs and records in capture order.

    All state, including optional diagnostic error strings, stays in this
    instance. Use synthetic or redacted records only. The snapshot is not
    a live SDK store and cannot generate or assert actual provider usage.
    """

    _rows: tuple = field(repr=False)

    def __init__(self, records):
        if type(records) not in (list, tuple) or len(records) > 4096:
            raise ValueError("expected at most 4096 records")
        packed, ids, size = [], set(), 0
        for record in tuple(records):
            row = _pack(record)
            if row[1] in ids:
                raise ValueError("duplicate request ID; supply a resolved snapshot")
            ids.add(row[1])
            size += len(row[-1])
            if size > 16 * 1024 * 1024:
                raise ValueError("snapshot exceeds 16 MiB")
            packed.append(row)
        object.__setattr__(self, "_rows", tuple(packed))

    def _window(self, start, end):
        lo = _utc(start) if start is not None else None
        hi = _utc(end) if end is not None else None
        return [r for r in self._rows if (lo is None or r[0] >= lo) and (hi is None or r[0] <= hi)]

    def get_metrics(
        self, start_time: datetime | None = None, end_time: datetime | None = None,
        model: str | None = None, mode: str | None = None, limit: int = 100,
    ) -> list[RequestMetrics]:
        if type(limit) is not int or limit >= 2**63:
            raise ValueError("expected an integer page size below 2**63")
        if limit < 0:
            raise ValueError(f"limit must be non-negative, got {limit}")
        if model is not None:
            _text(model)
        if mode is not None:
            _text(mode)
        matches = [r for r in self._window(start_time, end_time)
                   if (model is None or r[2] == model) and (mode is None or r[3] == mode)]
        matches.sort(key=lambda r: r[:2], reverse=True)
        return [_unpack(r) for r in matches[:limit]]

    def get_summary(
        self, start_time: datetime | None = None, end_time: datetime | None = None,
    ) -> dict[str, Any]:
        # Summary includes all matching records, not the first query page.
        return _summary([_unpack(r) for r in self._window(start_time, end_time)])

    def report_data(self, start_time=None, end_time=None):
        """Numerical report inputs only. No HTML, file writes or pricing lookup."""
        records = self._window(start_time, end_time)
        records.sort(key=lambda r: r[0])  # timestamp ASC; preserve input order on ties
        rows = [_unpack(row) for row in records]
        stats = _summary(rows)
        before, after = stats["total_tokens_before"], stats["total_tokens_after"]
        stats["tpm_multiplier"] = before / max(1, after) if before else 1.0
        totals = dict.fromkeys((k for k, _ in _LABELS), 0)
        requests = []
        for r in rows:
            saved = r.tokens_input_before - r.tokens_input_after
            for key in totals:
                totals[key] += r.waste_signals.get(key, 0)
            # Rereads measure downstream costs, not an explanation for savings.
            removed = sum(v for k, v in r.waste_signals.items() if k not in ("reread", "reread_compressed"))
            totals["history_bloat"] += max(0, saved - removed)
            requests.append(dict(request_id=r.request_id, model=r.model, mode=r.mode,
                                 tokens_before=r.tokens_input_before, tokens_saved=saved,
                                 cache_alignment=r.cache_alignment_score))
        peak = max(totals.values())
        bars = [dict(label=label, tokens=totals[k], percentage=totals[k] / peak * 100 if peak else 0)
                for k, label in _LABELS]
        bars.sort(key=lambda b: b["tokens"], reverse=True)
        requests.sort(key=lambda entry: entry["tokens_saved"], reverse=True)
        return dict(stats=stats, waste_histogram=bars, top_requests=requests[:10])

    def report_preview(self, start_time: datetime | None = None, end_time: datetime | None = None) -> dict[str, Any]:
        """Return v0.46 report inputs without a clock, price lookup, HTML or storage."""
        view = self.report_data(start_time, end_time)
        # Window filtering uses UTC; the report labels the supplied calendar dates.
        if start_time is not None and end_time is not None:
            period = f"{start_time.date()} to {end_time.date()}"
        elif start_time is not None:
            period = f"Since {start_time.date()}"
        elif end_time is not None:
            period = f"Until {end_time.date()}"
        else:
            period = "All time"
        view["period"] = period
        view["stats"]["estimated_savings"] = "unavailable"
        view["recommendations"] = _recommendations(view["stats"], view["waste_histogram"])
        return view


def _recommendations(stats, histogram):
    """Keep the order and strict thresholds of the unpriced v0.46 report."""
    totals = {bar["label"]: bar["tokens"] for bar in histogram}
    advice = []
    if stats["avg_cache_alignment"] < 50:
        advice.append(dict(
            title="Improve Cache Alignment",
            description="Your cache alignment score is low. Consider moving dynamic content "
                        "(dates, timestamps, session IDs) out of system prompts into user messages.",
        ))
    if totals["Tool JSON Bloat"] > 10_000:
        advice.append(dict(
            title="Enable Tool Output Compression",
            description=f"Detected {totals['Tool JSON Bloat']:,} tokens of tool JSON bloat. "
                        "Switch to 'optimize' mode and configure tool profiles to compress large tool outputs.",
        ))
    if totals["History Bloat"] > 50_000:
        advice.append(dict(
            title="Review Rolling Window Settings",
            description=f"Detected {totals['History Bloat']:,} tokens of history bloat. "
                        "Consider reducing keep_last_turns or increasing output_buffer_tokens.",
        ))
    audit, optimize = stats["audit_count"], stats["optimize_count"]
    if audit > 2 * optimize:
        advice.append(dict(
            title="Switch to Optimize Mode",
            description=f"{audit} requests in audit mode vs {optimize} in optimize. "
                        "Consider switching default_mode to 'optimize' to realize token savings.",
        ))
    saved = stats["total_tokens_saved"]
    if saved > 0:
        advice.append(dict(
            title="Continue Monitoring",
            description=f"You've saved {saved:,} tokens so far. "
                        f"Estimated cost savings: {stats['estimated_savings']}. Keep up the good work!",
        ))
    else:
        advice.append(dict(
            title="Get Started",
            description="No optimizations applied yet. Try setting headroom_mode='optimize' "
                        "on your next request to start seeing token savings.",
        ))
    return advice
