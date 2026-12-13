"""Opt-in v0.46.0 result API. Rust generates candidates; Python checks them.

This module neither replaces nor patches headroom. Install the pinned SDK in
an isolated environment and set HEADROOM_OFFLINE=1 before importing it.
"""

from __future__ import annotations

import os
import threading
from dataclasses import replace
from datetime import datetime
from importlib.metadata import version
from types import SimpleNamespace
from typing import Any

from headroom_analysis import RequestMetrics
from headroom_context import ClientContext, ContextBudget
from headroom_metric_history import MetricHistory
from headroom_rust_compat import RustCompressor, _decode, _edits

if os.environ.get("HEADROOM_OFFLINE") != "1" or version("headroom-ai") != "0.46.0":
    raise RuntimeError("use an offline environment with headroom-ai==0.46.0 and HEADROOM_OFFLINE=1")

from headroom import (
    CompressConfig, CompressResult, MessageDecision, SimulationResult, expand_compacted, is_compacted,
)
from headroom.tokenizers.estimator import EstimatingTokenCounter
from headroom.transforms.compaction_codec import contains_removal_marker, factor_values, same_json

__all__ = ["RustSDK", "RustSession", "SimulationResult", "CompressConfig", "CompressResult", "MessageDecision",
           "expand_compacted", "is_compacted"]

_MODEL = "claude-sonnet-4-5-20250929"


def _check_config(config, overrides):
    if config is not None and not isinstance(config, CompressConfig):
        raise TypeError("expected headroom.CompressConfig")
    cfg = replace(config if config is not None else CompressConfig(), **overrides)
    if (cfg.mode not in (None, "agent") or cfg.kompress_model not in (None, "disabled")
            or cfg.compress_user_messages or cfg.target_ratio is not None or cfg.savings_profile):
        raise ValueError("the Rust SDK bridge only supports lossless JSON tool output")
    for n in (cfg.frozen_message_count, cfg.protect_recent, cfg.min_tokens_to_compress):
        if type(n) is not int or n < 0:
            raise ValueError("expected nonnegative integer thresholds")
    return cfg


def _verify_message(original, candidate, cfg, counter):
    """Return a message only after all its edits are independently reversible."""
    edits = list(_edits(original, candidate))
    if not edits:
        return original, "passthrough:unchanged"
    for path, old, rendered in edits:
        if counter.count_text(old) < cfg.min_tokens_to_compress:
            return original, "protected:min_tokens"
        try:
            # Do not let last-key-wins parsing turn duplicate keys into a match.
            rows = _decode(old.encode())
            decoded = expand_compacted(rendered)
            if decoded is None or not same_json(decoded, rows):
                return original, "reverted:unverified"
            if cfg.mode == "agent":
                factored = factor_values(rendered)
                if (len(factored.encode()) < len(rendered.encode())
                        and same_json(expand_compacted(factored), rows)):
                    # Write only to the private reply, never to the caller's tree.
                    parent = candidate
                    for key in path[:-1]:
                        parent = parent[key]
                    parent[path[-1]] = factored
        except (ValueError, TypeError, OverflowError, RecursionError):
            return original, "reverted:unverified"
    if counter.count_message(candidate) >= counter.count_message(original):
        return original, "protected:inflation"
    return candidate, "compressed:smart_crusher"


