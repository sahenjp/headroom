# Check v0.46.0 compatibility offline

The reference is [headroomlabs-ai/headroom at af9f752](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623).
Use a clean export with executable bits intact, a separate target directory,
and trusted local builds. The gate checks all 2,973 tracked files as a Git
tree before it uses the release's Python policy modules. It reports SHA-256
digests of the supplied binaries for traceability. This does **not** prove
their origin: build them yourself from the corresponding trees.

## Separate listener for one fixed upstream

```sh
headroom native-proxy --listen 127.0.0.1:8787 --upstream http://127.0.0.1:8788
```

This explicit profile forwards HTTP and WebSocket traffic to **one trusted
origin**, not the provider selected from the incoming path. By default
it does not modify request bodies. Only the optional local table and
[archived text](tool-text-046.md) profiles can compact tool results.
The latter persists plaintext and requires an explicit new private
directory. This listener never injects tools, signs,
discovers accounts or chooses an alternative destination. Use only a
destination that should receive the callers' provider credentials.
It accepts HTTPS or loopback HTTP, pins the origin and optional path
prefix, rejects per-request overrides, rewrites Host to that origin, does
not follow redirects and ignores system HTTP proxies. For internal TLS,
`HEADROOM_CA_BUNDLE` may name an absolute PEM file up to 4 MiB. This
adds roots for the fixed destination without disabling name checks.

For ordinary HTTP to a **literal loopback HTTP upstream only**, use
`--rewrite-host false` or `--no-rewrite-host` to send the incoming
listener authority rather than the upstream authority. The latter veto
wins regardless of argument order. Only one canonical listener address
or `localhost` with the listener's port is eligible. The peer must be
local. Connection-nominated Host and WebSocket upgrades are rejected in
this mode. The upstream URL, including any base prefix, is unchanged.
Do not enable preservation if the receiver routes this virtual host to
an unintended service. It cannot be used with the Vertex caller profile.

The listener itself is loopback-only. Set `HEADROOM_PROXY_TOKEN` in the
process environment and send it as `x-headroom-proxy-token` separately
from the real provider authorization. It is never a URL parameter.
For local tests, `--proxy-token TOKEN` overrides the environment for this
listener only. Prefer the environment: command-line secrets are visible
in process lists and shell history. The CLI accepts 1–4096 visible ASCII
bytes, not starting with `--`. The router keeps a SHA-256 verifier. A
dedicated credential takes precedence over a bearer. Neither the active
nor the superseded environment listener bearer is sent to the origin.
The port still authenticates loopback clients, unlike the reference.
A configured listener answers `GET`/`HEAD` SDK reachability probes at
`/api/hello` or `/p/{project}/api/hello` locally, without authentication.

`--strip-internal-headers enabled` (default; also
`HEADROOM_PROXY_STRIP_INTERNAL_HEADERS`) strips all internal headers.
`disabled` is strictly for diagnostics: a literal loopback HTTP peer,
a listener token of at least 16 visible ASCII bytes, no Host preservation
or Vertex. Only one value each of `x-headroom-bypass` or
`x-headroom-no-store` (boolean forms), and `x-headroom-mode`
(`cache`, `token`, `passthrough`) may pass. No exceptions for query,
browser, signed, cookie or upgrade traffic, or connection-nominated
fields. Session, user, project, routing and credential headers remain
private. The release gate compares five local configurations and reports
the stricter policy as a difference, not unrestricted feature parity.

`/healthz` is local; `/healthz/upstream` tests the origin's root health
path. The two listener addresses must have different local ports. Set
`--metrics-require-loopback true` for an additional peer check on scrapes.
Use `--enable-responses-streaming false` to forward Responses SSE without
the telemetry parser. An explicit disable via `--disable-features` or
`HEADROOM_DISABLE_FEATURES` for `openai_responses_streaming` wins even
over `--enable-responses-streaming true`. Durations are positive up to
24 h, request bodies and WS frames up to 128 MiB. The shutdown timeout
bounds draining rather than waiting indefinitely on hung peers.
On the ordinary fixed HTTP path, failures before upstream response
headers use the release's fixed text/plain responses: a timeout is
504, a refused connection or dropped request is 502. An origin's own
error response passes through; neither local error describes the URL.
The test holds a peer until a timeout, then checks the same listener
can serve the next request. It does not simulate a public network.

