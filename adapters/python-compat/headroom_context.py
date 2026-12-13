"""Per-client, offline context projection for the v0.46.0 SDK.

Adapted from headroom/{config,client,rollout}.py, © 2025 Headroom
Contributors, Apache-2.0. No SDK, transport, storage, discovery or model
loading. Only explicit limits and the stable, empty-environment policy.
"""

from __future__ import annotations

from dataclasses import InitVar, dataclass, field
from hashlib import sha256
import json
from typing import Any

from headroom_analysis import CacheAlignerConfig, HeadroomMode
from headroom_cache_dispatch import CacheOptimizerConfig
from headroom_relevance import RelevanceScorerConfig

__all__ = ["HeadroomConfig", "SmartCrusherConfig"]


@dataclass
class AnchorConfig:
    anchor_budget_pct: float = 0.25
    min_anchor_slots: int = 3
    max_anchor_slots: int = 12
    default_front_weight: float = 0.5
    default_back_weight: float = 0.4
    default_middle_weight: float = 0.1
    search_front_weight: float = 0.75
    search_back_weight: float = 0.15
    logs_front_weight: float = 0.15
    logs_back_weight: float = 0.75
    recency_keywords: tuple[str, ...] = ("latest", "recent", "last", "newest", "current", "now")
    historical_keywords: tuple[str, ...] = ("first", "oldest", "earliest", "original", "initial", "beginning")
    use_information_density: bool = True
    candidate_multiplier: int = 3
    dedup_identical_items: bool = True


@dataclass
class SmartCrusherConfig:
    enabled: bool = True
    min_items_to_analyze: int = 5
    min_tokens_to_crush: int = 200
    variance_threshold: float = 2.0
    uniqueness_threshold: float = 0.1
    similarity_threshold: float = 0.8
    max_items_after_crush: int = 15
    preserve_change_points: bool = True
    factor_out_constants: bool = False
    include_summaries: bool = False
    use_feedback_hints: bool = True
    toin_confidence_threshold: float = 0.3
    relevance: RelevanceScorerConfig = field(default_factory=RelevanceScorerConfig)
    anchor: AnchorConfig = field(default_factory=AnchorConfig)
    dedup_identical_items: bool = True
    first_fraction: float = 0.3
    last_fraction: float = 0.15
    lossless_min_savings_ratio: float = 0.15
    lossless_only: bool = False
    compaction_core_field_fraction: float = 0.8
    compaction_heterogeneous_core_ratio: float = 0.6
    compaction_max_flatten_inner_keys: int = 6
    compaction_min_buckets: int = 2
    compaction_max_buckets: int = 8


@dataclass
class CCRConfig:
    enabled: bool = True
    store_max_entries: int = 1000
    store_ttl_seconds: int = 1800
    inject_retrieval_marker: bool = True
    feedback_enabled: bool = True
    min_items_to_cache: int = 20
    inject_tool: bool = True
    inject_system_instructions: bool = False
    marker_template: str = ("\n[{original_count} items compressed to {compressed_count}.{summary}"
                            " Retrieve more: hash={hash}. Expires in {ttl_minutes}m.]")


@dataclass
class PrefixFreezeConfig:
    enabled: bool = True
    min_cached_tokens: int = 1024
    session_ttl_seconds: int = 600
    force_compress_threshold: float = 0.5


# The only implicit rollout request in HeadroomConfig is for interceptors.
# A typed request alone must not enable that canary feature on stable.
_FEATURES = (
    ("bedrock_openai_prompt_caching", "stable", ()),
    ("proxy_output_shaper", "stable", ("HEADROOM_OUTPUT_SHAPER",)),
    ("read_maturation", "beta", ("HEADROOM_READ_MATURATION",)),
    ("tool_result_interceptors", "canary", ("HEADROOM_INTERCEPT_ENABLED",)),
)


def _digest(value):
    return "sha256:" + sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


@dataclass(frozen=True)
class RolloutSnapshot:
    """Stable-only view. No feature activation or ambient environment reads."""

    intercept_requested: bool = False

    def __post_init__(self):
        if type(self.intercept_requested) is not bool:
            raise TypeError("expected a boolean interceptor flag")

    def _decision(self, feature):
        if type(feature) is not str:
            raise TypeError("expected a feature name")
        for name, channel, _ in _FEATURES:
            if feature.strip().lower().replace("-", "_") == name:
                requested = self.intercept_requested and name == "tool_result_interceptors"
                return dict(name=name, available_in=channel, default_enabled_in=None,
                            requested=requested, disabled=False, enabled=False,
                            decision="blocked_by_channel" if requested else "not_requested")
        raise KeyError(feature)

    def is_enabled(self, feature: str, **_: object) -> bool:
        return self._decision(feature)["enabled"]

    def is_available(self, feature: str) -> bool:
        return self._decision(feature)["available_in"] == "stable"

    def to_dict(self) -> dict[str, object]:
        registry = [dict(name=n, available_in=c, default_enabled_in=None, legacy_env=list(aliases))
                    for n, c, aliases in _FEATURES]
        view = dict(schema_version=1, policy_version="1", channel="stable", unsafe_override=False,
                    registry_digest=_digest(registry), features=[self._decision(n) for n, _, _ in _FEATURES])
        return dict(view, snapshot_digest=_digest(view), qualification_eligible=True)


