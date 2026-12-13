# Optional Bedrock signing adapter

This **separate process** re-signs requests after Headroom has prepared their
final body. It uses the official `aws-sigv4` HTTP signer, service `bedrock`,
and the AWS signing dependencies pinned by
[Headroom v0.46.0](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/Cargo.lock).
It is not started or built by the normal proxy. Its independent Cargo workspace
and lockfile require Rust **1.94.1 or later**; the default workspace's compiler
requirement does not change.

From the repository root:

```sh
cargo test --locked --manifest-path adapters/bedrock-native/Cargo.toml
cargo build --locked --release --manifest-path adapters/bedrock-native/Cargo.toml
```

Tests use synthetic in-memory credentials and local mock providers only.
A deterministic fixture checks signing at a fixed instant. The optional
composition tests also launch a trusted local build of the CLI, verify
both auth boundaries, check the compressed payload's SHA-256 at the mock
and compare binary streams and Claude Messages JSON/SSE. Other tests
exercise the AWS SDK's AssumeRole provider against a loopback XML mock,
credential rotation, signature and token isolation, paginated discovery,
counting and fragmented EventStream frames (including malformed input).
The Messages tests make real HTTP calls through the authenticated adapter
to a second loopback server. They check the signed request body, alias and
region restrictions, disjoint usage buckets, and sanitized errors.

```sh
cargo build --locked -p headroom-cli
HEADROOM_TEST_PROXY_BINARY="$PWD/target/debug/headroom" \
  cargo test --locked --manifest-path adapters/bedrock-native/Cargo.toml -- --include-ignored
```

If using another Cargo target directory, adjust the binary path. These
tests do not verify a live AWS account, model entitlement or billing.

## Deployment boundary

This adapter uses the credentials of its operator. Every successfully
authenticated caller can spend that account's quota on the allowed models.
Use a least-privilege AWS identity restricted to the required models and
operations. Run it only on a trusted machine. Keep the listener on loopback,
do not publish or tunnel its port, and never give the AWS secret to a client.

Inject these variables into **only the adapter process** using your secret
manager or service supervisor. Do not commit keys, put them on a command
line, or reuse a proxy or AWS secret as the gateway token.

| Variable | Required value |
| --- | --- |
| `HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE` | Exactly `true`; otherwise startup is refused. |
| `HEADROOM_PROXY_BEDROCK_REGION` | Explicit AWS region, e.g. `us-east-1`, unless supplied by flag. |
| `HEADROOM_BEDROCK_NATIVE_MODELS` | Comma-separated exact model or profile IDs, not wildcards. |
| `HEADROOM_BEDROCK_NATIVE_GATEWAY_TOKEN` | A separate, random, high-entropy token of at least 32 printable non-space ASCII characters. |
| `HEADROOM_BEDROCK_NATIVE_ACCESS_KEY_ID` | Explicit AWS key ID. |
| `HEADROOM_BEDROCK_NATIVE_SECRET_ACCESS_KEY` | Explicit AWS secret. |
| `HEADROOM_BEDROCK_NATIVE_SESSION_TOKEN` | AWS session token when using temporary credentials; omit otherwise. |

Start `adapters/bedrock-native/target/release/headroom-bedrock-native` after
configuration. It listens on **127.0.0.1:8789**. No AWS request is made at
startup. The only production destinations are fixed regional AWS HTTPS
hosts. The adapter does not use ambient HTTP proxies, follow redirects or
accept endpoint overrides. VPC and FIPS host overrides are unsupported.

### Signer startup options