`GET /rollout/status` returns the local, immutable policy. CLI values take
precedence over the environment. Its `qualification_eligible` field is
about the policy, **not** whole-release parity.

- `--rollout-channel` / `HEADROOM_ROLLOUT_CHANNEL`: `stable` by default
  (also `prod` and `production`), `beta` (`preview`), `canary` (`nightly`)
  and `dev` (`development`).
- `--features` / `HEADROOM_FEATURES` requests features; `--disable-features`
  / `HEADROOM_DISABLE_FEATURES` vetoes them. Names in comma- or
  semicolon-delimited lists are case-insensitive and accept hyphens or
  underscores. A misspelled channel or feature is an error, not a fallback.
- `openai_responses_streaming` controls the observer, not the response
  bytes. `--enable-responses-streaming false` vetoes a request. For
  `native_bedrock` the omitted legacy switch is neutral; explicit
  `--enable-bedrock-native false` vetoes activation. An effective
  Bedrock enablement fails **before binding**. No account is discovered.
- `canary_probe` is an inert registry entry. Below its channel,
  `--unsafe-allow-unstable-features true`
  (`HEADROOM_UNSAFE_ALLOW_UNSTABLE_FEATURES`) permits that probe and
  marks the policy ineligible. It never enables a provider or relaxes
  access checks. The local gate compares 32 exact snapshots with stream
  observations, including the six shared rollout fixture vectors.

The optional `--stats true` profile serves `/stats`, `/stats/events`,
`/stats/timeseries` and `/dashboard` locally. These paths reach the
configured origin when stats are off. Use a dedicated, single-writer
`--stats-path` in a trusted directory. By default the v1 aggregate file
is `native_stats.json` under `HEADROOM_WORKSPACE_DIR` or `~/.headroom`.
An unrecognized ledger is not replaced. Session counts and the 100-event
tail are local to the process. Bounded JSON and SSE observations can be
skipped under pressure; estimates use twelve pinned cards, with unknown
models grouped as unknown and left unpriced. They are not bills.
`--enable-conversations-passthrough false` selects the catch-all instead
of the explicit Conversations method table and sanitized route events.
`--log-level` supports basic level and target filters, not arbitrary
tracing directives. These switches never enable compression or credentials.

For the same profile in a standalone executable, explicitly build
`cargo build --locked --offline -p headroom-cli --example headroom-proxy`.
The resulting `target/debug/examples/headroom-proxy` is **not** the
upstream binary used as the oracle below.

### Client-mode compression policy

The fixed listener applies the v0.46.0 policy selector on three
message endpoints. `--auth-mode-policy-enforcement enabled` is the
default; the CLI overrides `HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT`.
With `disabled` the selected tuning values are the PAYG defaults for all
clients. **This does not disable listener authorization or turn protected
requests into PAYG requests.** In particular, even in this mode the
OpenAI cache-key injector still skips OAuth and subscription traffic.
The raw classifier is a hint, not proof of identity. Unknown and signed
credentials stay subject to the stricter listener guards.

Use `--log-level headroom_proxy::proxy=debug` to inspect the local
`policy_selected` event for POSTs to `/v1/messages`, `/v1/chat/completions`
and `/v1/responses` on that listener. It includes a coarse client class
and policy values, never the raw headers, account, request ID, URL or
body. It is absent at normal verbosity. Selecting a policy does not
install a cache aligner or learning engine. The public
`headroom_core::compression_policy` helpers estimate net edit gain
in input-token units, not money or real-time prices.

