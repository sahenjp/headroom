# Local Python adapters

Opt-in, standard-library bridge for Python 3.11+ and the Rust proxy. This
is **not** the `headroom` Python distribution. It sends only `messages`,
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
  changed ToolMessages. Unsupported structured history is left untouched.
- Rust lossless compression applies to eligible older JSON-array tool
  output, not arbitrary prose. It protects the recent tail. Ambiguous JSON,
  malformed answers, unsupported message changes and errors fall back
  to unchanged input. Metrics are Rust estimates, not billing figures.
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
No dependencies are installed by this script. It launches a temporary
stateless Rust proxy with unused loopback upstreams and a clean environment.
The Python process disables telemetry and checks for non-loopback socket
attempts. It exercises real Starlette requests, LiteLLM hooks and LangChain
messages, checking the Rust output with the pinned Python decoder. These
are local contract tests, not calls to a live model or assertions of
identical compression choices across the two products.