The standalone `headroom-bedrock-native` executable accepts a restricted
subset of the [v0.46.0 proxy flags](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/crates/headroom-proxy/src/config.rs#L533-L584).
These options do **not** enable Bedrock on the fixed-origin proxy.
Use `--help` without credentials. A flag overrides the matching environment
variable. Unknown or repeated flags now fail startup rather than being ignored.

* `--bedrock-region` selects the signing region instead of
  `HEADROOM_PROXY_BEDROCK_REGION`. One of the two is required. No default
  region, profile or ambient AWS credential source is inferred.
* `--bedrock-endpoint` or `HEADROOM_PROXY_BEDROCK_ENDPOINT` can **assert**
  the exact HTTPS origin derived from the region, with or without a trailing
  slash. For example, `https://bedrock-runtime.us-east-1.amazonaws.com`
  matches `us-east-1`. The assertion never changes the destination.
* `--bedrock-validate-eventstream-crc` or
  `HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC` accepts only `true`.
  An explicit `false` now fails startup. Decoded streams still validate
  both CRCs; binary passthrough still preserves the original bytes.

### Optional AssumeRole

Set `HEADROOM_BEDROCK_NATIVE_ROLE_ARN` to an IAM role ARN matching the
configured region's partition. The official AWS SDK uses the explicit
source credentials above to call regional STS on demand. Concurrent
requests share one refresh; sessions with 60 seconds or less remaining
are refreshed before signing. A failed refresh does not authorize a request
with stale credentials or fall back to the source identity. Without the ARN,
the adapter signs with the explicit source credentials directly.

The adapter never loads profiles, SSO or instance metadata. Rotate **source**
credentials yourself and restart before a temporary source session expires.
This intentionally narrows the credential sources available in the
[upstream Rust proxy](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623/crates/headroom-proxy/src/bedrock).

## Wire contract

Use POST to `/model/{model_id}/{action}` for inference. Percent-encode
any slash in a model/profile ID as `%2F`. Set the **request-specific**
`x-bedrock-gateway-token` header to the local gateway token. Never put it in a
URL or a client's global headers. Browser-originated requests are rejected.
The adapter does not forward that header, cookies, caller authorization,
old signing headers or proxy tokens. It signs the final bytes with a fresh
payload checksum and does not retry or follow redirects.

* For `invoke` and `invoke-with-response-stream`, point the normal Headroom
  proxy's `BEDROCK_TARGET_API_URL` at `http://127.0.0.1:8789` **only when you
  trust that local port and process**. Send the gateway token on those calls
  only. Use token mode if you want eligible Claude tool results compressed.
  The proxy's own authentication, if configured, remains independent.
* The same configured gateway handles `converse` and `converse-stream`.
  These are signed as supplied, not compressed. The proxy forwards the
  signer token on these four operations only when its Bedrock gateway
  host is exactly `127.0.0.1`. The only other supported path is the
  explicitly selected Messages bridge below. Unrelated forwarding paths
  strip this token. Never send it to an older generic proxy.

### Streaming and usage

For both streaming operations, unencoded AWS EventStream responses default
to **server-sent events**. Set `Accept: application/vnd.amazon.eventstream`
explicitly to retain the original binary bytes. Other content types and
encoded responses pass through. The official Smithy decoder validates both
CRCs. Frames are bounded to 32 MiB and headers to 128 KiB. The SSE adapter
decodes wrapped InvokeModel chunks or direct JSON, handles fragmented
frames, skips unknown event kinds and reports invalid frames or AWS
exceptions as sanitized stream errors rather than a successful completion.

### Explicit JSON Invoke stream

On `/model/{id}/invoke-with-response-stream`, use one each of `Content-Type:
application/json`, `Accept: text/event-stream` and `X-Amzn-Bedrock-Accept:
application/json` for the strict JSON conversion. The signer still sends
binary Accept upstream. A 200 EventStream response must unambiguously
advertise `X-Amzn-Bedrock-Content-Type: application/json` and have no
encoding, integrity or cache override. Otherwise the body stays raw.

The selected stream expects a Smithy `chunk` event with JSON content and a
[PayloadPart](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_PayloadPart.html)
containing a single base64 `bytes` member. This subset supports JSON data,
up to 1,000,000 decoded bytes in a 2,000,000-byte envelope per event. CRC
and shape checks precede each SSE emission, not the end of the HTTP body.
After committing to SSE, malformed or incomplete frames end with one
redacted stream error; previous events cannot be retracted. Select binary
Accept for exact original bytes, even for a corrupted stream. Legacy
negotiation, Converse and the Messages bridge are independent.

## Direct adapter routes

Call these routes on **127.0.0.1:8789 directly**, with the same request-only
gateway token. The main proxy has its own model catalog and never routes
these metadata or counting requests to the signer. Never configure the
token as a default header on a generic client.

* `GET /stats` exposes process-local response and failure counts, input,
  output and cache token totals and the last recognized stop reason.
  Accounting is best effort, not a billing ledger. For native `/model`
  requests only the first 1 MiB of non-streaming bodies is buffered for
  observation; larger bodies pass through without JSON telemetry.
* `GET /v1/models` and `GET /v1/models/{id}` use normalized Claude IDs
  from the allowlist by default. The catalog supports `before_id`,
  `after_id`, `limit`, dated aliases and the `[1m]` suffix.
  Set `HEADROOM_BEDROCK_NATIVE_DISCOVERY=true` to request signed
  [ListInferenceProfiles](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_ListInferenceProfiles.html)
  for active system-defined profiles, restricted to the allowlist. Results
  cache for five minutes. A refresh is bounded to 30 seconds, 32 pages,
  100 entries and 2 MiB per page. `HEADROOM_OFFLINE=1` disables this
  discovery call, not inference, STS or explicitly enabled token counting.
* `HEADROOM_BEDROCK_NATIVE_COUNT_TOKENS=true` enables
  `POST /v1/messages/count_tokens` for supported Anthropic model IDs.
  The adapter maps the allowlisted Claude profile to its foundation model
  for AWS [CountTokens](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_CountTokens.html)
  and supplies the InvokeModel input as a base64 blob. Grant the count
  permission on the derived model as needed. Arbitrary ARNs are not supported.
* With discovery, counting or Messages enabled, `HEADROOM_BEDROCK_MODEL_MAP` may
  supply comma-separated `alias=target` entries. Only explicitly allowed
  targets are eligible. This does not expand inference permissions.

### Optional Claude Messages bridge

Set `HEADROOM_BEDROCK_NATIVE_MESSAGES=true` **on the adapter only** to
enable direct `POST /v1/messages`. This is independent of discovery and
CountTokens and is off by default. Use the same request-specific gateway
token and `Content-Type: application/json`, not an Anthropic credential.
Direct calls do not pass through the main proxy.

To route a specific request through the main proxy instead:

1. Enable the adapter as above. Pin `BEDROCK_TARGET_API_URL` on the proxy
   to its exact trusted origin, e.g. `http://127.0.0.1:8789` (literal IPv4,
   explicit port, no subpath). Set `HEADROOM_BEDROCK_MESSAGES_PROXY=1`
   and a distinct `HEADROOM_PROXY_TOKEN` on the proxy. Do not reuse the
   gateway token as the listener token.
2. Send a JSON `POST /v1/messages` or `POST /p/{project}/v1/messages` with
   `x-headroom-bedrock: messages`, `x-headroom-token` (listener token) and
   `x-bedrock-gateway-token` (adapter token) on **that request only**.
   Do not sign, compress, supply a browser Origin, set a base override or
   attach a query string. The adapter alone signs and enforces the allowlist.
3. In `--mode token`, eligible tool outputs can be compacted losslessly
   before signing, without creating retrieval records. Cache mode and
   `x-headroom-bypass: true` skip proxy rewrites, not authentication.

Only the gateway token and JSON body are passed to the signer, not the
caller's cookies, listener token or API credentials. No selector means
normal Anthropic routing. A malformed selection or unavailable bridge
fails closed; there is no automatic fallback to a different provider.
A successful invocation can consume AWS quota and incur charges.

For example, with `global.anthropic.claude-sonnet-4-6` explicitly allowed,
this request body selects that profile. Set `stream` to `true` for SSE.

```json
{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"Hello"}],"max_tokens":32,"stream":false}
```

* By default only allowlisted Claude Invoke targets are eligible. A fully qualified
  profile must match exactly; plain aliases use the same catalog and newest
  dated snapshot logic as counting. Operator `invoke/` pins are supported;
  `converse/` and Mantle pins are not reinterpreted as Invoke. The `[1m]`
  suffix is stripped for lookup and reply, not treated as a beta opt-in.
* The signer selects [InvokeModel](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_InvokeModel.html)
  or [InvokeModelWithResponseStream](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_InvokeModelWithResponseStream.html).
  It rebuilds the headers and uses the
  [v0.46.0 Invoke field set](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/backends/litellm.py#L130-L146).
  The model and stream flag stay out of the signed JSON. System and message
  blocks retain cache markers. Tool names longer than 64 characters are
  filtered on inference. Request bodies and non-streaming JSON responses
  are capped at 25,000,000 bytes each. Encoded bodies are unsupported.
* Streaming always yields Anthropic SSE, not raw AWS frames. The adapter
  preserves the reported input and cache buckets on `message_start` and
  carries them to the terminal `message_delta` without counting them twice.
  It reports a sanitized error for malformed frames, invalid event order
  or a connection that ends before `message_stop`.

### Optional operator-pinned Converse translation

If a Claude deployment needs [Converse](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html)
or [ConverseStream](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html),
enable **both** `HEADROOM_BEDROCK_NATIVE_MESSAGES=true` and
`HEADROOM_BEDROCK_NATIVE_CONVERSE_MESSAGES=true` on the adapter. The
second flag is independently off by default. Keep the same two-token
proxy arrangement above, or call the signer directly. No proxy routing
changes are needed.

* List each exact target in `HEADROOM_BEDROCK_NATIVE_MODELS`. Then pin a
  plain alias using `HEADROOM_BEDROCK_MODEL_MAP`, for example
  `ops-local=bedrock/converse/global.anthropic.claude-sonnet-4-6`.
  An exact application inference profile ARN can also be the value of a
  pin. It must be in the configured AWS region and partition. The operator
  must verify that this opaque profile serves Claude. It is not eligible
  for CountTokens. A client sends only the plain alias, never a route or ARN.
* A qualified Claude ID, with or without `bedrock/`, stays on its exact
  allowlisted Invoke path. No region guessing, profile discovery expansion,
  or retry on another target. Disabled or invalid pins fail closed.
* The translator supports text, ordered tool calls and results, base64
  PNG/JPEG/GIF/WebP user images, tool choices, and ephemeral cache markers
  on system, text, tool and result blocks. Consecutive parallel results
  precede sibling content. It does not fetch URLs or S3 objects. Tool choice
  `none` omits tools; requests that also need prior tool history are rejected.
* For explicit `thinking` requests, the [v0.46.0 signed-block contract](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/tests/test_litellm_thinking_fidelity.py)
  is supported for a narrow set of Claude 4.5 and 4.6 system model IDs in
  the pinned LiteLLM 1.101.3 catalog. Use `{"type":"enabled","budget_tokens":1024}`
  with a budget of at least 1,024 and below `max_tokens`, or
  `{"type":"adaptive"}` on 4.6. Do not combine these with sampling controls,
  forced tool choice, display overrides or opaque profile ARNs. This does
  not expand the existing model allowlist or choose a different target.
* A signed assistant block must be first, at most one per turn. The adapter
  preserves the supplied strings and leaves cryptographic verification
  to the provider. Limits per block are 1 MiB
  of text and 64 KiB of printable non-space ASCII signature. A streamed
  block is buffered until closed; unsigned provider output is suppressed.
  Replaying an unsigned block, a redacted block, or a document is rejected
  before inference. The pinned Messages conversion does not preserve
  documents or round-trip redacted data through Converse.
* SSE converts the final AWS metadata frame to a single terminal
  `message_delta` and `message_stop`. The initial usage is zero until that
  frame arrives. Partial tool arguments are emitted as `input_json_delta`
  without reformatting. Both Messages paths validate the accumulated
  object before closing a tool block (limit 25,000,000 bytes). A malformed
  object or missing terminal metadata produces a sanitized stream error.
  Raw `/model/...` requests and explicit binary responses are unchanged.

This is a Claude subset, not the full
[Python backend](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/backends/litellm.py).
There is no automatic provider selection, Mantle routing, beta negotiation,
ambient AWS account discovery, or fallback to another provider. Tests use
the upstream [Converse statistics fixtures](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/crates/headroom-proxy/tests/integration_stats.rs#L597-L654)
and [parallel-result behavior](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/tests/test_backend_bugs.py#L519-L589)
against local mocks. They do not establish live model availability or billing.

To turn this feature off, stop the adapter and remove the proxy's Bedrock
target. No config or workspace files are rewritten.
