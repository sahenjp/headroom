# Optional subscription authorization library

This **independent Rust library** is for an embedding application. It is
not linked into the default proxy or CLI. It never reads any existing
session, environment credential, keychain or token file. Nothing opens a
browser, registers a client, or makes an inference request on installation.
Actual use requires the appropriate user and app permissions; inference
can consume the user's plan or credits.

From the repo root, with Rust 1.89 or newer:

```sh
cargo test --locked --manifest-path adapters/subscription-auth/Cargo.toml
cargo clippy --locked --manifest-path adapters/subscription-auth/Cargo.toml --all-targets -- -D warnings
```

The tests only use synthetic responses and loopback HTTP. The RS256 test
fixture contains a synthetic signed ID token and public key, not a signing
key. Its clock and nonce are fixed in tests. No live account, entitlement,
model availability, billing, browser, SDK or enterprise tenant was tested.

## Why this is not v0.46.0 subscription parity

* [Upstream Codex routing](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/providers/codex/runtime.py)
  takes an account header or an unsigned routing hint from a client token;
  it does not implement an independent ChatGPT login. OpenAI's
  [open-source app contract](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference)
  uses the public Responses API, not ChatGPT's internal routes. This library
  does not decode client access tokens, route by their claims or send them
  to a backend chosen by an inbound request.
* [Upstream Copilot](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/copilot_auth.py)
  includes credential discovery and a separate subscription-token exchange.
  The [documented GitHub integration](https://docs.github.com/en/copilot/how-tos/copilot-sdk/setup/github-oauth)
  hands a user grant to the official SDK. This library does not assume a
  built-in application identity, imitate an editor, or use a private
  exchange service. It does not implement VS Code, Copilot CLI wrappers,
  enterprise domains or a subscription reverse proxy.

## ChatGPT: embed the public OSS flow

1. Use this only for an eligible open-source Headroom client. After explicit
   user selection, pass an already-bound `std::net::TcpListener` on
   `127.0.0.1:0`, an installation-specific persisted `urn:uuid:…`, and
   that account's protected `Registration` (or `None` for a new registration)
   to `chatgpt::Login::start`. Never take a registration from a request.
2. Keep the listener open. Use the system browser to open
   `authorization_url()` directly. Accept only GET `/auth/callback` on
   the bound address; check the exact Host and do not log the URL. Pass
   that absolute URL to `finish` once. The attempt expires in five minutes.
   The library checks state, PKCE, the issued client, RS256/JWKS, issuer,
   single audience, timestamps, nonce, account binding and granted scopes.
   Authorization URLs, codes and tokens are not diagnostics.
3. Save the returned `Session::registration()` separately per user and
   workspace, then select the active account. The registration contains an
   issued client ID and pseudonymous subject binding, not a bearer. Protect
   it like account information. Sessions are memory-only: restart requires
   consent or reauthorization via the saved registration. The host app
   owns the account picker, callback UI, storage and privacy controls.
4. Choose a model from `Session::models()`. Pass a prepared JSON body with
   `store: false`, `stream: true`, `input` and `model` to `responses`.
   Only the fixed public endpoints are used. The caller must parse the
   returned SSE stream, including failure events and final completion.
   HTTP success alone does not establish complete inference.
5. On sign-out, consume the session with `sign_out()`. If revocation fails,
   report this to the user and direct them to ChatGPT Settings. Dropping a
   session alone is not remote revocation.

See [registration and sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)
and [account lifecycle](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions).

## Copilot: use your own GitHub App

Use an explicitly registered GitHub App with device flow enabled, expiring
user grants and only the necessary Copilot permission. The user must review
the app's permissions at GitHub. The returned scope of a GitHub App token
does **not** prove the effective app permissions or a Copilot entitlement.

Call `copilot::Login::start` with your own public app client ID. Show the
`verification()` URL and user code only to the initiating user. Call
`finish()` to poll, respecting expiry and slowdown. The library requests
only `offline_access` and accepts expiring GitHub App user grants, not PATs,
installation tokens, or general OAuth App grants. Supply
`Session::credential()` only to the official SDK's explicit user-token
option with ambient authentication disabled. Renew on demand; never put
either token in a command line, URL, environment dump, proxy or log.
The host application handles the SDK session and disconnect UI.

See [GitHub device flow](https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#device-flow),
[GitHub App refresh](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/refreshing-user-access-tokens)
and [Copilot SDK authentication](https://docs.github.com/en/copilot/how-tos/copilot-sdk/auth/authenticate).

Both flows use exclusive session access for rotation. An uncertain or
invalid refresh consumes the old grant rather than replaying it. Start a
fresh login on failure. Neither flow has a fallback to another credential.
