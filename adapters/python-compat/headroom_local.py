"""Standalone v0.46.0 SDK helpers, with an optional Rust counter over pipes.

Public interfaces: headroom/{tokenizer,providers/base,config}.py at af9f752c.
No headroom import, model lookup, provider selection or implicit subprocess.
"""

from __future__ import annotations

import json
from dataclasses import asdict, dataclass, fields
from threading import Lock
from typing import Any, BinaryIO, Protocol, runtime_checkable

__all__ = [
    "TokenCounter", "Tokenizer", "count_tokens_text", "count_tokens_messages",
    "WasteSignals", "RustEstimator",
]


@runtime_checkable
class TokenCounter(Protocol):
    def count_text(self, text: str) -> int: ...
    def count_message(self, message: dict[str, Any]) -> int: ...
    def count_messages(self, messages: list[dict[str, Any]]) -> int: ...


def count_tokens_text(text: str, token_counter: TokenCounter) -> int:
    return token_counter.count_text(text)


def count_tokens_messages(messages: list[dict[str, Any]], token_counter: TokenCounter) -> int:
    # Never sum per-message counts: the supplied counter owns the batch overhead.
    return token_counter.count_messages(messages)


class Tokenizer:
    """Keep a caller-supplied counter and an inert model label."""

    def __init__(self, token_counter: TokenCounter, model: str = ""):
        self.model = model
        self._counter = token_counter

    @property
    def available(self) -> bool:
        return self._counter is not None

    def count_text(self, text: str) -> int:
        return count_tokens_text(text, self._counter)

    def count_message(self, message: dict[str, Any]) -> int:
        return self._counter.count_message(message)

    def count_messages(self, messages: list[dict[str, Any]]) -> int:
        return count_tokens_messages(messages, self._counter)


@dataclass
class WasteSignals:
    json_bloat_tokens: int = 0
    html_noise_tokens: int = 0
    base64_tokens: int = 0
    whitespace_tokens: int = 0
    dynamic_date_tokens: int = 0
    repetition_tokens: int = 0
    reread_tokens: int = 0
    reread_compressed_tokens: int = 0

    def total(self) -> int:
        # A compressed re-read is already included in the re-read count.
        return sum(getattr(self, key.name) for key in fields(WasteSignals)
                   if key.name != "reread_compressed_tokens")

    def to_dict(self) -> dict[str, int]:
        return {key.name.removesuffix("_tokens"): getattr(self, key.name)
                for key in fields(WasteSignals)}


class RustEstimator:
    """Use a dedicated, trusted sdk_046 process. The caller owns both pipes."""

    def __init__(self, *, stdin: BinaryIO, stdout: BinaryIO):
        self._in = stdin
        self._out = stdout
        self._lock = Lock()
        self._failed = False

    def _request(self, op, **arguments):
        line = json.dumps({"op": op, **arguments}, ensure_ascii=False, allow_nan=False,
                          separators=(",", ":")).encode() + b"\n"
        if len(line) > 2 * 1024 * 1024:
            raise ValueError("request exceeds 2 MiB")
        with self._lock:
            if self._failed:
                raise RuntimeError("unusable Rust SDK pipes")
            # After an interrupted or invalid exchange never read a stale result.
            self._failed = True
            if self._in.write(line) != len(line):
                raise OSError("incomplete Rust SDK request")
            self._in.flush()
            raw = self._out.readline(4097)
            if len(raw) > 4096 or not raw.endswith(b"\n"):
                raise RuntimeError("incomplete Rust SDK response")
            response = json.loads(raw)
            if response == {"error": "invalid request"}:
                self._failed = False
                raise ValueError("Rust SDK rejected request")
            if not isinstance(response, dict) or list(response) != ["ok"]:
                raise RuntimeError("invalid Rust SDK response")
            value = response["ok"]
            if op == "waste":
                if (not isinstance(value, dict) or set(value) != {"total", "values"}
                        or type(value["total"]) is not int or not isinstance(value["values"], dict)
                        or value["values"].keys() != WasteSignals().to_dict().keys()
                        or any(type(x) is not int for x in value["values"].values())):
                    raise RuntimeError("invalid Rust SDK waste data")
            elif type(value) is not int or value < 0:
                raise RuntimeError("invalid Rust SDK count")
            self._failed = False
            return value

    def count_text(self, text: str) -> int:
        return self._request("text", text=text)

    def count_message(self, message: dict[str, Any]) -> int:
        return self._request("message", message=message)

    def count_messages(self, messages: list[dict[str, Any]]) -> int:
        return self._request("messages", messages=messages)

    def waste(self, signals: WasteSignals) -> dict:
        """Native arithmetic, signed 64-bit fields, widened total."""
        return self._request("waste", signals=asdict(signals))
