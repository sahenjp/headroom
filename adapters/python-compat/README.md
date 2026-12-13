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

Use `headroom_rust_sdk.py` alongside `headroom_rust_compat.py`. Install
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
  Custom hooks, savings profiles, target ratios, user-prose compression
  and model selection for Kompress are rejected.
- Counts are recomputed on the final messages with the SDK's local
  estimator. The model name does not trigger a tokenizer download;
  `model_limit` is validated but does not truncate context. Diagnostics
  describe bridge decisions, not Python's internal router trace.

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
The local listener generates candidates. Python analyzes waste, cache
alignment and prefix hashes. There is no provider transport, model call
or pricing lookup: monetary savings are unavailable. Tool profiles,
output-buffer overrides, other modes and provider kwargs are rejected.
Dry runs do not count as realized savings. `get_stats()` exposes only
per-instance aggregate counters and the local configuration. No prompt
or history is stored in the counters. This is not `HeadroomClient.create`.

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
compression, simulation, shared-context, counter and scoring methods.
Changed signatures, missing exports or a mismatching SDK fail the check.
A successful inventory is **not**
a compatibility verdict. Of 88 exports, six delegate to Python unchanged,
15 have partial bridge support (including five independent counter/waste
APIs and six local scoring interfaces), and 67 are not provided here.
No entire export is counted as proven native parity (`matches`).
`gaps` includes delegated and partial APIs. This inventory covers the
top-level SDK, not every CLI, extension, nested method or provider.

The second command includes `--frameworks` coverage plus the manifest,
reference-worker and recent-tool tests. It compares results against
actual local SDK calls. It never sends prompts to a model or uses a
real provider account.
