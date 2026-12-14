"""Local v0.46.0 SDK namespace. Python 3.11+, no headroom-ai dependency.

Keep this directory together. For example::

    from headroom_native import CompressConfig, expand_compacted
    cfg = CompressConfig(mode="agent")
    rows = expand_compacted("[1]{n:int}\\n7\\n")
    assert rows == [{"n": 7}]

These are separate local types, not aliases for classes from the installed
SDK. Pass fields explicitly when crossing that boundary. The original
headroom_rust_sdk identity bridge, Linux CLI codec and their requirements
are unchanged. Existing local helpers retain their documented restrictions
(e.g. cache previews, no embedding inference or provider client).

Interfaces adapted from headroom/{compress,config,exceptions,providers/base,
memory/config,memory/models}.py at af9f752c. Local implementation with no
model lookup, file-backed memory, provider calls or telemetry.
© 2025 Headroom Contributors, Apache-2.0.
"""

from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any

from headroom_analysis import (
    CacheAligner, CacheAlignerConfig, CachePrefixMetrics, DiffArtifact, HeadroomMode,
    MessageDecision, RequestMetrics, TransformDiff, TransformResult,
)
from headroom_cache_dispatch import CacheOptimizerConfig, CacheOptimizerRegistry
from headroom_cache_policy import (
    AnthropicCacheOptimizer, BaseCacheOptimizer, CacheConfig, CacheMetrics,
    CacheResult, CacheStrategy, OpenAICacheOptimizer, OptimizationContext,
)
from headroom_context import HeadroomConfig, SmartCrusherConfig
from headroom_decoder import expand_compacted, is_compacted
from headroom_google_cache import GoogleCacheOptimizer
from headroom_hooks import (
    CANONICAL_PIPELINE_STAGES, CompressContext, CompressEvent, CompressionHooks,
    PipelineEvent, PipelineExtensionManager, PipelineStage,
)
from headroom_local import (
    TokenCounter, Tokenizer, WasteSignals, count_tokens_messages, count_tokens_text,
)
from headroom_parser import Block
from headroom_pipeline import TransformPipeline
from headroom_relevance import (
    BM25Scorer, HybridScorer, RelevanceScore, RelevanceScorer, RelevanceScorerConfig,
    create_scorer, _MODEL_LABEL,
)
from headroom_semantic_cache import SemanticCache, SemanticCacheLayer

__all__ = [
    "Provider", "TokenCounter", "HeadroomError", "ConfigurationError", "ProviderError",
    "StorageError", "CompressionError", "TokenizationError", "CacheError",
    "ValidationError", "TransformError", "HeadroomConfig", "HeadroomMode",
    "SmartCrusherConfig", "CacheAlignerConfig", "CacheOptimizerConfig",
    "RelevanceScorerConfig", "Block", "CachePrefixMetrics", "DiffArtifact",
    "RequestMetrics", "SimulationResult", "MessageDecision", "TransformDiff",
    "TransformResult", "WasteSignals", "CacheAligner", "TransformPipeline",
    "BaseCacheOptimizer", "CacheConfig", "CacheMetrics", "CacheResult", "CacheStrategy",
    "OptimizationContext", "CacheOptimizerRegistry", "AnthropicCacheOptimizer",
    "OpenAICacheOptimizer", "GoogleCacheOptimizer", "SemanticCache", "SemanticCacheLayer",
    "RelevanceScore", "RelevanceScorer", "BM25Scorer", "HybridScorer", "create_scorer",
    "Tokenizer", "count_tokens_text", "count_tokens_messages", "ScopeLevel",
    "MemoryConfig", "EmbedderBackend", "CompressConfig", "CompressResult",
    "expand_compacted", "is_compacted", "CompressionHooks", "CompressContext",
    "CompressEvent", "PipelineStage", "PipelineEvent", "PipelineExtensionManager",
    "CANONICAL_PIPELINE_STAGES",
]


@dataclass
class CompressConfig:
    """Local compression options; constructing a config never launches a model."""

    compress_user_messages: bool = False
    compress_system_messages: bool = True
    protect_recent: int = 4
    protect_analysis_context: bool = True
    frozen_message_count: int = 0
    target_ratio: float | None = None
    min_tokens_to_compress: int = 250
    kompress_model: str | None = None
    savings_profile: str | None = None
    diagnostics: bool = False
    mode: str | None = None
    verify_lossless: bool = False


