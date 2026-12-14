# Local Python adapters

The base bridge uses only the Python 3.11+ standard library. The optional
SDK adapter below also requires `headroom-ai==0.46.0`. Neither replaces
`headroom` or its CLI. The bridge sends only `messages`,
`model` and `mode: lossless` to a trusted Rust listener's
`POST /v1/compress`. Do not point it at an untrusted local process.
Messages can contain private tool output. No cloud fallback or provider
credentials are supported. There is no implicit service startup.

## Use

Put `headroom_rust_compat.py` alongside the Python application. Choose
the port of the local proxy you already control. For a standalone
compression-only test, run:

```sh
headroom proxy --host 127.0.0.1 --port 8787 --stateless \
  --anthropic-api-url http://127.0.0.1:1 --openai-api-url http://127.0.0.1:1
```

```python
from headroom_rust_compat import (
    CompressionMiddleware, HeadroomCallback, RustCompressor, optimize_messages,
)

client = RustCompressor(port=8787)
# ASGI / Starlette / FastAPI:
app.add_middleware(CompressionMiddleware, client=client)

# Existing LangChain history (no model invocation):
history, metrics = optimize_messages(history, client=client)
```

For an app that already uses LiteLLM, combine the hook with its
`CustomLogger`. Register the instance explicitly, preserving other hooks.
The base adapter itself never imports or configures any framework.

```python
from litellm.integrations.custom_logger import CustomLogger

class LocalCompression(HeadroomCallback, CustomLogger):
    pass

callback = LocalCompression(client=client)
# Register callback using your application's normal LiteLLM configuration.
```

## Optional Python decoder preview

Use Python 3.11+ and keep the local modules together in a trusted directory.
This opt-in path runs in memory without a proxy, CLI or installed SDK. Use
only trusted local data in Headroom's v0.46.0 CSV-schema format.

```python
from headroom_native import expand_compacted, is_compacted

text = "[1]{id:int}\n7\n"
rows = expand_compacted(text) if is_compacted(text) else None
assert rows == [{"id": 7}]
```

A header match is not validation. Keep the input if decoding returns
`None`: partial tables, removal markers, ambiguous legacy forms and
over-budget renders are refused. This is not a general CSV or JSON reader.

Detection accepts at most 64 MiB of UTF-8. Expansion accepts at most 4 MiB
including a JSON-string wrapper, 16,384 total table rows, 131,072 layout
and value units, 4 MiB of charged UTF-8 and 32 MiB of projected materialization.
Nested tables share those limits. These conservative limits are stricter
than upstream and do not guarantee process memory usage.

Local result classes are distinct from `headroom` classes. This preview
does not replace the identity-preserving SDK bridge or implement the full
SDK. Run `python3 -IBS verify_native.py` from this directory to check it.

## Explicit native expansion (Linux, Python 3.11+)

Use the **normal workspace CLI** from a trusted installation. The standalone
`headroom_codec.py` adapter needs no Python SDK. Supply the executable's
canonical absolute path and SHA-256 obtained independently from the operator
or trusted build manifest, not an on-the-fly digest of an unknown file.

```python
from headroom_codec import bind_cli

sdk = bind_cli(executable=installed_path, sha256=trusted_sha256)
rows = sdk.expand_compacted(text="[1]{id:int}\n7\n")
assert rows == [{"id": 7}]
```

The operator must keep the installation immutable, including any underlying
mount. This profile requires a regular Linux ELF (at most 256 MiB) on a
read-only executable filesystem, no symlinks, set-ID or group/world write,
and descriptor execution via procfs. Binding verifies the pin and probes
a zero-row table before accepting caller data. Each call opens, rechecks,
hashes and executes that same file by descriptor, with fresh pipes and a
five-second exchange deadline. No PATH lookup, service or upstream fallback.
This explicit process cost is for occasional local recovery, not a hot path.

`headroom expand-compacted-046` reads one UTF-8 render (up to 64 KiB) from
stdin through EOF without adding or stripping a newline. It uses the strict
decoder, not a marker store. Successful stdout is one LF-terminated JSON
record (up to 4 MiB) with format `headroom.csv-schema/0.46.0:1` and
`rows`: an array of objects or null. Exit 3 indicates a profile size limit.
The Python result is a fresh list (possibly empty) or `None` for an invalid
render. Numbers follow Python JSON types and object key order is preserved.
`CodecUnavailable` means the installation cannot be trusted or run,
`CodecLimit` means the local profile was exceeded, and `CodecTransport`
means no complete valid reply. All derive from `CodecError`. This is not a
replacement for `headroom_rust_sdk` or its independent Python verification.

From this adapter directory, compare both public entry points separately
against the original v0.46.0 `tests/parity/fixtures/compaction_codec/cases.json`.
Use the pinned offline SDK interpreter for the reference only.

```sh
python3 -IBS verify_codec.py "$CASES" --candidate "$CLI" --sha256 "$TRUSTED_CLI_SHA256"
"$SDK_PY" -IB verify_codec.py "$CASES" --reference
```

### Factor repeated strings only when the render shrinks

On the same explicitly bound CLI, call `sdk.factor_if_smaller(text)` for an
already rendered table, not a list of messages. For example:

```python
column = "x" * 20
text = "[2]{k:string}\n" + (column + "\n") * 2
smaller = sdk.factor_if_smaller(text)
assert (len(text.encode()), len(smaller.encode())) == (56, 55)
```

