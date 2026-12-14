# headroom (Rust port)

A local LLM context optimizer targeting [Headroom v0.46.0](https://github.com/headroomlabs-ai/headroom/releases/tag/v0.46.0)
([headroom-ai on PyPI](https://pypi.org/project/headroom-ai/0.46.0/)).
The compatibility reference is pinned to
[`af9f752c802aa9f249aa5be89e10f3f6bccb5623`](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623)
(2026-12-09 UTC), not a floating branch.

This is an independent Rust workspace, not a drop-in replacement for every
Python integration. It started from v0.41 with selected later changes.
Its package version remains independent of the upstream release. See
[the compatibility matrix](#v0460-compatibility-matrix) for the tested scope.

## Scope

**headroom-core** — pure compression transforms (no IO):
- content-type detection (JSON array / search results / build logs / git
  diff / HTML / tabular / config / source code / plain text)
- SmartCrusher (statistical JSON-array crusher with lossless-first
  `[N]{schema}` CSV densification), search / log / diff compressors,
  TextCrusher (deterministic extractive, BM25)
- config compressor (YAML/TOML/INI folding), tabular compressor, HTML
  main-content extraction, dense-line elider, error detection, lossless
  folds (grep heading / ANSI strip / log runs / JSON minify),
  cross-turn dedup, Read lifecycle, spreadsheet (xlsx -> CSV)
- CCR marker grammar (`<<ccr:HASH>>`, `Retrieve more: hash=...`), compaction
  codec (encode + expand), tag protector, estimating token counter

**headroom-store** — durable state:
- CCR store: SQLite (`~/.headroom/ccr_store.db`), schema-compatible with
  the Python implementation (same table, same JSON entry blob); entry TTL
  defaults to 30 minutes and is configurable via
  `HEADROOM_CCR_TTL_SECONDS`
- savings ledger: JSONL (`~/.headroom/savings_events.jsonl`), schema v2
  events compatible with the Python ledger (the Rust CLI reads the ledger
  your Python proxy already wrote)
- memory DB: SQLite with FTS5 search (`~/.headroom/memory.db`)

**headroom-proxy** — axum-based local proxy (default `127.0.0.1:8787`):
- `POST /v1/messages` (Anthropic), `POST /v1/chat/completions` (OpenAI),
  `/v1/responses` + `/v1/codex/responses` (OpenAI Responses HTTP and
  WebSocket), Google Gemini, Cloud Code and configured Bedrock gateways
- compresses large tool outputs in request bodies; SSE responses stream
  through untouched (with usage observation); fail-open on compression errors
- rate limiting (RPM/TPM sliding window), USD budget check (hourly/daily/
  monthly), Prometheus `/metrics`, cache-mode session prefix freezing
- `GET /livez`, `GET /readyz`, `GET /stats`, `POST /v1/retrieve`,
  `GET /v1/retrieve/{hash}`, catch-all passthrough
- `POST /v1/compress` (compress an arbitrary request body),
  `GET /v1/retrieve/stats` (store retrieval counters),
  `GET /favicon.ico` (quiet 204 for browser clients)
- optional listener auth via `HEADROOM_PROXY_TOKEN` (clients send
  `x-headroom-proxy-token: <token>` or the legacy `x-headroom-token`
  alongside their provider authorization,
  or use the listener bearer alone when no provider bearer is needed).
  A dedicated header takes precedence over a bearer. Duplicates, using
  both listener headers or a wrong dedicated token fail authentication.
  Listener credentials are not forwarded.
- optional model routing: set `HEADROOM_MODEL_ROUTER_ENABLED` and
  `HEADROOM_MODEL_ROUTES` (a JSON array of ordered rules such as
  `[{"match_model_prefix":"claude-3-5-haiku","target_model":"claude-sonnet-4"}]`,
  with optional `min_input_tokens` / `max_input_tokens` /
  `require_no_tools` guards) to rewrite request models;
  `HEADROOM_MODEL_ROUTER_LOG_ONLY` dry-runs without rewriting

**headroom-mcp** — MCP server exposing `headroom_compress`,
`headroom_retrieve`, `headroom_stats`, `headroom_read` (same tool names +
schemas as the Python server). Runs over stdio (`headroom mcp serve`) or as
a native Streamable HTTP transport on a separate port (`headroom proxy
--mcp-port <port>`). The HTTP transport validates Host/Origin headers
(DNS-rebinding defense; extra hosts via `HEADROOM_MCP_ALLOWED_HOSTS`),
supports optional bearer auth (`HEADROOM_MCP_TOKEN`), and `headroom_read`
is workspace-confined (`HEADROOM_WORKSPACE_ROOT`; traversal and symlinks
outside the workspace are rejected, gated by `HEADROOM_MCP_READ=on`).
Set `HEADROOM_MCP_STATS=off` to omit the `headroom_stats` tool.

**headroom-cli** — the `headroom` binary, all 28 commands:
proxy, doctor, savings, retrieve, mcp, memory (list/show/stats/add/edit/
delete/prune/purge/export/import/reindex/search), perf, inspect, audit-reads,
wrap, unwrap, install (apply/remove/status), init, diff, loc, sg, update,
rollout, telemetry, copilot-auth, capture, evals, learn, agent-savings,
output-savings, dashboard, deploy, recover, tools.

Notable CLI/env options: `--route PORT=OPENAI_URL[|ANTHROPIC_URL]`
(repeatable; bind one listener per upstream pair, ignoring `--port`),
`--lossless` / `HEADROOM_LOSSLESS=1` (marker-free proxy compaction),
`--mcp-port` (native Streamable HTTP MCP transport), `--protect-tool-results`
/ `HEADROOM_PROTECT_TOOL_RESULTS` (bare/truthy value protects all tool
results; a comma-separated tool list like `Bash,gh` protects only those
tools; `false`/`0` disables), `headroom install apply --env KEY=VALUE`
(repeatable extra `Environment=` lines in the systemd unit, escaped and
validated), `headroom wrap --1m` (Claude 1M-context beta), and
`HEADROOM_PROXY_TOKEN` / `HEADROOM_MODEL_ROUTER_ENABLED` /
`HEADROOM_MODEL_ROUTES` / `HEADROOM_CCR_TTL_SECONDS` as above.

**Documented deviations** (deterministic Rust replacements for ML/network
features): the default proxy uses TextCrusher, with
[local Kompress ONNX](adapters/kompress-native/README.md) available on
explicit opt-in; trafilatura HTML extraction -> heuristic extraction;
litellm pricing -> built-in price table with the same $3/1M fallback; bundled tool binaries (difft/scc/ast-grep) ->
PATH passthrough; no telemetry beacon is sent.

## Design rules (ported from the Python original)

1. **Fail-open everywhere** — compression, store, and ledger failures never
   break a request; the original body is forwarded instead.
2. **Deterministic compression** — no randomness or wall-clock decisions in
   the pipeline, so provider prompt-cache prefixes stay byte-stable.
3. **Inflation guard** — if the compressed body is larger, the original is
   forwarded.
4. **Protection gates** — the last 4 messages, frozen prefix, excluded tools
   (Read/Glob/Grep/Write/Edit/WebSearch/WebFetch/...), and error outputs
   (<= 8000 chars) are never compressed.
5. **Hash discipline** — CCR hashes are SHA-256 truncated to 24 hex (Python
   store default) or 12 hex (native crusher paths); markers accept 12-24.

## v0.46.0 compatibility matrix

The [offline release gate](docs/compatibility-046.md) compares this port
with the pinned Rust executable and Python SDK. **The gate is not green.**
A passing loopback test is not a provider entitlement or whole-product
compatibility. No account or live model is used for those checks.

| Area | Covered here | Boundary |
| --- | --- | --- |
| CSV-schema ([#5094](https://github.com/headroomlabs-ai/headroom/pull/5094)) | All 193 pinned decoder cases, including 43 exact reversals. Encoder: flat, dotted, nullable, nested `[N+]`, ordered buckets and explicit dictionary factoring. Actual wire candidates must recover types, numeric tokens and key order. | Ambiguous inputs can fall back to the original. Optional factoring declines growth even where Python emits a larger representation. JSON-value fidelity is not whitespace preservation. |
| Transform safety | Lossless JSON arrays, exact line runs, reversible search and directory headings, multiline config blocks. Human Git status and JSON-like spans are protected from prose pruning. The detector reports type, confidence and source ranges. Explicit `minify_embedded_json` preserves surrounding text and numeric spellings. | The default log/diff selection threshold is 50 newline-separated fields, counting a final empty field. Trimmed diffs keep the commit preamble. No-store log previews never promise retrieval; `compress_for_ccr` is a separate candidate requiring verified storage. [Diff previews](docs/compatibility-046.md#optional-helper-checks) can contain legacy hints, not retrieval receipts. The bounded [prose preview](docs/compatibility-046.md#optional-helper-checks) uses the release's sentence scoring for non-CJK text. Dictionary segmentation, token counts and some selections still differ for CJK. The default core, native-proxy and MCP do not load the [isolated TextCrusher](adapters/text-crusher-046/README.md); the regular stateful Linux proxy may opt in for selected plain tool results, with Responses enabled separately. Only selected tool outputs are eligible. No blanket ANSI or diff cleanup. The explicit core helper `compact_search_compat` can reproduce upstream timestamp splits; the proxy does not apply them. |
| [Native Kompress](adapters/kompress-native/README.md) | Independent CPU worker. In a local run against the 30 pinned v0.46.0 fixtures, compressed text and both word counts matched exactly (22 neural outputs, 8 short inputs unchanged); ratio tolerance 1e-6. Two local SQLite recovery round trips were also checked. | Optional proxy integration for plain-text tool results on Messages, Chat and `/v1/compress`, with verified CCR read-back. Separate opt-in for Responses HTTP and WS; no neural rewrites of raw tunnels. Linux x86-64 with AVX2, pinned ONNX Runtime 1.24.4, tokenizer and int8 weights required. No artifacts are bundled or fetched by the worker. |
| RemoteKompress | Opt-in `transforms::kompress_wire::KompressRequest` implements the relative `POST /compress` JSON contract, a response cap, recovery read-back and inflation checks with an injected exchange, store and token counter. | No default HTTP client, built-in model, network inference or credential lookup. The host controls egress, deadlines and transport limits. TextCrusher remains the local default. |
| CCR replay | Proxy and MCP tests cover stored originals, opaque leaves, pretty JSON and missing stores. A failed write or eviction in the same request cannot authorize a new marker. | TTL and normal capacity eviction still apply after delivery. |
| HTTP proxy | Numeric vendor base versions, raw project escapes and query order, raw content encodings, ambiguous JSON fallback, listener-token separation, body limits and 6to4 override filtering. | The optional `headroom native-proxy` profile forwards to one fixed origin. The off-mode interceptor can adjust cache metadata. The port-specific [tables-046](docs/compatibility-046.md#optional-local-table-subset) opt-in also compacts selected tool results for a literal loopback receiver; it is not full live-zone compression. [Archived logs and diffs](docs/tool-text-046.md) require a separate Linux-only opt-in and private plaintext storage. The [fixed-origin profile](docs/compatibility-046.md) has a four-channel rollout snapshot, optional aggregate ledger and dashboard, and a dedicated caller-authorized Vertex profile (no ADC). No automatic subscription routing. `x-headroom-bypass: true` skips body rewrites; it does not disable access checks. |
| [Subscription authorization](adapters/subscription-auth/README.md) | Optional Unix CLI and library: eligible ChatGPT open-source app registration, reauthorization, model listing, completed Responses SSE and revocation. Optional official Copilot Rust SDK with a developer-owned GitHub App and pinned runtime. Separate one-use tickets can connect the normal proxy to a bounded loopback upstream. Incremental ChatGPT Responses and single-turn Copilot Chat text SSE are separate opt-ins. Both require verified completion. | Loopback grants, simulated RPC peer and offline runtime verification only. Local operator preflight cannot establish a live entitlement. No default proxy integration, private exchange or account discovery. |
| OpenAI Responses | HTTP and WS support named function, custom tool, local shell and apply-patch results as strings or arrays of text parts. Call IDs, shell reads, retrievals, recent items, frozen prefixes and hosted-search continuations have protection tests. | The default `input` path can reserialize changed JSON. The opt-in native profile edits only eligible string tokens in `input` or `messages`. Neither implements arbitrary script evaluation or full cross-turn dedup. |
| WebSocket | Raw `/ws` and `/v1/realtime` plus optional fixed-origin catch-all, additive operator CA, authenticated Responses upgrades, negotiated subprotocol, beta merge, wrapped and bare creates, bounded tool history, terminal usage, text/binary, ping/pong, close and bidirectional message limits. | API bearer only; no client-selected destination, automatic ChatGPT/Copilot credential resolution, injected memory tools, HTTP replay or overlapping-turn accounting. |
| Google | Gemini `/v1beta` generation, stream, count, model/cache and inline batches, Cloud Code stream aliases, Vertex Google publisher routes. Optional one- to three-round Gemini continuation on an authenticated result poll, with bounded replay of completed rows. | Only inline text rows can continue. File batches and polls after a restart pass through, matching the pinned process-local store. No polling service. May incur extra usage when enabled. |
| Bedrock | Invoke, InvokeWithResponseStream, Converse and ConverseStream via a trusted gateway. Optional [SigV4 signer](adapters/bedrock-native/README.md) for authenticated Claude Messages, JSON and SSE, including an explicit proxy selector and separately pinned Invoke or Converse translation. Selected Claude 4.5/4.6 Converse turns support a bounded leading signed block; unsigned or redacted replay and documents are rejected. | Local mocks only. No automatic changes to Anthropic traffic. Only the signer handles AssumeRole refresh, allowlisted profile discovery, CountTokens and EventStream conversion. No ambient credentials. |
| SSE and accounting | CR/LF/CRLF, fragmented UTF-8/BOM, named and multiline events, Anthropic, OpenAI and Google usage. Bounded OpenAI tier and terminal status labels. The public Rust state machines have deterministic release tests. | Metadata observation skips malformed or oversized payloads (1 MiB JSON, 4 MiB framing buffer) without truncating the forwarded stream. No transcript or arbitrary tier labels in metrics. |
| MCP | Local stdio dispatch, mock HTTP transport, protected reads, store-backed compression, and `HEADROOM_MCP_STATS=off` for both tool discovery and calls. | No desktop app installation or client-cache management. |
| Savings | Built-in Fable and Mythos input estimates follow [the pinned provider table](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/providers/anthropic.py). | Estimates only, not a live tariff or invoice. No LiteLLM registration or full replay-pricing engine. |

The optional [Python bridge](adapters/python-compat/README.md) supports
ASGI requests with a messages array, LiteLLM callback hooks and string
LangChain histories via a trusted IPv4 loopback `/v1/compress` listener.
Its optional `RustSDK` adapter uses `headroom-ai==0.46.0` result types,
dictionary factoring and per-message verification with rollback for JSON
tools. It preserves at least four recent messages and uses estimated counts.
Optional verified folds preserve recovery receipts. `RustSession` provides
selected local simulations. An isolated Python reference worker can run
the original SDK and shared context code; this does not turn delegated
symbols into native implementations. Neither path calls a model.
For independent counters and waste categories, the
[local facade](adapters/python-compat/README.md#standalone-counters-and-waste-signals)
accepts a supplied counter or a separately started Rust `sdk_046` example.
Independent [Python relevance scoring](adapters/python-compat/README.md#independent-relevance-scoring-python-only)
supports BM25 and a no-model hybrid profile. The adapter also provides
[local parser and cache diagnostics](adapters/python-compat/README.md#local-message-and-cache-diagnostics)
and [message vetoes and observers](adapters/python-compat/README.md#per-message-vetoes-and-local-callbacks).
These helpers do not replace the package or change proxy accounting.

The optional Kompress adapter has its [own lockfile](adapters/kompress-native/Cargo.lock)
and [Apache-2.0 notices](adapters/kompress-native/NOTICE). Its neural checks
are separate from the main test suite and do not establish whole-product
parity.

### Lossless proxy mode

Run `headroom proxy --lossless --mode token` or set `HEADROOM_LOSSLESS=1`.
This disables the proxy CCR store and lossy tool-output transforms.
A client cannot undo that setting with `mode: default` on `/v1/compress`.
For one local compression request, use `mode: lossless` instead of changing
the listener. Existing size, tool, frozen-prefix and recent-tail guards
still apply. JSON compaction preserves data, not whitespace. For text,
logs, config and search results, a shorter fold must expand byte-for-byte
before use. Directory headings require recognized listing commands.
`HEADROOM_LOSSLESS_COMPACTION=off` disables the non-JSON folds.
This mode does not change a separate MCP server or promise wire-identical
HTTP bodies. To skip rewrites, send `x-headroom-bypass: true` on a provider call.

Run the loopback test with an already-built CLI:
`python3 scripts/verify_proxy_046.py target/debug/headroom`.

### Provider wiring and safety boundaries

- **Responses:** HTTP POST and WebSocket GET at `/v1/responses`,
  `/v1/codex/responses`, `/backend-api/responses` and
  `/backend-api/codex/responses`. `/responses` is HTTP-only. Project-prefixed
  forms are supported. WebSocket requests require a provider
  `Authorization: Bearer …`, and `x-headroom-token` when the listener is
  protected. The upstream is always the configured OpenAI base, using TLS
  except on loopback. No request-supplied host or environment key fallback.
  Browser origins default to loopback. Configure comma-separated
  `HEADROOM_WS_ORIGINS` to allow specific origins. Set
  `HEADROOM_OPENAI_WS_FLATTEN_RESPONSE_CREATE=1` only for gateways that
  need top-level fields. The bypass header takes precedence. The first
  data frame has a 60 s deadline. Per-connection history holds at most
  512 producer IDs and protection flags, never their arguments or results.
- **Raw WebSocket:** `/ws` and `/v1/realtime` (including project-prefixed
  forms) use the same authentication, Origin, subprotocol and byte limits
  as Responses, but relay frames without compression or Responses-specific
  beta injection. By default other catch-all upgrades are refused.
  Set **`HEADROOM_PROXY_UPSTREAM`** before router creation to route raw
  upgrades, including those two paths, to one operator-controlled
  `https://` or `wss://` origin (plain HTTP/WS only on loopback).
  This does not redirect HTTP, reserved control routes or the specialized
  Responses endpoints.
  Its path prefix is retained, followed by the raw path and query, with
  any local `/p/{project}` prefix removed. The relay rejects dot
  segments and backslashes, ignores client-supplied destinations, and
  does not follow redirects or forward cookies or the listener token.
  The configured endpoint must itself enforce access to its paths.
  Invalid configuration rejects raw upgrades rather than falling back.
- **Trusted raw WSS:** An explicit `HEADROOM_CA_BUNDLE` adds trust roots
  only for that fixed TLS origin. Use an absolute PEM file (up to 4 MiB).
  WebPKI roots and hostname verification stay enabled. No automatic OS or
  Node trust import, no change to HTTP or Responses trust. Test with
  `python3 -IB scripts/verify_wss.py target/debug/headroom` after a local
  build (Python 3.10+ and OpenSSL; temporary loopback certificates).
- **Native Responses wire mode:** Set `HEADROOM_RESPONSES_NATIVE_WIRE=1`
  for raw HTTP bodies, bare initial WebSocket input, and flat or singly
  wrapped `response.create` frames. It splices only
  eligible output strings of function, local-shell and apply-patch items
  in `input` (or `messages` when `input` is absent). The 512-byte floor,
  retrieval guards, frozen prefix, default four-item tail and local token
  thresholds all apply. Multipart outputs, double or conflicting WS
  envelopes, unknown WS call IDs, encoded HTTP bodies and ambiguous JSON
  pass through unchanged. This mode excludes flattening and orphaned-search
  removal. It is not identical to running
  the upstream native compressor over a pre-selected live delta.
- **Google:** Set `GEMINI_TARGET_API_URL`, `CLOUDCODE_TARGET_API_URL`,
  `ANTIGRAVITY_TARGET_API_URL` and `VERTEX_TARGET_API_URL` separately for
  private gateways (HTTPS, or loopback HTTP). Otherwise the corresponding
  Google services are used. Antigravity client hints select the daily
  endpoint, not the Cloud Code override. `x-goog-api-key` remains a header
  instead of being copied into a URL. The default proxy initiates no extra
  calls. **`HEADROOM_GEMINI_BATCH_CONTINUATION=1` permits additional
  billable `generateContent` requests.** The default is one per eligible
  row. Set `HEADROOM_GEMINI_BATCH_MAX_ROUNDS=2` or `3` for more; only
  1, 2 and 3 are valid. Invalid values disable continuation. Separately,
  `HEADROOM_GEMINI_BATCH_USER_ARRAYS=1` opts in to the supported single
  user JSON string-array profile; ordinary user text remains protected.
  With both switches set and the wire option unset, supported single-part
  array rows now use the release's 12-hex label and compact recovery text.
  Set `HEADROOM_GEMINI_BATCH_WIRE_046=0` for the previous 24-hex label
  and original whitespace. Set it to `1` to restrict handling to
  [one snake-case inline row](docs/compatibility-046.md#gemini-batch-scope)
  or to `extended` to also opt in to multipart user arrays. Unsupported
  batches pass through; the short label cannot retrieve from a shared store.
  The listener registers
  an inline `POST /v1beta/models/gemini-…:batchGenerateContent` and runs
  only on a matching successful `GET /v1beta/batches/{id}` poll. Use the
  same pinned Gemini base, header API key or bearer, project and billing
  scope. No query-key or base override support. Only markers from the
  same row authorize retrieval. No background polling or credential store.
  Like v0.46.0, file batches and results without an in-process context
  (including after a restart) pass through without a continuation.
  The proxy retains original tool text in process memory. Entries are
  eligible for 24 hours; stale ones are removed on the next eligible
  batch request or process exit, not by a background timer. Limits:
  128 jobs, 64 MiB total, 2 MiB create, 4 MiB result inspection, up to
  32 keyed text rows and 8 tool calls per row. Concurrent polls share a
  single continuation. Cached replies still require a fresh, authorized
  successful poll. The 120 s deadline covers all rounds. Rate and budget
  checks apply per turn. Disabled with `--stateless`
  or `--lossless`. See also the library function
  [`gemini_batch::continue_once`](crates/headroom-proxy/src/gemini_batch.rs).
- **Bedrock:** `BEDROCK_TARGET_API_URL` must identify a trusted gateway
  that signs requests after body changes (HTTPS, or loopback HTTP).
  `/model/{id}/invoke`, `invoke-with-response-stream`, `converse` and
  `converse-stream` (under the same model prefix) return
  503 when unconfigured, rather than sending AWS requests to a different
  provider. For local Anthropic-style model listing, optionally supply
  `HEADROOM_BEDROCK_PROFILES_JSON` (one or more ListInferenceProfiles
  pages) or `HEADROOM_BEDROCK_MODEL_MAP` (comma-separated `alias=target`).
  These are metadata only; no AWS credential chain is consulted.
  Converse bodies and binary streams are opaque. Only Invoke bodies are
  candidates for compression. The optional [signing adapter](adapters/bedrock-native/README.md)
  is a separate workspace, off by default, with a Rust 1.94.1 dependency
  floor. The normal workspace and its lockfile do not depend on AWS.
  Only a gateway on literal `127.0.0.1` can receive the local
  `x-bedrock-gateway-token` through this proxy. The adapter translates
  supported AWS EventStream frames into SSE unless explicitly asked
  for `Accept: application/vnd.amazon.eventstream`. Use the authenticated
  **adapter port directly** for its `/v1/models`, `/v1/messages/count_tokens`
  or `/stats` routes. Discovery is restricted to allowlisted profiles.
  Optional STS refresh applies to an assumed role, not source credentials.
  For `/v1/messages`, the [opt-in Claude bridge](adapters/bedrock-native/README.md#optional-claude-messages-bridge)
  requires a loopback signer, independent listener and gateway tokens,
  flags on both processes and `x-headroom-bedrock: messages` on that call.
  Set `HEADROOM_BEDROCK_MESSAGES_PROXY=1` on the proxy and
  `HEADROOM_BEDROCK_NATIVE_MESSAGES=true` on the signer. For selected
  [Converse aliases](adapters/bedrock-native/README.md#optional-operator-pinned-converse-translation)
  additionally set `HEADROOM_BEDROCK_NATIVE_CONVERSE_MESSAGES=true`
  and pin an exact allowlisted Claude target on the signer. Unselected
  calls continue to Anthropic.
- **Neural tool results:** The [Kompress worker](adapters/kompress-native/README.md#opt-in-on-the-rust-http-proxy)
  is off by default. Explicit `HEADROOM_KOMPRESS_NATIVE=1` requires
  absolute paths, a trusted worker SHA-256, verified local assets and
  writable CCR. Add `HEADROOM_KOMPRESS_RESPONSES=1` to include eligible
  Responses HTTP and WebSocket tool results in either wire profile.
  Set `HEADROOM_KOMPRESS_NATIVE_PREFLIGHT=1` only if you want the local
  readiness check before traffic. It runs in the background. While pending
  or on failure, eligible text stays intact. The 20 s request budget is
  unchanged. A passed preflight does not guarantee inference latency. No remote model
  access, hidden activation or new listening socket.

### Reproduce the codec check

Download the pinned data fixture, verify its checksum, then run the local
decoder. The example reads data only; it does not execute upstream code.

```sh
ref=af9f752c802aa9f249aa5be89e10f3f6bccb5623
mkdir -p target
curl -fsSL "https://raw.githubusercontent.com/headroomlabs-ai/headroom/$ref/tests/parity/fixtures/compaction_codec/cases.json" -o target/headroom-cases.json
cargo run --locked -p headroom-core --example verify_046 -- target/headroom-cases.json
```

The adapted verifier, JSON key checks and PathHeading fixture excerpts retain [Apache-2.0](crates/headroom-core/LICENSE-APACHE);
see [NOTICE](crates/headroom-core/NOTICE). The port's own code remains MIT.

## Build

Rust 1.89 or later is required by the locked dependency graph
(`rusqlite` 0.41.1 and `zip` 9.8.1). The declared minimum follows that
graph rather than advertising an unbuildable 1.88 configuration.

    cargo build --release
    # binary at target/release/headroom

## Run

    headroom proxy                     # listen on 127.0.0.1:8787
    headroom proxy --rpm 60 --budget 10 --mode cache
    headroom doctor                    # health check
    headroom savings                   # savings report (shared ledger)
    headroom memory add "lesson"       # memories (SQLite FTS5)
    headroom retrieve <hash>           # print an original from the CCR store
    headroom mcp                       # MCP stdio server

Client wiring (same as Python headroom):

    export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
    export OPENAI_BASE_URL=http://127.0.0.1:8787/v1

### Run an agent through the proxy

Start `headroom proxy` in one terminal. In another, choose a command for
your login method. The overrides apply to the child process only.

    headroom wrap grok                  # xAI API key or Grok login
    headroom wrap codex                 # OpenAI API key
    headroom wrap codex --chatgpt       # ChatGPT login over HTTP
    headroom wrap agy                   # explicit OpenAI gateway only

Use `--port 9000` to select another local listener and `--` to separate
agent arguments, for example `headroom wrap codex --port 9000 -- exec "hello"`.

Grok, Codex and agy launches check the selected loopback listener with a
credential-free `HEAD /health`. Use a trusted, updated local listener; this
check detects configuration mismatches, not the identity of a local process.
These wrappers cannot provide a separate `X-Headroom-Token` and do not
support proxies requiring `HEADROOM_PROXY_TOKEN`. For those proxies use a
client that can send the local token separately from provider authorization.
Never use a proxy token as a provider API key.

Codex uses a temporary HTTP provider. Run it through the wrapper directly.
For Codex, `--print-env` only exports the legacy API base URL and cannot
supply provider options. It is incompatible with `--chatgpt`.

Grok uses separate routes for xAI API keys (`/xai/v1`) and Grok login
(`/grok/v1`). Codex with `--chatgpt` uses the ChatGPT Codex backend
(`/chatgpt`). These HTTP routes have fixed destinations for model
lookups and other auxiliary requests, too. They ignore `--openai-api-url` and
`X-Headroom-Base-URL`. On eligible Responses requests, the proxy
decodes a single zstd body before processing tool outputs. The body limit
applies to both representations. A bypassed, signed or digest-bound body
stays opaque. The three fixed agent routes reject other content codings
except identity with HTTP 415; ordinary proxy routes still relay other
codings unchanged. Grok's Chat Completions fallback is not compressed.
Use the regular proxy, not a fixed-origin listener. Agent-specific routes
do not support WebSocket upgrades or project prefixes.

For Antigravity CLI, explicitly set `AGY_LLM_GATEWAY_URL=https://api.openai.com/v1`
with its matching `AGY_LLM_GATEWAY_API_KEY` and `AGY_LLM_GATEWAY_MODELS`
(comma-separated model IDs). Do not repurpose credentials from other gateways.
The wrapper checks the listener even for `--print-env`. The dedicated
`/agy/v1` route accepts only Chat Completions and model listing on the
OpenAI upstream. Custom gateways and base URL overrides are unsupported.
The wrapper uses the [OpenAI Chat Completions gateway protocol](https://docs.cloud.google.com/gemini/enterprise/docs/ai-developer-tools/connect-enterprise-gateway).
It does not use Google OAuth or the native Gemini protocol.

## Tests

    cargo test --workspace --locked # full unit + integration suite
    python3 scripts/golden.py       # optional Python interop smoke test (after
                                    # cargo test -p headroom-core --test golden)

`cargo test --workspace` runs every crate's suite (core, store, proxy,
mcp, cli). The optional golden script requires a compatible Python install;
it is separate from the pinned codec check. The exact test count grows with the port, so run the command
for the current number rather than relying on a fixed figure.

## Layout

    crates/headroom-core      transforms, detection, codec, markers, tokens
    crates/headroom-store     CCR SQLite store, savings ledger, memory DB
    crates/headroom-proxy     axum proxy: routes, compression, upstream,
                              rate limit, budget, metrics, sessions, SSE
    crates/headroom-mcp       stdio and HTTP JSON-RPC MCP server
    crates/headroom-cli       the headroom binary (28 commands)