After preparing the two trusted builds below, compare the policy events,
bodies and arithmetic on synthetic inputs. For the optional arithmetic
probe each profile directory needs the top-level `libheadroom_core.rlib`,
a single matching `http` rlib and its built dependencies. Supply the same
real compiler used for both builds, not a toolchain shim. Omit the final
three options for a CLI-only comparison.

```sh
python3 -IB scripts/verify_auth_mode_046.py \
  --candidate "$port_target/debug/headroom" \
  --native-proxy "$ORACLE_TARGET/debug/headroom-proxy" \
  --upstream "$PINNED_SOURCE" \
  --candidate-core "$port_target/debug/libheadroom_core.rlib" \
  --native-core "$ORACLE_TARGET/debug/libheadroom_core.rlib" \
  --rustc "$RUSTC_BIN"
```

See also [Anthropic frozen prefixes](cache-control-046.md). The
`native_frozen_prefix` gate separates the numeric boundary and TTL
diagnostics from actual output. Disabling the floor does not permit
overwriting protected tool text here, even when the upstream benchmark
does so.

The full gate includes client policy as `native_client_policy`.
It compares 72 policy events and request bodies across three
routes and CLI/environment precedence. They also exercise default quiet
logging and invalid values. The separate Rust probe compares 780 header
combinations, three policy selections, eight TTL boundaries and 8,100
cost/decision vectors byte for byte. It never prints header values.

### Dedicated Vertex caller profile

For Anthropic on Vertex, `--vertex-caller-project PROJECT` requires an
explicit location. Use `--vertex-region REGION` or set
`HEADROOM_PROXY_VERTEX_REGION`. A flag takes precedence, and the environment
variable alone does not activate Vertex. The selected project and region restrict
**one** listener to the corresponding `https://REGION-aiplatform.googleapis.com`
origin. Do not reuse this listener for generic forwarding. It accepts only
JSON POSTs to
`/v1beta1/projects/PROJECT/locations/REGION/publishers/anthropic/models/MODEL:rawPredict`
and `:streamRawPredict`, optionally `alt=json` or `alt=sse` respectively.
Use a plain Claude identifier, optionally suffixed with `@YYYYMMDD`.
The envelope must include `anthropic_version` and omit `model`. The body
is not reserialized; the hard limit is the smallest of 2 MiB, the global
limit and an explicit `--compression-max-body-bytes` if set.

Send your **own** provider bearer separately from the listener token.
This is not ADC: `--enable-vertex-native true` is rejected. No custom
trust roots, Host preservation, remote compression, upgrade, redirect following,
fallback, remote health probe or account discovery. Real provider calls
may be billed.

The listener sends and returns one request ID: a single safe caller ID
(up to 128 ASCII letters, digits, dots, underscores or hyphens), otherwise
a fresh UUIDv4. The provider cannot override it. Both verbs accept one
`Accept` field. For streaming, repeated `Accept` fields support
`text/event-stream`, `application/json` and `*/*` with optional weights.
Streaming also passes `Cache-Control` directives `no-cache`, `no-store`
and `max-age=0`, and `Pragma: no-cache`. These extra fields are limited
to four values per name, each up to 256 bytes. Invalid groups and
fields nominated by `Connection` are dropped.

The fixture-only option `--vertex-loopback-fixture` instead requires
`http://127.0.0.1:PORT` or `http://[::1]:PORT` and permits only synthetic
`fixture-only.*` bearer values. This prefix is rejected at real origins.

For **synthetic loopback fixtures only**, combine that option with
`--compression --compression-mode tables-046` and a separate
`HEADROOM_PROXY_TOKEN` of at least 16 visible ASCII bytes. This is a
narrow, reversible slice of Vertex live-zone compression. The fixture
supports `claude-3-5-sonnet@20240620` or `@20241022`, version
`vertex-2023-10-16`, and one final tool result with a compact JSON
array of uniform integer/string records. A matching empty-input call
and plain user prompt may precede it. Unknown fields, protected headers,
frozen history and non-empty `HEADROOM_LIVE_ZONE_DISABLE_ARMS` skip
rewriting. Inputs over 192 KiB are never edited. Admission limits still apply.