The Rust core accepts a replacement only when its **UTF-8 bytes** are
strictly fewer and strict decoding recovers the same rows, including
object key order, JSON types and number tokens. Invalid renders, removal
markers, ties and growth leave the original text intact. An unchanged
result is **not** proof of decodability. Wrapping a render as a JSON
string can eliminate the saving. This operation does not check token
counts or message history, call a provider, or replace `RustSDK.densify`.

`headroom factor-if-smaller-046` reads one UTF-8 render through EOF, with
the same 64 KiB limit. The reply is one LF-terminated JSON record with
format `headroom.csv-schema.factor/0.46.0:1` and a string field `render`.
The comparison excludes framing. The Python method requires a plain
`str` (otherwise `TypeError`) encodable as UTF-8 (otherwise
`UnicodeEncodeError`). Limits and transport failures are errors, not
unchanged replies. A pinned older CLI without this command fails with
`CodecTransport`; there is no fallback.

To run the 16 synthetic factoring checks in addition to the original
193 decoder cases, add `--factor` to the native verification command above.

## Standalone counters and waste signals

`headroom_local.py` is independent of the Python SDK. It implements the
v0.46.0 `TokenCounter`, `Tokenizer`, `count_tokens_text`,
`count_tokens_messages` and `WasteSignals` contracts. Supply a trusted
counter: calls and exceptions pass through to it. A model label does
not select a provider. The native equivalents live in
[`headroom_core::sdk`](../../crates/headroom-core/src/sdk.rs).

To use the offline Rust estimator, build the optional local helper with
`cargo build --locked -p headroom-core --example sdk_046`. From the
repository root with `adapters/python-compat` on the import path:

```python
from subprocess import PIPE, Popen
from headroom_local import RustEstimator, Tokenizer, WasteSignals

# Use only your own trusted build. Your application owns the process.
with Popen(["target/debug/examples/sdk_046"], stdin=PIPE, stdout=PIPE, env={}) as proc:
    counter = RustEstimator(stdin=proc.stdin, stdout=proc.stdout)
    tokenizer = Tokenizer(counter, model="local")
    print(tokenizer.count_messages([{"role": "user", "content": "確認"}]))
    print(counter.waste(WasteSignals(reread_tokens=11, reread_compressed_tokens=6)))
```

Use one counter per pair of dedicated binary pipes. Calls share a lock;
the caller manages process lifetime and deadlines. The helper uses only
stdin/stdout, without credentials or a listener. Its estimator uses SDK
rounding and tool overhead, not the proxy's conservative estimates. It is
not a provider tokenizer or a billing estimate. It supports text, plain
chat, named and legacy calls with string arguments, common nested tool
results, and fixed-cost image/audio blocks. Unsupported shapes (including
documents), floating-point or oversized serialized tool inputs, and
requests over 2 MiB fail rather than changing counters. Native waste
fields are signed 64-bit integers; compressed re-reads are reported but
not counted twice. The Python data class uses Python integers.

To run paired checks in the pinned environment described below:

```sh
python -I -B adapters/python-compat/verify_local.py "$PWD/target/debug/examples/sdk_046"
```

This compares the native process with the installed v0.46.0 estimator
and waste calculations using synthetic inputs. The public API sources
are [tokenizer](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/tokenizer.py)
and [configuration](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/config.py).
The local classes are independent, not drop-in identities for those
types. No proxy or SDK default changes.

## Local message and cache diagnostics

`headroom_parser.py` and `headroom_analysis.py` use the standard library
and `headroom_local.py`. Supply a trusted counter as above. Neither module
starts a process, selects a model, persists a prompt or sends telemetry.

```python
from headroom_analysis import CacheAligner, CacheAlignerConfig
from headroom_parser import parse_messages

blocks, breakdown, waste = parse_messages(messages, tokenizer)
aligner = CacheAligner(CacheAlignerConfig(enabled=True))
if aligner.should_apply(messages, tokenizer):
    checked = aligner.apply(messages, tokenizer, frozen_message_count=0)
    print(checked.cache_metrics.stable_prefix_hash)
```

- A block contains the **original text**. Keep blocks private. The parser
  recognizes OpenAI, Anthropic and Bedrock-style tool calls and results,
  RAG markers, markup, whitespace, long encoded runs and large JSON.
  Identical results and reissued calls share one re-read count. Adjacent
  polling is excluded. Pass a same-length `compressed_messages=` history
  to attribute distant re-reads to a prior retrieval marker.
- The detector never rewrites messages. It emits counts, not samples, for
  volatile system text. Keep an aligner per conversation: it remembers
  the previous prefix hash. A frozen prefix is included in the detector
  hash but skipped for warnings. The SDK client's `compute_prefix_hash`
  has a different scope: leading system messages plus the first live turn.
  Truncated hashes are diagnostics, not proof of identity.
- `describe_result(messages, result, tokenizer, request_id=..., timestamp=...,
  model=...)` returns a `RequestMetrics` record and one aggregate
  `DiffArtifact` for a trusted lossless result with matching token counts.
  Use the same counter that produced the result. It does not authenticate
  the input, decode edits, estimate billing or reconstruct per-stage time.

For a paired replay against the pinned SDK and the offline Rust
`sdk_046` estimator, supply the v0.46.0 source tree's test directory:

```sh
python -I -B adapters/python-compat/verify_analysis.py /path/to/headroom/tests "$PWD/target/debug/examples/sdk_046"
```

