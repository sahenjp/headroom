# Subscription authorization: optional CLI and Rust library

This separate workspace is a **one-shot text client**, not a change to
`headroom proxy`, its routing, or the default `headroom` CLI. It never
discovers existing credentials. Supply the text you want to send on
stdin, for example a reviewed tool result prepared by Headroom. No
credential goes through the proxy. Use a private local Unix terminal:
the browser handoff and device code go only to the controlling terminal,
not stdout or stderr. Never share the handoff link or user code.

No sign-in or runtime download occurs at build time. **Only
`--allow-inference` sends a prompt; it can consume plan usage or credits.**
Use UTF-8 stdin up to 1 MiB. A successful text answer is one JSON object
with a `text` field on stdout. Errors are deliberately generic. Do not
blindly retry an ambiguous failure; check provider usage first.

## ChatGPT: eligible open-source, locally hosted apps

From the repository root (Rust 1.89+):

```sh
cd adapters/subscription-auth
cargo build --locked
auth=./target/debug/headroom-subscription-auth
"$auth" --help
# Once per installation, choose a private directory outside source control.
mkdir -m 700 "$HOME/.headroom-profiles"
profile="$HOME/.headroom-profiles/work.json"
# Explicit first-time registration; review and authorize in your browser.
"$auth" chatgpt register "$profile"
# Later, sign in to a saved profile and list visible model slugs.
"$auth" chatgpt models "$profile"
# Replace MODEL_SLUG with a listed slug; input.txt is your reviewed prompt.
"$auth" chatgpt --allow-inference "$profile" MODEL_SLUG < input.txt
```

Use the single-use loopback link in your own browser on the same host
within five minutes. The listener accepts only its own Host, a one-time
start URL and a state-bound GET callback. Identity, PKCE, nonce, granted
scopes and returning-account binding are verified before use. The CLI
looks up the selected account's visible models, then sends one public
Responses request with `stream: true` and `store: false`. It requires a
complete `response.completed` event with final assistant text, not just
an HTTP success or partial deltas. The SSE input is capped at 16 MiB.

Registration creates a stable UUIDv4 `.headroom-host-id` before browser
handoff and a separate profile per account/workspace after verification.
Keep profiles together on this installation. Use an absolute path in a
user-owned 0700 directory; metadata files are private 0600 files. No
existing profile is replaced. Files contain only the opaque host ID,
issued client ID and a pseudonymous subject binding, **not tokens**.
The selected profile path identifies the active account. Each command
reauthorizes and attempts remote revocation on normal completion, even
after a failed inference. If interrupted or revocation is unconfirmed,
disconnect the app in ChatGPT Settings. Revocation does not erase the
client registration.

## Copilot: your own registered GitHub App

Use a GitHub App with device flow enabled, expiring user grants, and
only the necessary Copilot permission. Supply its **public client ID**,
not a secret, PAT or installation token. Review its permissions at GitHub.
Your account still needs Copilot access and any required org authorization.