The listener only splices a shorter table if decoding and re-encoding
restores the original tool string exactly. All other bytes stay intact.
No cross-request storage, removal markers, summarization or recovery
endpoint is used. Remote Vertex remains uncompressed. This is not full
`live_zone` support.

To reproduce the **offline** comparison, build the two binaries below.
In a second, disposable copy of the pinned source, put
[the test runner](../scripts/vertex_oracle_046.rs) in
`crates/headroom-proxy/src/bin/vertex_oracle_046.rs` and build with
`cargo build --locked --offline -p headroom-proxy --bin vertex_oracle_046`.
Leave the original reference checkout pristine. From the port, run:

```sh
python3 -IB scripts/verify_vertex_046.py "$PINNED_SOURCE" \
  "$ORACLE_TARGET/debug/headroom-proxy" "$VERTEX_ORACLE" \
  "$port_target/debug/headroom"
python3 -IB scripts/verify_vertex_tables_046.py "$PINNED_SOURCE" \
  "$VERTEX_ORACLE" "$port_target/debug/headroom"
```

`VERTEX_ORACLE` is the path to that runner. The stock CLI supplies
native rejection responses and a transparent reference. The runner
uses the official library's `StaticTokenSource` with a local fixture
for successful native calls. The table check compares request bytes
and uses the pinned Python decoder to restore each changed payload.
No live accounts or ADC are tested.

### Optional fixed-origin metadata interceptor

The v0.46.0 **master switch** and **mode** have different effects. In
the fixed listener, `--compression --compression-mode off` enables
request admission and metadata changes, not live-zone compression.
The port rejects `live_zone` rather than silently passing it through.
With the master switch off, selecting a smaller compression buffer alone
does not enable any rewrites. The environment equivalents are
`HEADROOM_PROXY_COMPRESSION=true` and `HEADROOM_PROXY_COMPRESSION_MODE=off`.

- Only JSON POSTs to `/v1/messages`, `/v1/chat/completions` and
  `/v1/responses` qualify. Set `--compression-max-body-bytes 1MiB` to
  cap them independently. Larger inputs receive HTTP 413, including
  chunked uploads. The listener's hard body limit always wins if lower.
- For eligible bodies the listener removes trailing Anthropic `[1m]`
  model suffixes. On eligible OpenAI requests it can derive
  `prompt_cache_key` from the model, system/instructions and tools.
  Nonempty caller keys win. This can reserialize JSON. No key is
  injected for recognized OAuth/subscription clients. Anonymous
  requests to the trusted fixed origin use the upstream PAYG rule.
  Edits are skipped for signed, encoded, ambiguous or bypassed traffic
  and for bodies above 2 MiB. Use `x-headroom-bypass: true` to preserve
  the body without bypassing authorization or size checks.
- To retain beta headers across calls, send a distinct
  `x-headroom-session-id` with a provider credential. The listener
  strips that session ID. It unions caller-provided beta tokens only
  within a hashed provider, credential, tenant and session scope.
  There is no IP-based fallback. Up to 1,000 entries live in process
  memory with bounded token lists. Use `--beta-header-sticky disabled`
  or `HEADROOM_PROXY_BETA_HEADER_STICKY=disabled` to turn this off.
- `native_interceptor_off` compares synthetic requests and responses,
  including limits, model normalization, cache metadata and beta
  unions. It does not prove equivalence for all header shapes, profile
  discovery, other modes or provider-side cache effects.

### Optional local table subset

```sh
headroom native-proxy --listen 127.0.0.1:8787 \
  --upstream http://127.0.0.1:8788 \
  --compression --compression-mode tables-046
```

This port-specific mode requires an **explicit master switch** and a
**literal loopback upstream**. It keeps off-mode admission, metadata and
integrity guards. It is **not** an alias for native `live_zone`. Use a
trusted local receiver that understands the quoted CSV-schema format:
rewriting a tool result can change a model's answer even when its data
is recoverable. It makes no additional network calls and stores no rows.