The replay verifies two source hashes and extracts seven parser inputs and
seven system prompts as data, without importing or executing upstream tests.
It checks blocks, flags, breakdowns, waste, warnings, alignment scores and
all cache-result fields against the SDK. These are fixture comparisons, not
a complete parser or provider certification. Contracts adapted from
[parser.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/parser.py),
[cache_aligner.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/transforms/cache_aligner.py),
[config.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/config.py)
and [utils.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/utils.py),
© 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

## Preview an explicit transform pipeline

`headroom_pipeline.TransformPipeline` is a standard-library, offline subset of
the SDK's [explicit transform API](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/transforms/pipeline.py).
It is **not** the default pipeline. Inspect synthetic or redacted messages
without loading a model, logging prompts, or registering extensions.

```python
from headroom_analysis import CacheAligner, CacheAlignerConfig
from headroom_context import HeadroomConfig
from headroom_pipeline import ToolJsonMinifier, TransformPipeline

pipe = TransformPipeline(
    HeadroomConfig(discover_pipeline_extensions=False, generate_diff_artifact=True),
    transforms=[CacheAligner(CacheAlignerConfig(enabled=True)), ToolJsonMinifier()],
)
messages = [
    {"role": "system", "content": "Summarize the rows."},
    {"role": "tool", "tool_call_id": "rows", "content": '[ { "n" : 1 }, { "n" : 2 } ]'},
]
preview = pipe.simulate(messages, "local-character-v046", model_limit=8000,
                        tool_call_ids=("rows",), frozen_message_count=1)
print(preview.diff_artifact.total_tokens_saved)
```

- Use `apply(..., record_metrics=False)` for the same detached result.
  Supply a positive `model_limit`; it does not enforce truncation. The only
  label uses the SDK's fixed four-character counter, **not** a billing or
  context guarantee. Only the diff option, detector switch and explicit
  stage order matter. There is no implicit router, tool discovery, external
  callback, provider, circuit breaker, metric store or telemetry.
- Provide up to 2,048 plain role/content text messages (128 KiB each,
  512 KiB total). Tool messages also require unique short ASCII IDs and
  may include a boolean `is_error`. Only select IDs whose content represents
  JSON **data**. Never select signed or byte-sensitive tool output. Each call
  starts with no selected IDs. User text, frozen prefixes, errors and
  unselected tools remain untouched.
- `ToolJsonMinifier` is a **custom** stage, not SmartCrusher. It removes
  only insignificant JSON whitespace in complete objects and arrays, and
  only for a lower estimated count. It preserves numeric lexemes and string
  escapes. It leaves duplicate keys, numeric overflows and unpaired
  surrogate escapes alone even when the SDK native minifier accepts them.
- The detector returns markers and warnings without logging. The pipeline
  aggregates timings, optional per-stage diffs and, for savings above 100
  tokens, waste signals from the original text up to
  `waste_signal_token_limit` (default and maximum 100,000 tokens).
  Paired tests use the SDK's real pipeline, detector and character counter
  with a test-only custom stage backed by `headroom._core.minify_json`.
  They check timing keys and linkage, not equal wall-clock durations.

## Preview provider cache policies locally

`headroom_cache_policy.py` and `headroom_google_cache.py` use only the
standard library. Run these planners on JSON messages, including
the output of a verified Rust call. This
is a **preview**, not a lossless compressor: normalizing whitespace,
moving dates or proposing cache breakpoints can change meaning or cost.
The bridge never applies these plans or sends them to a provider.

```python
from headroom_cache_policy import AnthropicCacheOptimizer, OptimizationContext

planner = AnthropicCacheOptimizer()
plan = planner.optimize(messages, OptimizationContext())
print(plan.metrics.cacheable_tokens, plan.metrics.breakpoints_inserted)
```

- `AnthropicCacheOptimizer` ranks system, tools and example sections and
  proposes up to four breakpoints. It will not overwrite a conflicting
  block policy. Constructor limits are clamped on a private config copy;
  per-call overrides outside zero to four breakpoints raise `ValueError`.
- `OpenAICacheOptimizer` previews the SDK's regex, label and entropy
  detection, whitespace normalization and chunk-aligned prefix estimates.
  Neither planner accepts custom patterns, NER or semantic caching.
- The returned `CacheResult` holds proposed messages, not a record of a
  cache write. An enabled plan works on a copy. A disabled plan returns the
  original list unchanged. The planner keeps just the last metrics and a
  short prefix hash. Use one instance per conversation.
- Hashes, token estimates, hit flags, TTLs and cost multipliers are SDK
  v0.46.0 conventions, not real usage, current prices or proof of a hit.
  No model, semantic lookup or provider client is started.

For a local Google CachedContent preview:

```python
from headroom_google_cache import GoogleCacheOptimizer
from headroom_cache_policy import OptimizationContext

planner = GoogleCacheOptimizer()
analysis = planner.analyze_cacheability(messages, OptimizationContext())
print(analysis.is_cacheable, analysis.tokens_below_minimum)
```

Google estimates use the v0.46 threshold of 32,768 tokens and a text
length heuristic. As in that version, `optimize` analyzes even a disabled
config, leaves the original messages unchanged and looks up only explicitly
registered metadata. `register_cache`, TTL changes, cleanup and import/export
operate **only in that instance**, never on a Google resource. Use one
instance per model and conversation. Unknown IDs, expired entries and
conflicting ID/hash registrations cannot substitute another prefix.
Metadata snapshots are copied, not shared mutable objects. Keep secrets
and conversation data out of metadata.