@dataclass
class CompressResult:
    messages: list[dict[str, Any]]
    tokens_before: int = 0
    tokens_after: int = 0
    tokens_saved: int = 0
    compression_ratio: float = 0.0
    transforms_applied: list[str] = field(default_factory=list)
    diagnostics: list[MessageDecision] | None = None
    lossless: bool | None = None
    reverted_messages: int = 0


@dataclass
class SimulationResult:
    tokens_before: int
    tokens_after: int
    tokens_saved: int
    transforms: list[str]
    estimated_savings: str
    messages_optimized: list[dict[str, Any]]
    block_breakdown: dict[str, int]
    waste_signals: dict[str, int]
    stable_prefix_hash: str
    cache_alignment_score: float


class HeadroomError(Exception):
    """Use non-sensitive details: these values are part of the exception string."""

    def __init__(self, message: str, details: dict[str, Any] | None = None):
        super().__init__(message)
        self.message = message
        self.details = details or {}

    def __str__(self) -> str:
        if not self.details:
            return self.message
        pairs = ", ".join(f"{name}={value}" for name, value in self.details.items())
        return f"{self.message} ({pairs})"


class ConfigurationError(HeadroomError):
    """Invalid configuration."""


class ProviderError(HeadroomError):
    """Provider-specific failure."""


class StorageError(HeadroomError):
    """Storage operation failed."""


class CompressionError(HeadroomError):
    """The content could not be compressed."""


class TokenizationError(HeadroomError):
    """The token counter could not process the input."""


class CacheError(HeadroomError):
    """Cache operation failed."""


class ValidationError(HeadroomError):
    """Setup validation failed."""


class TransformError(HeadroomError):
    """Transform application failed."""


class Provider(ABC):
    """Offline contract for explicit provider implementations, not a client."""

    @property
    @abstractmethod
    def name(self) -> str: ...

    @abstractmethod
    def get_token_counter(self, model: str) -> TokenCounter: ...

    @abstractmethod
    def get_context_limit(self, model: str) -> int: ...

    @abstractmethod
    def supports_model(self, model: str) -> bool: ...

    def estimate_cost(self, input_tokens: int, output_tokens: int, model: str,
                      cached_tokens: int = 0) -> float | None:
        return None

    def get_output_buffer(self, model: str, default: int = 4000) -> int:
        return default


class ScopeLevel(Enum):
    USER = "user"
    SESSION = "session"
    AGENT = "agent"
    TURN = "turn"


class StoreBackend(Enum):
    SQLITE = "sqlite"
    EXTERNAL = "external"


class VectorBackend(Enum):
    AUTO = "auto"
    SQLITE_VEC = "sqlite_vec"
    HNSW = "hnsw"
    EXTERNAL = "external"


class TextBackend(Enum):
    FTS5 = "fts5"
    EXTERNAL = "external"


class EmbedderBackend(Enum):
    LOCAL = "local"
    ONNX = "onnx"
    OPENAI = "openai"
    OLLAMA = "ollama"


@dataclass
class MemoryConfig:
    """Inert settings only: no embedding access, file creation or service discovery."""

    store_backend: StoreBackend = StoreBackend.SQLITE
    store_backend_name: str | None = None
    db_path: Path = field(default_factory=lambda: Path("headroom_memory.db"))
    vector_backend: VectorBackend = VectorBackend.AUTO
    vector_backend_name: str | None = None
    vector_dimension: int = 384
    vector_db_path: Path | None = None
    vector_cache_size_kb: int = 8192
    hnsw_ef_construction: int = 200
    hnsw_m: int = 16
    hnsw_ef_search: int = 50
    hnsw_max_entries: int | None = None
    text_backend: TextBackend = TextBackend.FTS5
    text_backend_name: str | None = None
    embedder_backend: EmbedderBackend = EmbedderBackend.LOCAL
    embedder_model: str = field(default_factory=lambda: _MODEL_LABEL)
    openai_api_key: str | None = field(default=None, repr=False)
    ollama_base_url: str = "http://localhost:11434"
    cache_enabled: bool = True
    cache_max_size: int = 1000
    auto_bubble: bool = True
    bubble_threshold: float = 0.7

    def __post_init__(self) -> None:
        for option in ("vector_dimension", "hnsw_ef_construction", "hnsw_m", "hnsw_ef_search", "cache_max_size"):
            value = getattr(self, option)
            if value < 1:
                raise ValueError(f"{option} must be positive, got {value}")
        if self.embedder_backend is EmbedderBackend.OPENAI and not self.openai_api_key:
            raise ValueError("openai_api_key is required when using OpenAI embedder backend")
        if isinstance(self.db_path, str):
            self.db_path = Path(self.db_path)