- The only candidate is the final plain Chat tool result following at
  most 32 plain text messages, a sole Responses `function_call_output`,
  or a sole Anthropic user `tool_result` block. Only simple envelopes
  are recognized, with `gpt-4o` (also the synthetic Messages fixture)
  or `claude-3-5-sonnet-20241022` (Messages only). Unknown fields,
  parallel Chat choices, frozen cache controls and user text do not
  enter the table path. The previous metadata rules still apply.
- The request limit for this transform is 192 KiB. The slot must hold
  512 bytes to 128 KiB of compact or two-space pretty JSON in the
  encoder's normal forms: two to 2,048 records, at most 16 identical
  ordered column names, ASCII letters, digits or underscores in names,
  signed 64-bit integers and control-free strings only. Keys are at most
  64 bytes and string cells at most 4,096 bytes.
- The port re-decodes the **actual JSON-quoted** table before accepting
  it. Row order, keys, types and numeric spelling must round-trip. The
  slot must shrink both in bytes and by the local token estimate. Input
  formatting is not retained. Neither provider tokenization nor savings
  on a live bill are established.

After building the binaries below, run this separate offline comparison:

```sh
python3 -IB scripts/verify_tables_046.py \
  --candidate "$port_target/debug/headroom" \
  --native-proxy "$ORACLE_TARGET/debug/headroom-proxy" \
  --upstream "$PINNED_SOURCE"
```

It checks whole forwarded request bodies on all three routes. Of 55
synthetic cases, the raw default preserves all 55 and 33 changed table
bodies match native byte-for-byte. The optional profile matches 52/55
native `live_zone` bodies overall. Three deliberate differences remain:
a user prompt, an unrecoverable log summary and an explicit bypass on
an unknown model. The latter also differs in off mode. All 18 additional
negative cases retain their original tool strings. These bounded checks
do not replace or relax the complete release gate.

## Reproduce the gate