The optional creation and request helpers return **drafts**, not verified
provider payloads. To avoid silently omitting parts, limit drafts to one
leading plain system message without annotations. A request draft also
requires matching metadata, token estimate and at least 60 seconds of TTL.
The upstream helper is more permissive. A short prefix hash or a reported
hit does **not** prove provider-side content, identity, price or availability.
Never forward a draft without independently checking its prefix and scope.

In the pinned SDK environment, compare complete plans, prefixes, warnings
and estimates against 15 OpenAI, nine Anthropic and five Google histories:

```sh
python -IB adapters/python-compat/verify_cache_policy.py /path/to/headroom/tests
```

The runner checks all three test-file digests, reads bounded literal fixtures
without executing test code and blocks network and subprocess calls.
The full `--reference` suite additionally compares plans on actual local
Rust JSON results. Adapted from the pinned
[cache contracts](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/base.py),
[Anthropic](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/anthropic.py),
[OpenAI](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/openai.py),
[Google](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/google.py)
and [dynamic detection](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/dynamic_detector.py)
modules, © 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

### Resolve a dry-run budget without contacting a provider

`headroom_context.py` supplies local `HeadroomConfig` and
`SmartCrusherConfig` records. `ClientContext` takes a private, immutable
snapshot of **only** the default mode, transform flags, model limits and
output reserve. It does not start a pipeline, open storage or load plugins.

```python
from headroom_context import ClientContext, HeadroomConfig
from headroom_rust_sdk import RustSession

config = HeadroomConfig(model_context_limits={"local": 16384}, output_buffer_tokens=512)
policy = ClientContext(config=config, model_context_limits={"local-v2": 32768})
session = RustSession(port=port, context=policy, provider_limit=200000)
args = dict(model="local-v2-2026", headroom_output_buffer_tokens=300)
budget = session.simulation_budget(**args)
preview = session.chat.completions.simulate(messages=messages, **args)
print(budget.remaining(preview.tokens_after))  # signed estimate; does not truncate
```

- For the same key a constructor override wins without mutating the config.
  Exact matches precede the longest case-sensitive prefix. Unknown models
  need a caller-supplied positive `provider_limit`, not a live lookup.
  A per-request zero uses the configured reserve. A negative remaining
  balance flags a shortfall, never an instruction to drop history.
- Unconfigured sessions still reject output overrides. Configured sessions
  accept the normal local transform flags only (crusher on, aligner off).
  This projection neither configures crusher internals nor changes the
  actual compression, audit counters, token estimator or price reporting.
  Its model limit is passed to the lossless bridge; it is **not** a
  server-side cap. Dry runs are not live provider requests.
- Only plain mappings (at most 4,096 keys, names up to 256 characters),
  positive projected limits and nonnegative reserves are supported.
  The local config resolves the stable empty-environment rollout only;
  an interceptor request remains blocked. URLs are inert data. Extension
  lists are rejected at projection, and ambient discovery is never run.
  Use fresh configs for independent mutable records.
- `python -IB adapters/python-compat/verify_context.py` checks the local
  setup against the pinned SDK. The full `--reference` suite also observes
  actual SDK pipeline inputs and compares two dry-run message formats
  with Rust loopback. Adapted from the pinned
  [config](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/config.py),
  [client](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/client.py)
  and [rollout](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/rollout.py)
  modules, © 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

### Select a built-in policy for one client

`headroom_cache_dispatch.py` selects only the three local planners. Pass
the provider name explicitly, not a client, endpoint or credential.
Use **one preview instance per client and conversation**. This example
starts with an existing `RustSession` and keeps the verified simulation
separate from the optional cache proposal.

```python
from headroom_cache_dispatch import CacheOptimizerConfig, ClientCachePreview

model = "local-estimation-v046"
preview = ClientCachePreview("OpenAI", CacheOptimizerConfig(min_cacheable_tokens=2048))
simulation = local.chat.completions.simulate(model=model, messages=messages)
plan = preview.preview(simulation.messages_optimized, model=model)
if plan is not None:
    print(plan.metrics.cacheable_tokens)
```

- Like the pinned client, this lowercases the supplied provider name.
  `auto_detect_provider` is a config field, not a model-name lookup.
  The configured minimum is passed through; each planner retains its
  own v0.46 minimum and token-counting rules.
- A disabled policy, unknown name, audit or simulate mode returns
  `None`. The separate preview above explicitly uses optimize mode
  (the default for `preview`). Semantic caching is rejected. Neither
  simulation nor compression applies a policy implicitly.
- The preview accepts up to 2,048 plain JSON messages, depth 64, with a
  budget of 2,097,152 nodes plus string/key characters. It snapshots its
  config, serializes planning and partitions prefix state by model.
  A ninth model evicts the least recently used one. Proposals never
  change the input, simulation, request counters or provider state.
- For direct lookup, `CacheOptimizerRegistry.get("google")` returns a
  fresh optimizer, even if the class method was saved and called twice.
  A **private** `registry = CacheOptimizerRegistry()` can reuse a planner
  via `registry.get("google", config=cfg)`, where `cfg` is a local
  `CacheConfig`, not a `CacheOptimizerConfig`. It holds up to 16 entries
  keyed by provider and config identity. Configuration changes invalidate
  the previous lookup. Use `cached=False` to avoid reuse. Lookup names
  are case-sensitive; unregistered tiers fall back to the built-in.
  There is no global instance cache or plugin registration/discovery.
  To avoid sharing mutable state, create new registries and previews
  rather than copying them (both copy operations raise `TypeError`).
  Do not share a returned stateful planner across clients or threads.

