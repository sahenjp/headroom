"""Offline compression hooks and canonical pipeline events (Python only).

Contracts adapted from Headroom v0.46.0 headroom/{hooks,pipeline}.py,
© 2025 Headroom Contributors, Apache-2.0. No SDK, entry-point discovery,
telemetry, or environment-selected code. Pass trusted extensions explicitly.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from enum import Enum
from typing import Any

__all__ = [
    "CompressContext", "CompressEvent", "CompressionHooks", "PipelineStage",
    "CANONICAL_PIPELINE_STAGES", "PipelineEvent", "PipelineExtensionManager",
]


class PipelineStage(str, Enum):
    SETUP = "setup"
    PRE_START = "pre_start"
    POST_START = "post_start"
    INPUT_RECEIVED = "input_received"
    INPUT_CACHED = "input_cached"
    INPUT_ROUTED = "input_routed"
    INPUT_COMPRESSED = "input_compressed"
    INPUT_REMEMBERED = "input_remembered"
    PRE_SEND = "pre_send"
    POST_SEND = "post_send"
    RESPONSE_RECEIVED = "response_received"
    OUTCOME_OBSERVED = "outcome_observed"


CANONICAL_PIPELINE_STAGES: tuple[PipelineStage, ...] = tuple(PipelineStage)


class _Labels(dict):
    """Read-only attribution, retaining the SDK's JSON and copy semantics."""

    __slots__ = ()

    def _deny(self, *args, **kwargs):
        raise TypeError("attribution labels are read-only")

    __setitem__ = __delitem__ = __ior__ = _deny
    clear = pop = popitem = setdefault = update = _deny

    def __hash__(self):
        return hash(frozenset(self.items()))

    def __reduce__(self):
        return type(self), (dict(self),)

    def __copy__(self):
        return self

    def __deepcopy__(self, memo):
        return self


@dataclass(frozen=True)
class OutcomeSnapshot:
    """A measurement, never a request override. Unknown thinking is not zero."""

    request_id: str = ""
    provider: str = ""
    model: str = ""
    output_tokens: int = 0
    thinking_tokens: int | None = None
    thinking_inferred: bool = False
    stop_reason: str | None = None
    input_tokens: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    turn_index: int = 0
    transforms_applied: tuple[str, ...] = ()
    tokens_saved: int = 0
    novel_tokens_saved: int = 0
    attribution: Mapping[str, str] = field(default_factory=dict)
    conversation_key: str | None = None
    original_tokens: int = 0
    output_tokens_saved: int = 0

    def __post_init__(self):
        object.__setattr__(self, "attribution", _Labels(self.attribution or {}))

    @property
    def truncated(self) -> bool:
        return self.stop_reason in {"max_tokens", "length"}

    @property
    def visible_output_tokens(self) -> int | None:
        if self.thinking_tokens is not None:
            return max(self.output_tokens - self.thinking_tokens, 0)
        return None


@dataclass
class PipelineEvent:
    stage: PipelineStage
    operation: str
    request_id: str = ""
    provider: str = ""
    model: str = ""
    messages: list[dict[str, Any]] | None = None
    tools: list[dict[str, Any]] | None = None
    headers: dict[str, str] | None = None
    response: Any = None
    outcome: OutcomeSnapshot | None = None
    metadata: dict[str, Any] = field(default_factory=dict)


class PipelineExtensionManager:
    """Dispatch explicit local extensions in order. Discovery stays disabled."""

    def __init__(self, *, hooks: Any = None, extensions: list[Any] | None = None,
                 discover: bool = True) -> None:
        # Accept the public default without silently loading installed code.
        self._extensions = list(extensions or ())
        if callable(getattr(hooks, "on_pipeline_event", None)):
            self._extensions.insert(0, hooks)

    @property
    def enabled(self) -> bool:
        return bool(self._extensions)

    def add(self, extension: Any) -> None:
        if not any(item is extension for item in self._extensions):
            self._extensions.append(extension)

    def emit(
        self, stage: PipelineStage, *, operation: str, request_id: str = "",
        provider: str = "", model: str = "", messages: list[dict[str, Any]] | None = None,
        tools: list[dict[str, Any]] | None = None, headers: dict[str, str] | None = None,
        response: Any = None, outcome: OutcomeSnapshot | None = None,
        metadata: dict[str, Any] | None = None,
    ) -> PipelineEvent:
        event = PipelineEvent(stage, operation, request_id, provider, model, messages,
                              tools, headers, response, outcome, metadata or {})
        for extension in self._extensions:
            fn = getattr(extension, "on_pipeline_event", None)
            if callable(fn):
                try:
                    replacement = fn(event)
                except Exception:
                    # Isolate observer failures without logging prompt material.
                    continue
                if isinstance(replacement, PipelineEvent):
                    event = replacement
        return event


@dataclass
class CompressContext:
    model: str = ""
    user_query: str = ""
    turn_number: int = 0
    tool_calls: list[str] = field(default_factory=list)
    provider: str = ""


@dataclass
class CompressEvent:
    tokens_before: int = 0
    tokens_after: int = 0
    tokens_saved: int = 0
    compression_ratio: float = 0.0
    transforms_applied: list[str] = field(default_factory=list)
    ccr_hashes: list[str] = field(default_factory=list)
    model: str = ""
    user_query: str = ""
    provider: str = ""


class CompressionHooks:
    """Override individual methods. All defaults are inert."""

    def pre_compress(self, messages: list[dict[str, Any]], ctx: CompressContext) -> list[dict[str, Any]]:
        return messages

    def compute_biases(self, messages: list[dict[str, Any]], ctx: CompressContext) -> dict[int, float]:
        return {}

    def protect_messages(self, messages: list[dict[str, Any]], ctx: CompressContext) -> set[int]:
        return set()

    def post_compress(self, event: CompressEvent) -> None:
        pass

    def on_pipeline_event(self, event: PipelineEvent) -> PipelineEvent | None:
        return None


def collect_protected(hooks: Any, messages: list[dict[str, Any]], ctx: CompressContext) -> set[int] | None:
    """Legacy hooks may not define a veto. Accept lists and integer-like indices."""
    protect = getattr(hooks, "protect_messages", None)
    indices = None if protect is None else protect(messages, ctx)
    return None if indices is None else {int(index) for index in indices}


def summarize_routing_markers(transforms_applied: list[str]) -> list[str]:
    return [label for label in transforms_applied if label.startswith("router:")]
