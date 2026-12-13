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
The adapter itself never imports or configures any framework.

```python
from litellm.integrations.custom_logger import CustomLogger

class LocalCompression(HeadroomCallback, CustomLogger):
    pass

callback = LocalCompression(client=client)
# Register callback using your application's normal LiteLLM configuration.
```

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