class RustSDK:
    """A lossless-only subset of the v0.46.0 compress/densify call shapes."""

    def __init__(self, *, port: int, warm_routes: bool = False):
        if type(warm_routes) is not bool:
            raise TypeError("expected a boolean warm_routes option")
        self._client = RustCompressor(port=port)
        self._routes = None
        if warm_routes:
            from headroom_rust_hooks import RouteHistory

            self._routes = RouteHistory()

    def densify(self, messages, model=_MODEL, model_limit=200000, **kwargs) -> CompressResult:
        kwargs["mode"] = "agent"
        return self.compress(messages, model=model, model_limit=model_limit, **kwargs)

    def compress(self, messages, model=_MODEL, model_limit=200000, optimize=True,
                 hooks=None, config=None, **kwargs) -> CompressResult:
        if not messages or not optimize:
            return CompressResult(messages=messages)
        if hooks is not None and not all(callable(getattr(hooks, name, None)) for name in
                                         ("pre_compress", "compute_biases", "post_compress")):
            raise ValueError("expected compression hook methods")
        if type(model_limit) is not int or model_limit <= 0:
            raise ValueError("expected a positive model_limit")
        cfg = _check_config(config, kwargs)
        run = None
        veto = set()
        if hooks is not None:
            from headroom_rust_hooks import HookRun, route_trace

            try:
                run = HookRun(hooks, model)
                veto = run.prepare(messages)
                candidates = run.candidates(self._client, messages, veto)
            except Exception:
                # A failed veto or a request rewrite must not silently enable edits.
                return CompressResult(messages=messages)
        else:
            result = self._client._request(messages, model)
            candidates = result["messages"] if result is not None else None
        if candidates is None:
            return CompressResult(messages=messages)

        # Never resolve an online tokenizer by model name. Recount the actual
        # output, since factoring, protected prefixes or reverts can change it.
        counter = EstimatingTokenCounter()
        diagnostics = [] if cfg.diagnostics or os.environ.get("HEADROOM_DIAGNOSTICS") == "1" else None
        output, transforms, actions = [], [], []
        # Lifecycle events describe the raw router result; agent factoring
        # happens only after INPUT_COMPRESSED, as in SDK 0.46.
        stage_cfg = replace(cfg, mode=None) if run else cfg
        reverted = 0
        for i, (old, new) in enumerate(zip(messages, candidates, strict=True)):
            if i < cfg.frozen_message_count:
                chosen, action = old, "protected:frozen_prefix"
            elif i in veto:
                chosen, action = old, "protected:hook"
            elif i >= len(messages) - max(4, cfg.protect_recent):
                chosen, action = old, "protected:recent"
            else:
                chosen, action = _verify_message(old, new, stage_cfg, counter)
            output.append(chosen)
            if chosen is not old:
                transforms.append("smart_crusher:compaction")
            if action == "reverted:unverified":
                reverted += 1
            if run:
                actions.append(action)
            elif diagnostics is not None:
                diagnostics.append(MessageDecision(
                    message_index=i, role=old.get("role", ""),
                    tokens_before=counter.count_message(old),
                    tokens_after=counter.count_message(chosen), action=action,
                ))

        before, after = counter.count_messages(messages), counter.count_messages(output)
        changed = bool(transforms)
        if run:
            try:
                transforms = route_trace(messages, output, actions, counter, cfg, diagnostics,
                                         history=self._routes, biases=run.biases)
                run.routed(output, before, after, transforms)
            except Exception:
                return CompressResult(messages=messages)
            if changed and cfg.mode == "agent":
                for i, (old, new) in enumerate(zip(messages, output, strict=True)):
                    if new is not old:
                        output[i], action = _verify_message(old, new, cfg, counter)
                        reverted += int(action == "reverted:unverified")
                after = counter.count_messages(output)
        lossless = None
        if cfg.mode == "agent" or cfg.verify_lossless:
            lossless = not any(contains_removal_marker(str(m.get("content", ""))) for m in output)
        final = CompressResult(
            messages=output if changed else messages,
            tokens_before=before, tokens_after=after, tokens_saved=before - after,
            compression_ratio=(before - after) / before if before else 0.0,
            transforms_applied=transforms, diagnostics=diagnostics, lossless=lossless,
            reverted_messages=reverted,
        )
        if run:
            try:
                run.post(final)
            except Exception:
                return CompressResult(messages=messages)
        return final


