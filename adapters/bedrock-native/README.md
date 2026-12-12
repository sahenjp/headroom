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
and compares the returned stream bytes.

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
startup. There is no default provider chain, profile/SSO lookup, credential
refresh, model discovery or arbitrary endpoint override. Restart with rotated
credentials before a temporary session expires. The destination is the HTTPS
Bedrock runtime host for the specified region. Nonstandard endpoints, FIPS,
and VPC host overrides are not implemented. This client does not use
ambient HTTP proxy settings.

## Wire contract

Only POST to `/model/{model_id}/{action}` is accepted. Percent-encode any
slash in a model/profile ID as `%2F`. Set the **request-specific**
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
* Streaming responses retain AWS binary EventStream framing. Use an
  EventStream-capable client; this adapter does not translate frames to SSE
  or parse usage. It does not implement Anthropic-to-Bedrock translation,
  CountTokens, or ListInferenceProfiles.

To turn this feature off, stop the adapter and remove the proxy's Bedrock
target. No config or workspace files are rewritten.