For private lookups, name a built-in planner for a provider or tier:

```python
from headroom_native import CacheOptimizerRegistry, OpenAICacheOptimizer

registry = CacheOptimizerRegistry()
registry.register("lab", OpenAICacheOptimizer)
registry.register("lab-fast", OpenAICacheOptimizer)
assert registry.get("lab", tier="fast") is registry.get("lab-fast")
assert registry.get("lab", tier="other") is registry.get("lab")
registry.unregister("lab-fast")
registry.reset_to_defaults()
```

- Only registry **instances** support these operations. They never change
  class lookups, other registries, automatic client selection or provider
  routing. Only the exact three local built-in optimizer classes are allowed.
  No custom factories, subclasses or plugin discovery.
- Use up to 64 names including defaults, each 1–128 ASCII letters, digits,
  hyphens, underscores or periods, starting with a letter or digit.
  A non-`oss` tier tries `provider-tier` before `provider`. As in v0.46,
  `list_providers()` returns text before the first hyphen, not full names.
- `override=True` and `unregister` invalidate all cached configurations for
  that exact name. `clear()` removes every registration and cached planner;
  `reset_to_defaults()` replaces them with fresh built-ins. Previously
  returned objects remain usable; this does not erase their contents.

Run `python3 -IBS adapters/python-compat/verify_registry.py` for the local
registration checks. Run `python -IB adapters/python-compat/verify_cache_dispatch.py` in the
pinned environment to compare configurations, lookup errors and client
selection without a provider transport. The full `--reference` suite
compares explicit plans after real Rust and SDK simulations. It does
not invoke a provider's `create`. Adapted from the pinned
[registry](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/registry.py),
[client](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/client.py)
and [configuration](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/config.py)
modules, © 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

### Replay exact responses from redacted fixtures

`headroom_semantic_cache.py` implements the **non-embedding** path of
[SemanticCache and SemanticCacheLayer](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/cache/semantic.py)
with the standard library. It is separate from every client and proxy.
Use a new layer for each trust boundary. Never pass credentials, live
conversations or real provider responses. No redaction is performed.

```python
from headroom_cache_policy import AnthropicCacheOptimizer, OptimizationContext
from headroom_semantic_cache import SemanticCacheLayer

layer = SemanticCacheLayer(AnthropicCacheOptimizer(), max_entries=32, ttl_seconds=60)
context = OptimizationContext(provider="anthropic", model="offline-v1",
                              metadata={"tenant_id": 1, "authorization_scope_id": 7})
history = [{"role": "user", "content": "What is 2+2?"}]
assert not layer.process(history, context).semantic_cache_hit
key = layer.store_response(history, {"text": "4"}, context)
assert layer.process(history, context).cached_response == {"text": "4"}
assert layer.cache.invalidate(key)
```

- A miss runs only the built-in local OpenAI, Anthropic or Google plan,
  never a provider. Only explicit writes store a response. Prefix hints
  are partitioned too, with at most eight local planners. Only their
  settings are copied, never the caller's planner history or Google IDs.
- Supply matching provider, model and non-secret positive integer labels
  (up to 18 digits) for tenant and authorization scope. Change the scope
  ID when permissions change. Use an optional numeric `variant_id` for
  settings that affect the answer. These labels are **not authentication**.
  Unlike upstream, unscoped, extra metadata and prefix overrides raise
  errors. Request IDs, timestamps and extracted queries do not affect hits.
- Pass 1–512 plain role/content messages with at most 128 KiB of UTF-8
  text total, as strings or lists of 1–32 text blocks. Responses are strings
  or single-field text dictionaries, at most 16 KiB of UTF-8 text each.
  The response store holds detached replies and digests, not prompts.
  The short SDK handle is for invalidation only. Hits check a full SHA-256
  identity including **all** messages. No query-only or similarity hits,
  embeddings or callback support. The threshold does not affect exact hits.
- Direct `SemanticCache.put/get` require a complete request SHA-256
  (lowercase hex), a namespace like `"1:7"` (tenant:authorization scope)
  and the same query. They cannot read the layer's entries. Settings are
  immutable. Capacity is 1–1,000 entries, TTL 1–86,400 seconds from
  insertion (monotonic clock, expired entries pruned on lookup/write).
  Invalidation and clearing do not reset hit/miss counters.
- Run `python -IBS adapters/python-compat/verify_semantic_cache.py` for
  standalone checks, or `python -IB adapters/python-compat/verify_semantic_cache.py --reference`
  in the pinned SDK environment for paired public-method checks. Both
  disallow sockets and child processes during tests. Adapted from the
  linked source, © 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

## Independent relevance scoring (Python only)

`headroom_relevance.py` is a standard-library implementation of the
v0.46.0 local scoring profile. It does not require the Rust listener,
the Python SDK, an account, model weights, or an embedding backend.

```python
from headroom_relevance import create_scorer

rows = ["change 12345: ready", "change 67890: review"]
scorer = create_scorer("bm25")
scores = scorer.score_batch(rows, "status of 67890")
best = max(range(len(rows)), key=lambda i: scores[i].score)
print(rows[best], scores[best].reason)
```

Use `score_batch` when ranking a corpus. Calling `score` per item uses
neutral term weights instead of the batch's document frequencies.
This matches the SDK's lexical behavior, not a multilingual tokenizer.
`RelevanceScorerConfig` stores configuration; it never loads its model label.

