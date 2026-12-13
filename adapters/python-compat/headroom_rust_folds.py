"""Opt-in, byte-checked Rust tool-text folds and offline recovery for v0.46.0."""

from __future__ import annotations

import hashlib
import os
from dataclasses import dataclass, field
from importlib.metadata import version

from headroom_rust_compat import RustCompressor, _LIMIT, _decode, _encode

if os.environ.get("HEADROOM_OFFLINE") != "1" or version("headroom-ai") != "0.46.0":
    raise RuntimeError("use headroom-ai==0.46.0 and HEADROOM_OFFLINE=1")

from headroom import CompressionError, is_compacted
from headroom.transforms import lossless_compaction as codec
from headroom.transforms.compaction_codec import contains_removal_marker


def _inverse(wire, tag, variant, limit):
    if not 0 < limit <= _LIMIT or len(wire) > _LIMIT or wire.count("\n") > 131072:
        raise ValueError("fold outside recovery limits")
    if tag == "line_runs":
        return codec.expand_runs(wire, max_chars=limit)
    if tag == "config_blocks":
        # Match the Rust budget for the intermediate: two blank lines
        # can grow into a 24-character marker before the stanza fold.
        collapsed = codec.unfold_repeated_blocks(wire, max_chars=min(limit * 12, _LIMIT))
        return codec.expand_runs(collapsed, max_chars=limit)
    if tag == "path_heading":
        return codec.path_unheading(wire, max_chars=limit, backslash=variant)
    if tag in ("search_heading", "search_dir_heading"):
        # These two upstream decoders have no budget argument. Each output
        # line gains at most one header and a colon. Cap this *before* decoding.
        lines = wire.split("\n")
        extra = len(lines) * (1 + max(len(line.encode()) for line in lines))
        if len(wire.encode()) + extra > _LIMIT:
            raise ValueError("search fold has an oversized expansion bound")
        if tag == "search_heading":
            return codec.search_unheading(wire, clocks=variant)
        return codec.search_dir_unheading(wire, backslash=variant)
    raise ValueError("unsupported fold")


class _TextClient(RustCompressor):
    @staticmethod
    def _verify(messages, edits, result):
        steps = []
        for (path, old, new), tag in zip(edits, result["transforms"], strict=True):
            if (path[0] >= len(messages) - 4 or contains_removal_marker(old)
                    or contains_removal_marker(new) or is_compacted(old) or is_compacted(new)):
                return None
            # The Rust wire identifies the strategy but not its slash/clock
            # convention. Accept only a variant that proves the exact inverse.
            for variant in (False, True):
                try:
                    restored = _inverse(new, tag, variant, len(old))
                except (CompressionError, ValueError, OverflowError):
                    continue
                if restored == old:
                    steps.append((path, tag, variant, len(old)))
                    break
            else:
                return None
        return {**result, "steps": tuple(steps)} if steps else None


@dataclass(frozen=True)
class FoldedHistory:
    """Keep this receipt to recover the original history without a server call."""

    messages: list = field(repr=False)
    transforms_applied: tuple[str, ...]
    tokens_before: int
    tokens_after: int
    tokens_saved: int
    _steps: tuple = field(repr=False)
    _wire_hash: bytes = field(repr=False)
    _source_hash: bytes = field(repr=False)

    def recover(self):
        raw = _encode(self.messages)
        if len(raw) > _LIMIT or hashlib.sha256(raw).digest() != self._wire_hash:
            raise ValueError("folded history changed")
        restored = _decode(raw)
        for path, tag, variant, limit in self._steps:
            parent = restored
            for key in path[:-1]:
                parent = parent[key]
            parent[path[-1]] = _inverse(parent[path[-1]], tag, variant, limit)
        if hashlib.sha256(_encode(restored)).digest() != self._source_hash:
            raise ValueError("could not recover the original history")
        return restored


def fold_text(messages, *, port: int, model="") -> FoldedHistory | None:
    """Return a verified text-only receipt, or None to keep the original."""
    result = _TextClient(port=port).compress(messages, model)
    if result is None:
        return None
    return FoldedHistory(
        result["messages"], tuple(result["transforms"]),
        result["tokens_before"], result["tokens_after"], result["tokens_saved"], result["steps"],
        hashlib.sha256(_encode(result["messages"])).digest(), hashlib.sha256(_encode(messages)).digest(),
    )