@dataclass
class HeadroomConfig:
    """Configuration data only. URLs and discovery flags never perform I/O."""

    store_url: str | None = None
    default_mode: HeadroomMode = HeadroomMode.AUDIT
    model_context_limits: dict[str, int] = field(default_factory=dict)
    smart_crusher: SmartCrusherConfig = field(default_factory=SmartCrusherConfig)
    cache_aligner: CacheAlignerConfig = field(default_factory=CacheAlignerConfig)
    cache_optimizer: CacheOptimizerConfig = field(default_factory=CacheOptimizerConfig)
    ccr: CCRConfig = field(default_factory=CCRConfig)
    prefix_freeze: PrefixFreezeConfig = field(default_factory=PrefixFreezeConfig)
    output_buffer_tokens: int = 4000
    content_router_enabled: InitVar[bool | None] = None
    intercept_tool_results: bool = False
    rollout: RolloutSnapshot | None = None
    generate_diff_artifact: bool = False
    pipeline_extensions: list[Any] = field(default_factory=list)
    discover_pipeline_extensions: bool = True
    omlx_target_api_url: str | None = None

    def __post_init__(self, content_router_enabled: bool | None = None) -> None:
        if self.rollout is None:
            self.rollout = RolloutSnapshot(self.intercept_tool_results)
        elif type(self.rollout) is not RolloutSnapshot:
            raise TypeError("expected a local stable rollout")

    def get_context_limit(self, model: str) -> int | None:
        return _lookup(model, _limits(self.model_context_limits, positive=False))


def _limits(values, *, positive=True):
    if type(values) is not dict or len(values) > 4096:
        raise ValueError("expected a plain mapping of at most 4096 model limits")
    snapshot = values.copy()
    for name, limit in snapshot.items():
        if type(name) is not str or len(name) > 256 or type(limit) is not int or (positive and limit <= 0):
            raise ValueError("expected short model prefixes and positive limits")
    return snapshot


def _lookup(model, limits):
    if type(model) is not str or len(model) > 256:
        raise ValueError("expected a short model name")
    if model in limits:
        return limits[model]
    key = max((k for k in limits if model.startswith(k)), default=None, key=len)
    return limits[key] if key is not None else None


@dataclass(frozen=True)
class ContextBudget:
    """A dry-run input projection, never a truncation or model invocation."""

    model: str
    model_limit: int
    output_buffer: int

    def remaining(self, input_tokens: int) -> int:
        """Signed balance; a negative result never silently discards input."""
        if type(input_tokens) is not int or input_tokens < 0:
            raise ValueError("expected a nonnegative input count")
        return self.model_limit - self.output_buffer - input_tokens


@dataclass(frozen=True, init=False)
class ClientContext:
    """A private snapshot of the mode, transform flags and budget inputs only."""

    mode: HeadroomMode
    smart_crusher_enabled: bool
    cache_aligner_enabled: bool
    output_buffer_tokens: int
    _limits: tuple[tuple[str, int], ...] = field(repr=False)

    def __init__(self, *, config: HeadroomConfig | None = None, default_mode: str = "audit",
                 model_context_limits: dict[str, int] | None = None):
        if type(default_mode) not in (str, HeadroomMode):
            raise TypeError("expected a mode name")
        # The SDK validates the constructor argument even when config wins.
        default = HeadroomMode(default_mode)
        if config is not None and type(config) is not HeadroomConfig:
            raise TypeError("expected a local HeadroomConfig")
        cfg = config if config is not None else HeadroomConfig(default_mode=default)
        if (type(cfg.default_mode) is not HeadroomMode or type(cfg.smart_crusher) is not SmartCrusherConfig
                or type(cfg.cache_aligner) is not CacheAlignerConfig
                or type(cfg.smart_crusher.enabled) is not bool or type(cfg.cache_aligner.enabled) is not bool
                or type(cfg.output_buffer_tokens) is not int or cfg.output_buffer_tokens < 0
                or type(cfg.pipeline_extensions) is not list or cfg.pipeline_extensions):
            raise ValueError("expected local settings without extensions")
        # Never merge overrides into a shared config or hold its mutable state.
        settings = _limits(cfg.model_context_limits)
        if model_context_limits is not None:
            settings.update(_limits(model_context_limits))
        object.__setattr__(self, "_limits", tuple(_limits(settings).items()))
        object.__setattr__(self, "mode", cfg.default_mode)
        object.__setattr__(self, "output_buffer_tokens", cfg.output_buffer_tokens)
        object.__setattr__(self, "smart_crusher_enabled", cfg.smart_crusher.enabled)
        object.__setattr__(self, "cache_aligner_enabled", cfg.cache_aligner.enabled)

    def resolve(self, model: str, *, provider_limit: int | None = None,
                headroom_output_buffer_tokens: int | None = None) -> ContextBudget:
        """Resolve explicit limits first, then the caller's offline provider fallback."""
        limit = _lookup(model, dict(self._limits))
        if limit is None:
            if type(provider_limit) is not int or provider_limit <= 0:
                raise ValueError("expected a positive offline provider_limit for an unknown model")
            limit = provider_limit
        buffer = headroom_output_buffer_tokens
        if buffer is not None and (type(buffer) is not int or buffer < 0):
            raise ValueError("expected a nonnegative request buffer")
        # v0.46 treats a per-request zero as 'use the configured buffer'.
        return ContextBudget(model, limit, buffer or self.output_buffer_tokens)
