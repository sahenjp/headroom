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
  `POST /v1/responses` + `/v1/codex/responses` (OpenAI Responses API)
- compresses large tool outputs in request bodies; SSE responses stream
  through untouched (with usage observation); fail-open on any error
- rate limiting (RPM/TPM sliding window), USD budget check (hourly/daily/
  monthly), Prometheus `/metrics`, cache-mode session prefix freezing
- `GET /livez`, `GET /readyz`, `GET /stats`, `POST /v1/retrieve`,
  `GET /v1/retrieve/{hash}`, catch-all passthrough
- `POST /v1/compress` (compress an arbitrary request body),
  `GET /v1/retrieve/stats` (store retrieval counters),
  `GET /favicon.ico` (quiet 200 for browser clients)
- optional listener auth via `HEADROOM_PROXY_TOKEN` (clients send
  `Authorization: Bearer <token>`)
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
`--mcp-port` (native Streamable HTTP MCP transport), `--protect-tool-results`
/ `HEADROOM_PROTECT_TOOL_RESULTS` (bare/truthy value protects all tool
results; a comma-separated tool list like `Bash,gh` protects only those
tools; `false`/`0` disables), `headroom install apply --env KEY=VALUE`
(repeatable extra `Environment=` lines in the systemd unit, escaped and
validated), `headroom wrap --1m` (Claude 1M-context beta), and
`HEADROOM_PROXY_TOKEN` / `HEADROOM_MODEL_ROUTER_ENABLED` /
`HEADROOM_MODEL_ROUTES` / `HEADROOM_CCR_TTL_SECONDS` as above.

**Documented deviations** (deterministic Rust replacements for ML/network
features): Kompress (ModernBERT ONNX) -> TextCrusher; trafilatura HTML
extraction -> heuristic extraction; litellm pricing -> built-in price table
with the same $3/1M fallback; bundled tool binaries (difft/scc/ast-grep) ->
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

The evidence below uses local fixtures and mock upstreams. It does not
require a live proxy, provider credentials, or a global Python installation.

| Area | Covered here | Boundary |
| --- | --- | --- |
| CSV-schema ([#5094](https://github.com/headroomlabs-ai/headroom/pull/5094)) | Strict decoder including ordered buckets, nested tables, dictionaries, and JSON wrappers. The encoder and factoring step verify types, number tokens and key order by decoding the actual candidate. All 193 pinned cases match, including 43 exact reversals. | The local encoder emits flat or dotted tables only. It can decline ambiguous keys or conflicting key order instead of emitting every upstream shape. This is JSON-value fidelity, not preservation of whitespace. |
| Transform safety | Exact repeated lines, reversible grep headings, preservation of numeric counters, multiline quoted YAML and block contents. File reads are not turned into dedup pointers. | These are core helpers. The gateway’s lossless mode is for verified JSON arrays, not every transform. ANSI cleanup is presentation-only. No directory-listing PathHeading or neural Kompress pipeline. |
| CCR replay | Proxy and MCP tests cover stored originals, opaque leaves, pretty-printed JSON and missing stores. The proxy also checks write failures and eviction within the same request. A failed save does not authorize a replacement pointer. | TTL and normal capacity eviction still apply after the response. No provider-side batch continuation engine. |
| HTTP proxy | Numeric vendor base versions, alias and project query strings, original encodings on raw fallback, ambiguous JSON passthrough, content-length regeneration and 6to4 override filtering. | Provider-specific routing is limited to the endpoints above. No transparent Bedrock model discovery, Gemini batch adapter or Copilot subscription routing. |
| OpenAI Responses | HTTP function outputs follow call IDs, configured exclusions, shell-read guards, cached prefix and recent-tail protection. | String outputs only. No Responses WebSocket or Kiro-specific savings attribution. |
| SSE and accounting | CR / LF / CRLF, fragmented UTF-8 and BOM, compact data fields, distinct Anthropic / OpenAI cache accounting, unchanged forwarded bytes. | One JSON object per data line. Observation skips malformed or over-1-MiB lines without truncating the stream. |
| MCP | Local stdio dispatch, mock HTTP transport, protected reads, store-backed compression, and `HEADROOM_MCP_STATS=off` for both tool discovery and calls. | No desktop app installation or client-cache management. |
| Savings | Built-in Fable and Mythos input estimates follow [the pinned provider table](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/providers/anthropic.py). | Estimates only, not a live tariff or invoice. No LiteLLM registration or full replay-pricing engine. |

Python-only framework integrations (for example ASGI middleware and LangChain
message adapters), editor extensions and the upstream ML runtime are outside
this Rust workspace. This table is not a claim of whole-product parity.

### Reproduce the codec check

Download the pinned data fixture, verify its checksum, then run the local
decoder. The example reads data only; it does not execute upstream code.

```sh
ref=af9f752c802aa9f249aa5be89e10f3f6bccb5623
mkdir -p target
curl -fsSL "https://raw.githubusercontent.com/headroomlabs-ai/headroom/$ref/tests/parity/fixtures/compaction_codec/cases.json" -o target/headroom-cases.json
cargo run --locked -p headroom-core --example verify_046 -- target/headroom-cases.json
```

The adapted verifier and JSON key checks retain [Apache-2.0](crates/headroom-core/LICENSE-APACHE);
see [NOTICE](crates/headroom-core/NOTICE). The port's own code remains MIT.

## Build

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
