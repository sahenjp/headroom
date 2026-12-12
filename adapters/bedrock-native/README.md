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
composition test also launches a trusted local build of the CLI, verifies
both auth boundaries, checks the compressed payload's SHA-256 at the mock
and compares the returned stream bytes in explicit binary mode. Other tests
exercise the AWS SDK's AssumeRole provider against a loopback XML mock,
credential rotation, signature and token isolation, paginated discovery,
counting and fragmented EventStream frames (including malformed input).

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
| `HEADROOM_PROXY_BEDROCK_REGION` | Explicit AWS region, e.g. `us-east-1`. |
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
  signer token only on the four supported operations and only when its
  Bedrock gateway host is exactly `127.0.0.1`. It strips the token on
  unrelated forwarding paths. Never send it to an older generic proxy.

### Streaming and usage

For both streaming operations, unencoded AWS EventStream responses default
to **server-sent events**. Set `Accept: application/vnd.amazon.eventstream`
explicitly to retain the original binary bytes. Other content types and
encoded responses pass through. The official Smithy decoder validates both
CRCs. Frames are bounded to 32 MiB and headers to 128 KiB. The SSE adapter
decodes wrapped InvokeModel chunks or direct JSON, handles fragmented
frames, skips unknown event kinds and reports invalid frames or AWS
exceptions as sanitized stream errors rather than a successful completion.

## Direct adapter routes

Call these routes on **127.0.0.1:8789 directly**, with the same request-only
gateway token. The main proxy has its own model catalog and strips the
gateway token outside the four operations above. Never configure the token
as a default header on a generic client.

* `GET /stats` exposes process-local response and failure counts, input,
  output and cache token totals and the last recognized stop reason.
  Accounting is best effort, not a billing ledger. Only the first 1 MiB
  of non-streaming bodies is buffered for observation; larger bodies
  pass through without JSON telemetry.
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
* With discovery or counting enabled, `HEADROOM_BEDROCK_MODEL_MAP` may
  supply comma-separated `alias=target` entries. Only explicitly allowed
  targets are eligible. This does not expand inference permissions.

These routes do not implement the full
[Python backend](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/backends/litellm.py):
there is no general `/v1/messages` translation, Mantle routing or ambient
AWS account discovery.

To turn this feature off, stop the adapter and remove the proxy's Bedrock
target. No config or workspace files are rewritten.