The optional feature pins the [official Rust SDK 2.0.12](https://docs.rs/crate/copilot-sdk/2.0.12)
with automatic runtime acquisition disabled. Supply the original
`github-copilot-1.0.125-PLATFORM.tgz` from
[GitHub's v1.0.125 release](https://github.com/github/copilot-cli/releases/tag/v1.0.125).
The package must match the platform and the SDK's
[SHA-256 pin](https://docs.rs/crate/copilot-sdk/2.0.12/source/cli-version-in-process.txt).
Supported pins: Linux glibc or musl and macOS, x64 or arm64. Only Linux
glibc x64 packaging has been checked here. The private temporary directory
must permit execution and have space for the extracted runtime.

From `adapters/subscription-auth` (Rust 1.94+):

```sh
cargo build --locked --features copilot-sdk
auth=./target/debug/headroom-subscription-auth
package="$HOME/Downloads/github-copilot-1.0.125-linux-x64.tgz"
# Offline verification and temporary staging, no runtime execution or sign-in.
"$auth" copilot verify-runtime "$package"
# Replace APP_CLIENT_ID and MODEL. Only enter the displayed code at GitHub.
"$auth" copilot --allow-inference APP_CLIENT_ID "$package" MODEL < input.txt
```

Each command verifies the supplied archive before staging the two runtime
files. Only the inference command starts the pinned runtime. The SDK uses
a private stdio transport and an initial token callback bound to the new
session and `github.com`. It does not pass grants in argv, environment,
startup configuration or profile files. Ambient login, config discovery,
tools and permission approvals are disabled. Runtime state is isolated
in a temporary directory removed on normal exit; this is not an OS sandbox.
The local grant is dropped, not remotely revoked: review or revoke GitHub
App access in GitHub Settings. No persistence or session resumption.

## Verification and scope

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
# On a toolchain supporting the optional SDK:
cargo test --locked --features copilot-sdk
cargo clippy --locked --all-targets --features copilot-sdk -- -D warnings
```

Tests use only synthetic grants and loopback or in-memory peers. The
ChatGPT test follows a real local redirect and callback through signed
identity verification, model choice, complete SSE and revocation. The
RS256 fixture has only a synthetic signed identity and public key. The
Copilot test drives the actual SDK against a fake protocol peer, including
refused wrong-host and wrong-session requests and a missing token callback.
No real account, browser UI, provider entitlement, model availability,
live Copilot runtime or billing was tested.

## Why this is not v0.46.0 subscription parity

* [Upstream Codex routing](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/providers/codex/runtime.py)
  takes an account header or an unsigned routing hint from a client token;
  it does not implement an independent ChatGPT login. OpenAI's
  [open-source app contract](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference)
  uses the public Responses API, not ChatGPT's internal routes. This adapter
  does not decode client access tokens, route by their claims or send them
  to a backend chosen by an inbound request.
* [Upstream Copilot](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/headroom/copilot_auth.py)
  includes credential discovery and a separate subscription-token exchange.
  The [documented GitHub integration](https://docs.github.com/en/copilot/how-tos/copilot-sdk/setup/github-oauth)
  hands a user grant to the official SDK. This library does not assume a
  built-in application identity, imitate an editor, or use a private
  exchange service. It does not implement VS Code, Copilot CLI wrappers,
  enterprise domains or a subscription reverse proxy.

## Embedding

- For an eligible [open-source ChatGPT client](https://developers.openai.com/siwc/token-sharing-open-source),
  pass an already-bound IPv4 loopback listener, a persisted installation
  UUID URN and the selected account's trusted `Registration` (or `None` for
  a new one) to `chatgpt::Login::start`. Use `continue_in_browser` or supply
  the callback UI yourself with `authorization_url` and `finish`. Never
  load registrations from a proxy request. Save `Session::registration()`
  separately per account and workspace. `visible_models` and `prompt`
  provide the high-level text flow; the lower-level `responses` returns
  an SSE stream that the caller must validate through completion. Call
  `sign_out` to attempt revocation; dropping a session alone is not enough.
  See [sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)
  and [account lifecycle](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions).
- Call `copilot::Login::start` with your own GitHub App client ID. Display
  `verification()` only to the initiating user; `finish` handles polling,
  expiry and slowdown. With the SDK feature, pass `copilot::Runtime::verify`'s
  verified package and a model to `Session::prompt`. For a separate official
  SDK integration use `Session::credential()` exclusively with an explicit
  user-token option, disabling ambient authentication. GitHub App device
  grants request only `offline_access`; the empty returned scope does not
  prove app permissions or entitlement. See [device flow](https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#device-flow),
  [GitHub App refresh](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/refreshing-user-access-tokens)
  and [SDK authentication](https://docs.github.com/en/copilot/how-tos/copilot-sdk/auth/authenticate).

Rotation requires exclusive session access. After an uncertain refresh
start a fresh login; neither flow falls back to another credential.