The default `create_scorer()` selects `HybridScorer` in the explicit
**no-model** profile: its reasons say “BM25 only, boosted”. With a
trusted local `embedding_scorer=` argument, it combines supplied scores
instead. The caller owns that code, including any I/O. This adapter never
discovers or downloads a model; `create_scorer("embedding")` raises.
It does not provide `EmbeddingScorer`, replace the SDK's classes, or
change any Rust or framework defaults.

To replay the actual upstream BM25 example inputs against both local
profiles in the pinned no-model environment, run:

```sh
python -I -B adapters/python-compat/verify_relevance.py /path/to/headroom/tests/test_relevance.py
```

The verifier checks the [v0.46.0 test file](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/tests/test_relevance.py)
hash and extracts literals without executing the source. It compares
scores, ordered terms and explanations with the installed SDK. Synthetic
tests also cover injected scores; these do not check embedding inference.
The ranking rules, public fields and explanation format are adapted from
[Headroom relevance](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/relevance)
and [config.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/config.py),
© 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

## Optional v0.46.0 SDK result API

Keep `headroom_rust_sdk.py` beside the other adapter modules. Install
the [official Python SDK](https://pypi.org/project/headroom-ai/0.46.0/)
in an isolated environment and set `HEADROOM_OFFLINE=1` before importing.
Neither the adapter nor its tests download dependencies or model weights.

```python
from headroom_rust_sdk import CompressConfig, RustSDK, expand_compacted

sdk = RustSDK(port=8787)
config = CompressConfig(frozen_message_count=1, diagnostics=True)
result = sdk.densify(messages, config=config)  # or sdk.compress(..., mode="agent")
print(result.tokens_saved, result.lossless, result.reverted_messages)
# For a known compressed tool-result string use expand_compacted(text).
```

- Rust generates candidates; the official Python decoder checks **each
  changed message** against the original JSON, including scalar types and
  key order. A failed check reverts that message. Agent mode additionally
  uses Python's dictionary factoring when it strictly shrinks the text
  and still round-trips. The public result, config and diagnostic objects
  are the actual [v0.46.0 types](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/compress.py).
- `compress` is **lossless JSON tool compression only**, even without
  `mode="agent"`. This does not run the Python pipeline. Only agent mode
  or `verify_lossless=True` reports the lossless flag. Transport failures
  return the original messages with no savings and `lossless=None`.
  Empty input and `optimize=False` make no HTTP request.
- `frozen_message_count` protects a prefix. `protect_recent` and
  `min_tokens_to_compress` can make the proxy stricter, not relax it.
  Unlike Python, the Rust proxy protects at least four recent messages
  even for JSON. It never rewrites system messages or ordinary user prose.
  Savings profiles, target ratios, user-prose compression
  and model selection for Kompress are rejected.
- Counts are recomputed on the final messages with the SDK's local
  estimator. The model name does not trigger a tokenizer download;
  `model_limit` is validated but does not truncate context. Diagnostics
  describe bridge decisions, not Python's internal router trace.

### Per-message vetoes and local callbacks

```python
from headroom_hooks import CompressionHooks
from headroom_rust_sdk import RustSDK

class KeepOne(CompressionHooks):
    def protect_messages(self, messages, ctx):
        return {1}  # zero-based; this message must stay verbatim

    def post_compress(self, event):
        # Called only when the final verified result saves tokens.
        print(event.tokens_saved)

result = RustSDK(port=8787).densify(messages, hooks=KeepOne(), diagnostics=True)
```

Pass **trusted local code** only. Hooks see copies of the messages,
including vetoed content. Vetoed slots are masked before sending to the
local listener. A mixed history may require two loopback requests, one
per wire format, with only that format's verified edits used. There is
no provider call. The no-hook path is unchanged.

- `pre_compress`, `compute_biases`, then the optional `protect_messages`
  run before `input_received`. Biases cannot change this deterministic
  JSON codec. Vetoes work with both tool messages and tool-result blocks.
- `on_pipeline_event` sees `input_received`, `input_routed` and
  `input_compressed`. Hook-mode markers and diagnostics describe the
  JSON route **before** agent value factoring. Final counts and
  `post_compress` observe the factored output. Repeated calls have
  cold marker order by default.
- This bridge does not adopt hook rewrites. A detected message edit,
  invalid veto or failed compression hook leaves the original input
  with zero savings and `lossless=None`. Pipeline observer exceptions
  are isolated. A callback is ordinary Python code, not sandboxed.
- The standalone `PipelineExtensionManager` accepts explicit hooks and
  extensions, including mutable or replacement events, with no SDK
  dependency. It never loads installed entry points, even with
  `discover=True`. It is not connected to provider request/response I/O.

For the v0.46 warm marker order, reuse a **single** explicit client:

```python
sdk = RustSDK(port=8787, warm_routes=True)
hooks = CompressionHooks()
first = sdk.densify(messages, hooks=hooks)
again = sdk.densify(messages, hooks=hooks)
```

With `warm_routes=True` on `RustSDK` or `RustSession`, a repeated
verified JSON string route emits its marker in message order, alongside
block and veto decisions. New string routes still come last. The two
modes keep separate histories. The lookup uses the original tool text,
effective bias, model policy and query, including relevant tool arguments
for blocks. The pinned SDK supplies query extraction and tool profiles.
Only hook calls participate. Use a separate client per trust boundary.

The client stores digests, sizes and idle timestamps, **not** prompts
or replies. It charges the pre-factoring result size plus 256 bytes to
each mode's 64 MiB LRU budget. Entries expire after 75 idle minutes.
Every call still needs a fresh, verified loopback response. This feature
does not increment `cache_hits`, simulate billed savings or change the
proxy. It does not reproduce non-JSON routes, rejected-result caches,
custom SDK cache settings, cross-client state or SDK type identity.

Contracts adapted from [hooks.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/hooks.py)
[pipeline.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/pipeline.py)
and [content_router.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/transforms/content_router.py),
© 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

### Session and dry run

```python
from headroom_rust_sdk import RustSession

local = RustSession(port=8787)
plan = local.chat.completions.simulate(model="local-estimation-v046", messages=messages)
# local.messages.simulate(...) has the same local-only behavior.
result = local.densify(messages)
print(plan.tokens_saved, local.get_stats()["session"]["tokens_saved_total"])
```

The two `simulate` paths return the upstream `SimulationResult` type.
The local listener generates candidates. The independent local parser and
detector analyze waste, cache alignment and prefix hashes. There is no provider transport, model call
or pricing lookup: monetary savings are unavailable. Tool profiles,
output-buffer overrides, other modes and provider kwargs are rejected.
Dry runs do not count as realized savings. `get_stats()` exposes only
per-instance aggregate counters and the local configuration. No prompt
or history is stored in the counters. This is not `HeadroomClient.create`.

### Query an explicit metrics snapshot

Pass a list or tuple of synthetic or redacted local `RequestMetrics` records
from `headroom_analysis.describe_result`. Error text and labels are part of
the snapshot, so remove any private values first.

```python
from headroom_rust_sdk import RustSession

session = RustSession(port=8787, metric_records=[metrics])
page = session.get_metrics(mode="optimize", limit=10)
summary = session.get_summary()  # all supplied rows, not just this page
```

Omitting `metric_records` disables both queries (`ValueError`); `()` gives an
explicit empty history. Each session freezes its own input and returns
detached local records. Calls, errors and simulations never append rows;
`get_stats()` remains independent. Queries perform no I/O. There is no SDK
store, implicit recording, generated report, or inference of provider usage.

Use unique request IDs, at most 4,096 rows, 64 KiB per encoded record and
16 MiB total. Supply naive UTC or fixed-offset datetimes. Inclusive time
filters use UTC; tied rows sort by descending request ID. The default
page contains at most 100 rows. Summaries retain signed token changes.
For numerical report inputs without the SDK, call
`headroom_metric_history.MetricHistory(records).report_data()`.
Use `MetricHistory(records).report_preview(start_time, end_time)` for the
same snapshot with a date range and ordered v0.46.0 recommendations. Both
times are optional. The label uses the supplied dates; filtering uses UTC.
Fixed-offset bounds are a local extension: the upstream SQLite report
helpers compare against naive UTC rows and can reject aware bounds.
Monetary savings are always `"unavailable"`, not a quote or a charge.
This is only the unpriced data for `generate_report`, not an SDK store,
HTML renderer or file writer. Treat labels and IDs as untrusted plain text.

The focused `verify_metric_history.py --reference` checks the snapshot
against v0.46.0 SQLite and a synthetic transport. The full reference
suite also checks session queries and isolation on both message formats.
Adapted from [client.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/client.py),
[storage/sqlite.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/storage/sqlite.py)
and [reporting/generator.py](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/reporting/generator.py),
© 2025 Headroom Contributors, [Apache-2.0](../../crates/headroom-core/LICENSE-APACHE).

### Reversible, non-JSON tool histories (opt-in)

```python
from headroom_rust_folds import fold_text

receipt = fold_text(messages, port=8787)
if receipt is not None:
    smaller = receipt.messages
    original = receipt.recover()
```

This separate path requires the same v0.46.0 Python SDK in offline
mode. It never changes the default JSON-only policy of `RustSDK` or the
framework hooks. It accepts Rust line runs, repeated config blocks,
search headings and file listings **only if** the matching
[Python inverse](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/transforms/lossless_compaction.py)
reconstructs every edited tool string byte for byte. Mixed JSON/text
edits, ambiguous transforms, expansion over budget and failed requests
return `None`. Keep the receipt for offline recovery. It contains the
folded history, inverse choices and integrity hashes, not a second copy
of the original. Editing the folded messages invalidates the receipt.

### Explicit Python reference, not a native Rust fallback

```python
from headroom_reference import ReferenceSDK

reference = ReferenceSDK()
checked = reference.densify(recent_messages, diagnostics=True)
```

This path runs the installed v0.46.0 Python `compress` or `densify`
function in a fresh process for each call. Use it, for example, to
compare a recent tool result that the Rust proxy protects. Neither
`RustSDK` nor `RustSession` calls it automatically. The only option
besides a list of messages is `diagnostics`. The model is a fixed local
estimator, with ML and system-message compression disabled. Changes
must be reversible JSON tool outputs or the call fails. The bridge
checks the returned data against the original input in the parent.

The operator supplies the trusted, hash-locked Linux x86-64 environment
below. `HEADROOM_OFFLINE=1` is required. Both processes check the
manifest of 611 installed files under `headroom/` against the pinned
wheel, excluding bytecode caches. The worker uses a temporary home,
a clean environment and Python audit guards against socket use and
subprocesses. These are defense in depth, **not** an OS sandbox for
untrusted dependencies. Limit: 2 MiB input, 2,048 messages, 4 MiB
serialized result, 90 seconds per call. No runtime downloads.

### Optional in-memory handoff

```python
context = reference.shared_context(ttl=300, max_entries=8)
context.put("rows", original_text, agent="reader")
summary = context.get("rows")
original = context.get("rows", full=True)
context.clear()
```

This is the Python [SharedContext](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/shared_context.py)
store, with writes restricted to the verified reference worker. It keeps
**both original and compressed text** in this process, not in the Rust
proxy. Share the instance only with trusted code. Expiry governs access,
not secure erasure. Clear it after use. Capacity is 1–100 entries, with
keys and optional agent names up to 256 characters. Each write pays
the cost of a fresh worker.

## Scope and limits

- Only the IPv4 loopback address is allowed. The client uses direct HTTP
  with a one-second socket inactivity timeout and a 2 MiB payload limit.
  It does not follow redirects, honor proxy variables, read API keys,
  forward HTTP headers, or log prompts. A listener requiring a bearer token
  will reject the request; the adapter will not disable authentication.
- ASGI handles POST requests on the [v0.46.0 middleware paths](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/integrations/asgi.py)
  with a `messages` list. Responses `input` alone is not converted.
  It changes only unambiguous content strings and existing Content-Length,
  adding the four compression metrics headers on success.
- LiteLLM handles `completion`, `acompletion`, `anthropic_messages` and
  `aanthropic_messages`. LangChain preserves native objects, copying only
  changed ToolMessages, including lists of typed text parts. Native text
  annotations stay local. Unsupported structured history is left untouched.
- Rust lossless compression applies to eligible older JSON-array tool
  output here. If the proxy also folds non-JSON text in the same reply,
  the bridge leaves the entire request unchanged. Ambiguous JSON,
  malformed answers, unsupported message changes and errors fall back
  to unchanged input. Base bridge metrics are Rust estimates, not billing figures.
- This does not reimplement the upstream Python SDK, LangGraph, LangSmith,
  agent/retrieval wrappers, event telemetry, model invocation, cloud CCR,
  LiteLLM provider routing or its pricing service.

## Verify against a built Rust executable

From the repository root:

```sh
python3 -E -s -B adapters/python-compat/verify.py "$PWD/target/debug/headroom"
```

For cross-language checks, run the same command with `--frameworks` in
an isolated, pre-provisioned environment matching
[the upstream lock](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/uv.lock):
[headroom-ai 0.46.0](https://pypi.org/project/headroom-ai/0.46.0/),
langchain-core 1.6.1, litellm 1.101.3, starlette 1.3.1 and httpx 0.28.1.
For the tested Linux x86-64 CPython 3.12 environment, the optional
[wheel lock](requirements-linux-x86_64-cp312.txt) pins SHA-256 hashes for
the SDK's PyPI wheel and dependencies from the upstream lock. Example
with a preloaded wheel directory in an isolated virtual environment:

```sh
python -m pip install --no-index --find-links=/path/to/wheels --only-binary=:all: \
  --require-hashes -r adapters/python-compat/requirements-linux-x86_64-cp312.txt
python -E -s -B adapters/python-compat/verify.py "$PWD/target/debug/headroom" --frameworks
```

No dependencies are installed by this script. It launches a temporary
stateless Rust proxy with unused loopback upstreams and a clean environment.
The Python process disables telemetry and checks for non-loopback socket
attempts. It exercises real Starlette requests, LiteLLM hooks and LangChain
messages, checking the Rust output with the pinned Python decoder. It
also compares SDK bridge messages, counts, savings ratio and verification
fields against actual Python `compress` and `densify` calls on two
synthetic histories using the same estimator. A second matrix checks
12 row sets in both formats with both calls, including nested tables,
Unicode, signed zero and missing fields. These are local contract tests,
not live model calls or a claim of general parity.

## Inspect the pinned SDK surface

In that same environment, from the repository root:

```sh
python -I -B adapters/python-compat/sdk_surface.py
python -E -s -B adapters/python-compat/verify.py "$PWD/target/debug/headroom" --reference
```

The first command checks the installed SDK manifest and emits JSON:
every [public export](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/__init__.py),
its signature (if callable), dataclass fields and bridge status. It also
checks the parameter names, binding and defaults on the supported
compression, simulation, metric queries, shared-context, counter, scoring, hook,
cache-detector, cache-policy, explicit pipeline and exact response replay methods.
Changed signatures, missing exports or a mismatching SDK fail the check.
A successful inventory is **not**
a compatibility verdict. Of 88 exports, six delegate to Python unchanged,
47 have partial support (including five counter/waste APIs, six local
scoring interfaces, seven hook/lifecycle exports, nine parser, cache
and diagnostic interfaces, two configuration records, eleven cache-policy
exports, two exact response replay interfaces and the explicit pipeline),
and 35 are absent.
No entire export is counted as proven native parity (`matches`).
`gaps` includes delegated and partial APIs. This inventory covers the
top-level SDK, not every CLI, extension, nested method or provider.

The second command includes `--frameworks` coverage plus the manifest,
reference-worker and recent-tool tests. It compares results against
actual local SDK calls. For hooks it compares all events and results
on fresh and repeated JSON histories through `compress` and `densify`.
This covers OpenAI and Anthropic shapes, mixed cache hits and misses,
vetoes, callback failures and policy changes. It never sends prompts to
a model or uses a real provider account.