class RustSession(RustSDK):
    """Counters, dry runs and optional read-only metrics. No provider or message store."""

    def __init__(self, *, port: int, warm_routes: bool = False, context: ClientContext | None = None,
                 provider_limit: int | None = None,
                 metric_records: list[RequestMetrics] | tuple[RequestMetrics, ...] | None = None):
        if context is not None and type(context) is not ClientContext:
            raise TypeError("expected a local ClientContext")
        if context is not None and (context.cache_aligner_enabled or not context.smart_crusher_enabled):
            raise ValueError("context simulation supports only the default transform flags")
        if provider_limit is not None and (context is None or type(provider_limit) is not int or provider_limit <= 0):
            raise ValueError("pass an explicit context and positive offline provider limit")
        super().__init__(port=port, warm_routes=warm_routes)
        self._context = context
        self._provider_limit = provider_limit
        # Snapshot only explicitly supplied local records, never session traffic.
        self._metric_history = None if metric_records is None else MetricHistory(metric_records)
        self._lock = threading.Lock()
        self._stats = dict(requests_total=0, requests_optimized=0, requests_audit=0,
                           tokens_saved_total=0, cache_hits=0)
        self.messages = SimpleNamespace(simulate=self.simulate)
        self.chat = SimpleNamespace(completions=SimpleNamespace(simulate=self.simulate))

    def compress(self, messages, model=_MODEL, model_limit=200000, optimize=True,
                 hooks=None, config=None, **kwargs) -> CompressResult:
        result = super().compress(messages, model, model_limit, optimize, hooks, config, **kwargs)
        with self._lock:
            self._stats["requests_total"] += 1
            self._stats["requests_optimized" if optimize else "requests_audit"] += 1
            self._stats["tokens_saved_total"] += result.tokens_saved
        return result

    def get_stats(self):
        with self._lock:
            return {
                "session": dict(self._stats),
                "config": dict(mode="optimize", provider="rust-loopback",
                               cache_optimizer=None, semantic_cache=False),
                "transforms": dict(smart_crusher_enabled=True, cache_aligner_enabled=False),
            }

    def _history(self) -> MetricHistory:
        if self._metric_history is None:
            raise ValueError("pass metric_records when creating the session")
        return self._metric_history

    def get_metrics(
        self, start_time: datetime | None = None, end_time: datetime | None = None,
        model: str | None = None, mode: str | None = None, limit: int = 100,
    ) -> list[RequestMetrics]:
        """Query a private snapshot. Each call returns detached local records."""
        return self._history().get_metrics(start_time, end_time, model, mode, limit)

    def get_summary(
        self, start_time: datetime | None = None, end_time: datetime | None = None,
    ) -> dict[str, Any]:
        """Summarize the full snapshot window, independently of get_stats()."""
        return self._history().get_summary(start_time, end_time)

    def simulation_budget(self, *, model: str,
                          headroom_output_buffer_tokens: int | None = None) -> ContextBudget:
        """Read the configured projection without sending a request or recording a saving."""
        if self._context is None:
            raise ValueError("pass a ClientContext when creating the session")
        return self._context.resolve(model, provider_limit=self._provider_limit,
                                     headroom_output_buffer_tokens=headroom_output_buffer_tokens)

    def simulate(self, *, model, messages, headroom_mode="optimize",
                 headroom_output_buffer_tokens=None, headroom_tool_profiles=None,
                 **kwargs) -> SimulationResult:
        """Dry run only. Never count a projection as a realized saving."""
        if (headroom_mode != "optimize" or (self._context is None and headroom_output_buffer_tokens is not None)
                or headroom_tool_profiles is not None or kwargs):
            raise ValueError("only local optimization simulation is supported")
        from headroom_analysis import CacheAligner, compute_prefix_hash
        from headroom_local import Tokenizer
        from headroom_parser import parse_messages

        # As in the reference's unpriced estimator path, the output reserve
        # changes the projected budget, not the message history or a bill.
        limit = 200_000
        if self._context is not None:
            limit = self.simulation_budget(model=model,
                                           headroom_output_buffer_tokens=headroom_output_buffer_tokens).model_limit
        result = super().compress(messages, model=model, model_limit=limit, verify_lossless=True)
        if messages and result.lossless is not True:
            raise RuntimeError("could not verify a local simulation")
        tokenizer = Tokenizer(EstimatingTokenCounter(), model)
        _, breakdown, waste = parse_messages(messages, tokenizer)
        before = tokenizer.count_messages(messages)
        after = tokenizer.count_messages(result.messages)
        return SimulationResult(
            tokens_before=before, tokens_after=after, tokens_saved=before - after,
            transforms=result.transforms_applied, estimated_savings="N/A per request",
            messages_optimized=result.messages, block_breakdown=breakdown,
            waste_signals=waste.to_dict(), stable_prefix_hash=compute_prefix_hash(result.messages),
            cache_alignment_score=CacheAligner().get_alignment_score(messages),
        )
