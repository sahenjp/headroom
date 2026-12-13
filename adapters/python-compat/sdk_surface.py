"""Emit a reproducible SDK inventory as JSON: python -I -B sdk_surface.py."""

from __future__ import annotations

import collections
import dataclasses
import hashlib
import inspect
import json
from pathlib import Path
import sys
import tempfile


def call_shape(fn):
    """Compare parameter names, binding and defaults, independent of annotations."""
    return [(p.name, p.kind, p.default) for p in inspect.signature(fn).parameters.values()]


def inventory():
    from headroom_reference import verify_runtime

    package_files = verify_runtime()
    import headroom
    import headroom_analysis as analysis
    import headroom_cache_dispatch as dispatch
    import headroom_cache_policy as policy
    import headroom_context as context
    import headroom_google_cache as google
    import headroom_hooks as hooks
    import headroom_parser as parser
    import headroom_pipeline as pipeline
    import headroom_local as standalone
    import headroom_relevance as ranking
    import headroom_rust_sdk as bridge
    import headroom_semantic_cache as semantic
    from headroom.client import ChatCompletions, Messages
    from headroom_reference import ReferenceSDK

    modules = (standalone, ranking, hooks, analysis, parser, policy, google, dispatch, context, semantic, pipeline)
    independent = {name: module for module in modules for name in module.__all__}
    entries = []
    for name in sorted(headroom.__all__):
        upstream = getattr(headroom, name)
        if upstream is None:
            raise RuntimeError("unavailable public symbol: " + name)
        entry = dict(name=name, status="unimplemented",
                     signature=str(inspect.signature(upstream)) if callable(upstream) else None,
                     fields=[f.name for f in dataclasses.fields(upstream)]
                     if dataclasses.is_dataclass(upstream) else [])
        if name in bridge.__all__ and getattr(bridge, name) is upstream:
            entry["status"] = "delegated"
        elif name == "CANONICAL_PIPELINE_STAGES":
            def stages(values):
                return [(stage.name, stage.value) for stage in values]
            if (hooks.CANONICAL_PIPELINE_STAGES is upstream
                    or stages(hooks.CANONICAL_PIPELINE_STAGES) != stages(upstream)):
                raise RuntimeError("pipeline stage order changed")
            entry.update(status="partial", adapter=hooks.__name__ + "." + name, stages=stages(upstream))
        elif name in independent:
            module = independent[name]
            binding = getattr(module, name)
            if binding is upstream or call_shape(binding) != call_shape(upstream):
                raise RuntimeError("independent SDK binding changed: " + name)
            if name in ("HeadroomMode", "PipelineStage"):
                if list(binding.__members__) != list(upstream.__members__) or list(binding) != list(upstream):
                    raise RuntimeError("independent SDK enum changed: " + name)
            if name == "CacheStrategy":
                if [(k.name, k.value) for k in binding] != [(k.name, k.value) for k in upstream]:
                    raise RuntimeError("cache strategies changed")
            if name == "create_scorer":
                # The public factory returns a local ABC, never an upstream
                # instance. Check resolved parameter types and both return types.
                from typing import get_type_hints
                ours, theirs = get_type_hints(binding), get_type_hints(upstream)
                if (ours.pop("return") is not ranking.RelevanceScorer
                        or theirs.pop("return") is not headroom.RelevanceScorer or ours != theirs):
                    raise RuntimeError("scorer factory types changed")
                entry["adapter_signature"] = str(inspect.signature(binding))
            elif str(inspect.signature(binding)) != entry["signature"]:
                raise RuntimeError("independent SDK signature changed: " + name)
            if entry["fields"] and [f.name for f in dataclasses.fields(binding)] != entry["fields"]:
                raise RuntimeError("independent SDK fields changed: " + name)
            # Independent public call shapes, not runtime type identity or
            # a guarantee of Rust or third-party provider equivalence.
            entry.update(status="partial", adapter=module.__name__ + "." + name, methods={})
            methods = {"TokenCounter": ("count_text", "count_message", "count_messages"),
                       "Tokenizer": ("count_text", "count_message", "count_messages", "available"),
                       "WasteSignals": ("total", "to_dict"),
                       "CompressionHooks": ("pre_compress", "compute_biases", "protect_messages",
                                            "post_compress", "on_pipeline_event"),
                       "PipelineExtensionManager": ("enabled", "add", "emit"),
                       "TransformResult": ("transforms_summary",),
                       "TransformPipeline": ("apply", "simulate"),
                       "HeadroomConfig": ("get_context_limit",),
                       "CacheOptimizerRegistry": ("get", "list_all", "list_providers", "is_registered"),
                       "CacheAligner": ("should_apply", "apply", "get_alignment_score"),
                       "SemanticCache": ("get", "put", "invalidate", "clear", "get_stats"),
                       "SemanticCacheLayer": ("process", "store_response", "get_stats"),
                       "RelevanceScorer": ("score", "score_batch", "is_available"),
                       "BM25Scorer": ("score", "score_batch", "is_available"),
                       "HybridScorer": ("score", "score_batch", "is_available", "has_embedding_support")}
            if name in ("BaseCacheOptimizer", "AnthropicCacheOptimizer", "OpenAICacheOptimizer",
                        "GoogleCacheOptimizer"):
                methods[name] = ("name", "provider", "strategy", "optimize", "estimate_savings", "get_metrics")
                if name == "AnthropicCacheOptimizer":
                    methods[name] += ("get_cache_write_cost_multiplier", "get_cache_read_cost_multiplier",
                                      "get_cache_ttl_seconds")
                if name == "GoogleCacheOptimizer":
                    methods[name] += ("analyze_cacheability", "register_cache", "get_reusable_cache", "get_cache_by_id",
                                      "extend_cache_ttl", "remove_cache", "cleanup_expired_caches", "list_caches",
                                      "get_statistics", "prepare_cache_creation", "build_request_with_cache",
                                      "export_cache_registry", "import_cache_registry")
            for method in methods.get(name, ()):
                ours, theirs = getattr(binding, method), getattr(upstream, method)
                if isinstance(theirs, property):
                    ours, theirs = ours.fget, theirs.fget
                if str(inspect.signature(ours)) != str(inspect.signature(theirs)):
                    raise RuntimeError("independent SDK method changed: " + method)
                entry["methods"][method] = str(inspect.signature(theirs))
        elif name in {"compress", "densify"}:
            local = getattr(bridge.RustSDK, name)
            if call_shape(local)[1:] != call_shape(upstream):
                raise RuntimeError("adapter call shape changed: " + name)
            entry.update(status="partial", adapter="RustSDK." + name,
                         adapter_signature=str(inspect.signature(local)))
            entry["reference_signature"] = str(inspect.signature(getattr(ReferenceSDK, name)))
        elif name == "HeadroomClient":
            methods = {"chat.completions.simulate": ChatCompletions.simulate,
                       "messages.simulate": Messages.simulate, "get_stats": upstream.get_stats,
                       "get_metrics": upstream.get_metrics, "get_summary": upstream.get_summary}
            entry.update(status="partial", adapter="RustSession", methods={})
            for method, target in methods.items():
                local = getattr(bridge.RustSession, method.rsplit(".", 1)[-1])
                if call_shape(local) != call_shape(target):
                    raise RuntimeError("adapter method changed: " + method)
                if method in ("get_metrics", "get_summary") and inspect.signature(local) != inspect.signature(target):
                    raise RuntimeError("snapshot method signature changed: " + method)
                entry["methods"][method] = str(inspect.signature(target))
        elif name == "SharedContext":
            context = ReferenceSDK().shared_context()
            entry.update(status="partial", adapter="ReferenceSDK.shared_context", methods={})
            for method in ("put", "get", "get_entry", "keys", "stats", "clear"):
                target = getattr(upstream, method)
                if call_shape(getattr(type(context), method)) != call_shape(target):
                    raise RuntimeError("reference method changed: " + method)
                entry["methods"][method] = str(inspect.signature(target))
        entries.append(entry)

    contract = [{k: e[k] for k in ("name", "signature", "fields")} for e in entries]
    signature_hash = hashlib.sha256(json.dumps(contract, sort_keys=True).encode()).hexdigest()
    if signature_hash != "d26d6ca7519d3e03cea375f784247ba52c2906ef76fb70d99f4e999df5e56e55":
        raise RuntimeError("pinned export names, call signatures or dataclass fields changed")
    totals = collections.Counter(e["status"] for e in entries)
    return dict(version="0.46.0", total=len(entries), matches=totals["native"],
                gaps=len(entries) - totals["native"], partial=totals["partial"],
                delegated=totals["delegated"], unimplemented=totals["unimplemented"],
                package_files=package_files, signature_sha256=signature_hash, exports=entries)


def main():
    adapter = str(Path(__file__).resolve().parent)
    sys.path.insert(0, adapter)
    from headroom_reference import isolate_worker

    with tempfile.TemporaryDirectory() as tmp:
        blocked = isolate_worker(tmp)
        report = inventory()
        text = json.dumps(report, sort_keys=True, separators=(",", ":"))
        if blocked or tmp in text or adapter in text or sys.prefix in text:
            raise RuntimeError("unexpected I/O or dynamic output")
        print(text)


if __name__ == "__main__":
    if len(sys.argv) != 1:
        raise SystemExit("usage: python -I -B sdk_surface.py")
    try:
        main()
    except Exception as exc:
        raise SystemExit(f"verify the pinned SDK installation and call shapes ({type(exc).__name__})") from None
