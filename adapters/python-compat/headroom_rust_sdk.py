"""Opt-in v0.46.0 result API. Rust generates candidates; Python checks them.

This module neither replaces nor patches headroom. Install the pinned SDK in
an isolated environment and set HEADROOM_OFFLINE=1 before importing it.
"""

from __future__ import annotations

import os
from dataclasses import replace
from importlib.metadata import version

from headroom_rust_compat import RustCompressor, _decode, _edits

if os.environ.get("HEADROOM_OFFLINE") != "1" or version("headroom-ai") != "0.46.0":
    raise RuntimeError("use an offline environment with headroom-ai==0.46.0 and HEADROOM_OFFLINE=1")

from headroom import CompressConfig, CompressResult, MessageDecision, expand_compacted, is_compacted
from headroom.tokenizers.estimator import EstimatingTokenCounter
from headroom.transforms.compaction_codec import contains_removal_marker, factor_values, same_json

__all__ = ["RustSDK", "CompressConfig", "CompressResult", "MessageDecision",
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

    def __init__(self, *, port: int):
        self._client = RustCompressor(port=port)

    def densify(self, messages, model=_MODEL, model_limit=200000, **kwargs) -> CompressResult:
        kwargs["mode"] = "agent"
        return self.compress(messages, model=model, model_limit=model_limit, **kwargs)

    def compress(self, messages, model=_MODEL, model_limit=200000, optimize=True,
                 hooks=None, config=None, **kwargs) -> CompressResult:
        if not messages or not optimize:
            return CompressResult(messages=messages)
        if hooks is not None:
            raise ValueError("custom hooks are not run by the Rust SDK bridge")
        if type(model_limit) is not int or model_limit <= 0:
            raise ValueError("expected a positive model_limit")
        cfg = _check_config(config, kwargs)
        result = self._client._request(messages, model)
        if result is None:
            return CompressResult(messages=messages)

        # Never resolve an online tokenizer by model name. Recount the actual
        # output, since factoring, protected prefixes or reverts can change it.
        counter = EstimatingTokenCounter()
        diagnostics = [] if cfg.diagnostics or os.environ.get("HEADROOM_DIAGNOSTICS") == "1" else None
        output, transforms = [], []
        reverted = 0
        for i, (old, new) in enumerate(zip(messages, result["messages"], strict=True)):
            if i < cfg.frozen_message_count:
                chosen, action = old, "protected:frozen_prefix"
            elif i >= len(messages) - max(4, cfg.protect_recent):
                chosen, action = old, "protected:recent"
            else:
                chosen, action = _verify_message(old, new, cfg, counter)
            output.append(chosen)
            if chosen is not old:
                transforms.append("smart_crusher:compaction")
            if action == "reverted:unverified":
                reverted += 1
            if diagnostics is not None:
                diagnostics.append(MessageDecision(
                    message_index=i, role=old.get("role", ""),
                    tokens_before=counter.count_message(old),
                    tokens_after=counter.count_message(chosen), action=action,
                ))

        before, after = counter.count_messages(messages), counter.count_messages(output)
        lossless = None
        if cfg.mode == "agent" or cfg.verify_lossless:
            lossless = not any(contains_removal_marker(str(m.get("content", ""))) for m in output)
        return CompressResult(
            messages=output if transforms else messages,
            tokens_before=before, tokens_after=after, tokens_saved=before - after,
            compression_ratio=(before - after) / before if before else 0.0,
            transforms_applied=transforms, diagnostics=diagnostics, lossless=lossless,
            reverted_messages=reverted,
        )