Linux x86-64, recent Rust for the upstream AWS dependencies, Python 3.12,
OpenSSL, and a preloaded Cargo cache are needed for this recipe. Prepare
the [hash-locked SDK environment](../adapters/python-compat/README.md#inspect-the-pinned-sdk-surface)
separately. For the Gemini handler probe also supply a new isolated target
directory and the two matching wheels from the [hashed add-on lock](../scripts/gemini_batch_046_requirements.txt).
Run from this port's repository root. None of these commands downloads
dependencies, launches real sign-in or calls a cloud service.

```sh
set -eu
# Absolute paths, outside both source trees. SDK_PY is the venv interpreter.
# RUSTC_BIN is the matching compiler itself (e.g. rustup which rustc), not a shim.
: "${RUSTC_BIN:?}"
: "${PINNED_SOURCE:?}" "${ORACLE_TARGET:?}" "${SDK_PY:?}"
: "${GEMINI_EXTRAS:?}" "${WHEELHOUSE:?}"
"$SDK_PY" -Im pip install --no-index --find-links "$WHEELHOUSE" \
  --no-deps --require-hashes --only-binary=:all: --target "$GEMINI_EXTRAS" \
  -r scripts/gemini_batch_046_requirements.txt
port_target="$PWD/target"
(
  cd "$PINNED_SOURCE"
  export CARGO_TARGET_DIR="$ORACLE_TARGET"
  cargo build --offline --locked -p headroom-core
  cargo build --offline --locked -p headroom-proxy --bin headroom-proxy
  cargo test --offline --locked -p headroom-proxy --test sse_framing \
    --test sse_anthropic --test sse_openai_chat --test sse_openai_responses
)
export CARGO_TARGET_DIR="$port_target"
cargo build --offline --locked -p headroom-core
cargo build --offline --locked -p headroom-cli --bin headroom
cargo build --offline --locked -p headroom-core --example verify_046 --example sdk_046
cargo test --offline --locked -p headroom-proxy --test sse_contract_046 \
  --no-run --message-format=json > "$port_target/contract-build.jsonl"
contract=$(python3 -I -c '
import json,sys
events = map(json.loads, sys.stdin)
print(next(e["executable"] for e in events if e.get("executable")
           and e.get("target", {}).get("name") == "sse_contract_046"))
' < "$port_target/contract-build.jsonl")
python3 -I -B scripts/compat_046.py \
  --candidate "$port_target/debug/headroom" \
  --upstream "$PINNED_SOURCE" \
  --native-proxy "$ORACLE_TARGET/debug/headroom-proxy" \
  --python "$SDK_PY" --sse-contract "$contract" \
  --codec "$port_target/debug/examples/verify_046" \
  --sdk-example "$port_target/debug/examples/sdk_046" \
  --gemini-extras "$GEMINI_EXTRAS" \
  --candidate-core "$port_target/debug/libheadroom_core.rlib" \
  --native-core "$ORACLE_TARGET/debug/libheadroom_core.rlib" \
  --rustc "$RUSTC_BIN"
```

### Gemini batch scope

With all four batch switches unset, the ordinary proxy supplies the
implicit `user` role on a single keyed inline row containing just one
plain text part, no system instruction and no tools (or an empty tools
list). The request is serialized as compact JSON; the text is not
changed. This does not enable compression, storage or generation. File
inputs, explicit roles, multipart text, lossless mode and frozen prefixes
are excluded from the role fix.

A separate, **non-default** array profile requires
`HEADROOM_GEMINI_BATCH_CONTINUATION=1` **and**
`HEADROOM_GEMINI_BATCH_USER_ARRAYS=1`. Each additional request may be
billable. The limit is one per eligible row unless the operator sets
`HEADROOM_GEMINI_BATCH_MAX_ROUNDS=2` or `3`.

For **formatting only**, set `HEADROOM_GEMINI_BATCH_WIRE_046=format`.
This separate profile fills an omitted user role, joins plain text parts
with LF and normalizes a textual `systemInstruction` to one part without a
role. Joining parts can change the prompt. It accepts a bare
`batch.input_config.requests.requests` envelope of up to 32 uniquely
keyed rows, each with a single user turn. Unsupported rows leave the
whole body unchanged, as do file inputs, lossless and frozen-prefix mode.
This profile never starts a continuation, even with the two switches
above. It adds no tools, compression or retrieval storage. It does not
change the default or reproduce unsolicited upstream generation.

With those two switches and `HEADROOM_GEMINI_BATCH_WIRE_046` unset, a
supported single-part user-array batch now uses the release's 12-hex
label and native tool description. Each target must first qualify
under the previous full-key compression and savings checks. The first
turn retains the input string; the recovery uses compact JSON and the
release's `original_item_count` of zero, not the actual record count.
Pure model history keeps its previous contract. For the older array
format (24-hex label, original whitespace and actual count), set the
wire option to `0`.

`HEADROOM_GEMINI_BATCH_WIRE_046=1` narrows handling to a strict profile:
unsupported inputs pass through without falling back to generic compression.
The selected form has a single `batch.input_config.requests.requests`
row with only `metadata.key` and `request.contents`, optionally empty
`request.tools`. It has one user turn and one text part containing a JSON
array of strings. A short visible marker can match only that bound
original request and row; it is not a shared database key. The retained
original and forwarded content have separate SHA-256 bindings.

The two-switch array and `HEADROOM_GEMINI_BATCH_WIRE_046=extended`
profiles accept up to 32 keyed rows, including a bounded `display_name`
on the batch. Each compacted row has one user turn (role may be omitted)
and a JSON string array up to 128 KiB. Only `extended` opts in to
joining up to 512 user text parts with LF before checking eligibility.
Optional textual `systemInstruction` (up to 16 KiB) can carry
the system role. The selected shapes support empty `googleSearch` and
`codeExecution` configurations and a single unambiguous declaration
group. Short plain siblings (up to 256 bytes, no system text) are not
retrieval targets. At least one array must qualify. Ambiguous aliases,
unknown profiles and unsafe shapes pass through. One recognized
retrieval per row per round is allowed, up to the existing opt-in limit
of three rounds. Each additional generation can be billable.

The two-switch and extended array profiles admit these optional fields
alongside the required row `metadata.key`:

- Either `label` or `test_label`: `example`, `control`, `treatment`,
  `positive`, `neutral` or `negative`.
- `split`: `train`, `validation` or `test`.
- `fold`: an integer from 0 to 9. `synthetic`: a JSON boolean.

These are a local allowlist, not a Google schema. The original and
forwarded submissions, including annotations, stay in memory while
pending. Never put secrets in metadata. The upstream may return just
the key or echo the annotations. Only the key identifies the row, and
none of this metadata is copied into a continuation. Unknown fields,
free-form annotation values, both label spellings, duplicate JSON
keys or duplicate row keys leave the whole create or poll unmodified.

On a synthetic peer, the original 12 creates, 12 reverse-order final
polls and 17 continuation requests are still compared with the release.
A key-only reply to a labeled row and an echoed, reordered three-row
batch add two creates, two polls and three continuations, bringing
the totals to 14, 14 and 20.

The optional Gemini probe separates four comparisons:

- **Zero configuration.** The pinned Python handlers use their normal
  pipeline; only the Gemini origin points to a local peer. Parsed JSON
  matched on 10/13 creates and 12/13 final polls before the omitted-role
  correction. The historical probe asserts the previous omitted-role
  difference and is not an acceptance check for this change. Separate
  user text parts and system role/parts are still preserved. For a
  retrieval never issued by the proxy, the release
  sends one additional request with a missing-entry error; Rust sends
  none and preserves the poll.
- **Opt-in arrays.** For the configured Python array pipeline, the two
  switches alone now match both create payloads and the continuation
  JSON for the 200-record lifecycle, as does strict mode. The explicit
  legacy option still recovers all 200 records with original whitespace.
  File forwarding and post-restart raw polls are checked separately.
- **Native matrix.** The extended profile with three rounds matches all
  14 creates, 14 final polls and 20 continuation payloads above. With
  only the two switches, 13/14 creates, 12/14 final polls and 17/20
  continuations match. Rust leaves multipart arrays alone and the
  one-round cap prevents two additional turns. The probe checks each
  of these differences, not only totals.
- **Create errors.** With automatic retries disabled in the Python
  reference and the two switches on in Rust, both handlers return
  matching status, body bytes, Content-Type and Retry-After on 21 cases.
  Seven malformed JSON bodies, six non-object values and two invalid
  UTF-8 bodies produce local 400s. Two complete submissions interrupted
  before response headers return 500s. Four provider responses (400,
  429, 500 and 503) pass through. The peer sees exactly six creates,
  no retries and no continuations. Run just this comparison by adding
  `--errors-only` to `verify_gemini_batch_046.py`.

The fixed error envelopes do not require the array switches. They apply
to recognized model batch creates with one `application/json` content
type, a body up to 16 MiB and no origin override. A `Content-Encoding`
header, even `identity`, keeps the request body on the passthrough path.
A valid but ambiguous body such as duplicate JSON keys is not a syntax
error. Bypasses and immutable requests retain their existing behavior.
The pre-header 500 covers the snake-case inline request list, not file
jobs or polling. Interruption after headers, larger-body limits and the
release's default retry policy are outside this comparison. The proxy
does not replay a create that may already have reached the provider.

`gemini_inline_orchestration` remains different. No comparison above
establishes byte equality of HTTP headers or parity for all batch shapes.
The upstream registry is process-local;
passing a result through after restart is not a failed recovery. This
test does not establish file processing, equal cache capacities or live
cloud access. If omitting these add-ons, omit the two variables, pip step
and `--gemini-extras` flag: this row stays unverified.

### Optional helper checks

The SDK example is an optional local probe for selected estimator and
waste vectors plus seven parser and seven cache-detector inputs. It is
not a replacement for the full Python package. Its result
appears under `python_bridge.local_examples`. A missing example is reported
as unverified; none of its counts changes the native export inventory.
The independent Python BM25 and no-model hybrid scorer checks read
literal inputs from the pinned test AST without running that test module.

The optional native-core probe uses the same Rust compiler to build two
temporary harnesses. It checks the 53 pinned TextCrusher, log and diff
cases against the current no-store Rust reference, comparing the actual
bodies and public result fields. Older captured outputs can differ from
the native reference; the standalone script reports such drift separately.
Do not run this with third-party binaries or untrusted libraries.
The isolated [TextCrusher preview](../adapters/text-crusher-046/README.md)
has a supplemental 6-capture and 512-generated-input differential.
It neither replaces nor increases the default-core score.

The default independent core now ranks bounded non-CJK prose using
UTF-8 byte budgets, sentence relevance and global word trigrams. It
keeps its previous bigram fallback for CJK instead of loading another
dictionary. One of the six pinned prose cases still has different
token counts; matching its body is not matching its complete result.
The larger multilingual diagnostic set also has selection differences.

Keep these three entry points separate:

- The Rust library returns an extractive preview. It does not store an
  original or authorize forwarding.
- In the pinned native proxy, the five plain samples across Chat,
  Anthropic and Responses keep their tool text even in `live_zone`
  without a cached neural model. The fixed-origin port does not invoke
  the preview for them either.
- The ordinary stateful proxy can shorten eligible plain tool text.
  It requires a smaller result including the marker, verifies that
  the exact original is retrievable (without recording a user read),
  and preserves errors and
  ambiguous or protected content. This is a separate recovery check.

To exercise those paths with the same trusted builds as the gate:

```sh
PATH="$(dirname "$RUSTC_BIN"):$PATH" python3 -IB scripts/verify_prose_046.py \
  --candidate "$port_target/debug/headroom" \
  --native-proxy "$ORACLE_TARGET/debug/headroom-proxy" \
  --upstream "$PINNED_SOURCE" \
  --reference-rlib "$ORACLE_TARGET/debug/libheadroom_core.rlib" \
  --candidate-core "$port_target/debug/libheadroom_core.rlib"
```

Log comparison uses `LogCompressor::compress()`, a preview without a
store or retrieval marker. `DiffCompressor::compress()` and
`compress_with_stats()` now render no-store v0.46.0 previews as well,
including file and hunk selection, context elisions, normalized headers
and legacy MD5-derived hints on eligible results. This is **not** a
valid patch or proof of recovery. `min_compression_ratio_for_ccr`
defaults to 0.8 in `DiffCompressorConfig`; when building a literal config
supply it or use `..Default::default()`. Storage-backed callers instead request
`compress_for_ccr()` and must persist the exact original before publishing
its marker. The proxy and MCP preserve their local SHA-256 identities;
a reference capture's legacy MD5 hint does not become a trusted lookup.
The direct comparisons do not cover every selection heuristic.

The JSON report separates **pass**, **different**, **reference_only**,
**unverified** and **error**. Exit 1 means a known difference or missing
proof, exit 2 means a broken check or invalid setup. Missing optional
inputs do not turn into a pass. No automatic sign-in or production traffic
is used to fill the gaps. Exit 0 is reserved for every required contract
passing; the present offline-only suite cannot assert live eligibility.

The native comparisons use two local executables and a synthetic peer.
They inspect methods, paths, repeated query fields, request and response
bytes, duplicate headers, credential separation, health probes, cold
counters and Responses SSE observations with the parser on and off.
Option names are a separate inventory, not behavioral evidence. Python
exports are fingerprinted by name, signature and result fields, then
classified separately from tested bridge calls. The cache-planning
bridge replays selected inputs from hash-checked OpenAI, Anthropic and
Google test files. It neither runs the entire upstream suites nor writes
to a provider cache. Delegated Python code,
estimator counts, offline provider mocks and successful fixture replays
do not establish full release compatibility.
