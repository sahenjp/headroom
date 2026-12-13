# Subscription authorization: optional CLI and Rust library

This separate workspace provides a one-shot text client and an optional
[local upstream for the stock proxy](#use-with-headroom-proxy). Neither
mode discovers existing credentials or changes the stock CLI. Use a
private Unix terminal on the same trusted, single-user host. Browser
handoffs, device codes and one-use local tickets go to the controlling
terminal, never stdout or stderr. Do not share them or record the terminal.

No sign-in or runtime download occurs at build time. **Only
`--allow-inference` can send a prompt; each request may consume plan
usage or credits.** Ordinary one-shot commands read up to 1 MiB of reviewed UTF-8
from stdin and print one JSON object with a `text` field. The separate
[operator acceptance command](#operator-acceptance-offline-unless-explicitly-approved)
uses a fixed prompt and reports only a receipt. Errors are
deliberately generic. Never retry an ambiguous failure without checking
provider usage first.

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
scopes and returning-account binding are verified before use. The one-shot CLI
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
A stable, pseudonymous label on the terminal identifies the selected registration. Each command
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
files. Only a permitted inference starts the pinned runtime. The SDK uses
a private stdio transport and an initial token callback bound to the new
session and `github.com`. It does not pass grants in argv, environment,
startup configuration or profile files. Ambient login, config discovery,
tools and permission approvals are disabled. Runtime state is isolated
in a temporary directory removed on normal exit; this is not an OS sandbox.
The local grant is dropped, not remotely revoked: review or revoke GitHub
App access in GitHub Settings. No persisted login or session resumption.

## Operator acceptance: offline unless explicitly approved

A mock, a local profile and a verified archive do **not** establish
provider entitlement. Use this check only on your own trusted terminal,
never in CI or on somebody else's account. It does not provision apps,
register profiles, read ambient keys or accept arbitrary prompts.

1. **Check locally.** Use the binary built above and an existing protected
   profile or the pinned GitHub package. Set `model` to the exact low-cost
   text model approved for this test; no `auto`, placeholder or URL.
   Choose one provider:

   ```sh
   "$auth" chatgpt acceptance "$profile" "$model"
   "$auth" copilot acceptance "$app_client_id" "$package" "$model"
   ```

   A valid local check exits **nonzero** with `entitlement is UNVERIFIED`.
   ChatGPT validates the existing profile and binds then closes a local
   callback listener. Copilot checks the public client ID format and
   verifies the archive without running it. No sign-in, model request or
   app permission check is made. Fix local errors before proceeding.

2. **Review access and cost separately.** Confirm the selected account,
   app registration, organization approval, entitlement and permitted
   model with the operator. The ChatGPT request is limited to
   `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`.
   GitHub requires your dedicated App with only the necessary Copilot
   permission and expiring grants. Its device request asks only for
   `offline_access`. An empty returned scope cannot prove the GitHub App's
   permissions. Decline any unexpected permissions.

3. **Only after approval**, run one command for the selected provider:

   ```sh
   "$auth" chatgpt acceptance --approved-app --allow-inference "$profile" "$model"
   "$auth" copilot acceptance --approved-app --allow-inference "$app_client_id" "$package" "$model"
   ```

   Both flags and the fresh phrase from the private terminal are required.
   A wrong phrase or a reply after two minutes cancels before sign-in.
   Complete the provider approval yourself. The one request asks
   `Reply with exactly HEADROOM_OK and nothing else.` This may consume
   plan usage or credits; a short prompt is **not a price cap**.

4. **Require exit 0** and a receipt with `one_canary: passed`. The check
   accepts only the exact answer. It does not print the answer, account,
   app ID, model, credentials or provider diagnostics in the receipt.
   ChatGPT also requires `cleanup: revocation_confirmed`; if revocation
   fails, disconnect the app in ChatGPT Settings. Copilot reports
   `cleanup: local_only`; review and revoke GitHub App access in GitHub
   Settings when finished. Do not retry a failure without checking usage.

This tests one model and one direct text turn, not every subscription,
streaming mode or tool. For offline regression only, run
`cargo test --locked --offline acceptance` (add `--features copilot-sdk`
for SDK cases). No real account is required for those tests.

## Use with `headroom proxy`

This is an explicit, temporary upstream for **one account and one model**.
The normal proxy handles compression; only this adapter talks to the
authorized provider. Use a dedicated local proxy and a trusted client.
Do not expose the ports, override the upstream in a request, log headers
or use browser clients. A local ticket authorizes one attempt, not access
to the provider account. It is **not** a provider token, API key, or the
proxy's own listener credential.

1. In the adapter's private terminal, choose **one** command below.
   Complete sign-in yourself. ChatGPT requires a previously registered
   profile on this installation. Copilot requires the SDK build, your
   own GitHub App and the verified runtime archive described above.

   ```sh
   "$auth" chatgpt proxy --allow-inference "$profile" MODEL_SLUG 2
   # OR: ChatGPT with incremental delivery, only if your client handles SSE errors
   "$auth" chatgpt proxy --live-sse --allow-inference "$profile" MODEL_SLUG 2
   # OR
   "$auth" copilot proxy --allow-inference APP_CLIENT_ID "$package" MODEL 2
   # OR: Copilot with incremental single-message text output
   "$auth" copilot proxy --chat-sse --allow-inference APP_CLIENT_ID "$package" MODEL 2
   ```

2. In another terminal start the stock CLI with the **loopback URL**
   printed by the adapter. Substitute its port for PORT, not the ticket.
   Point both targets there so a mistaken Messages request cannot reach
   an unrelated provider. Use a clean environment without other route
   overrides. The stock proxy can still write local savings metadata.

   ```sh
   upstream=http://127.0.0.1:PORT
   headroom proxy --host 127.0.0.1 --port 8787 --stateless --lossless --mode token \
     --openai-api-url "$upstream" --anthropic-api-url "$upstream"
   ```

3. Submit a reviewed JSON request to **the stock port** with
   `Content-Type: application/json` and `Authorization: Bearer <local-ticket>`.
   Use the same model as step 1. Example bodies, one per provider:

   ```json
   {"model":"MODEL_SLUG","input":"Summarize the reviewed text.","store":false,"stream":true}
   ```

   ```json
   {"model":"MODEL","messages":[{"role":"user","content":"Summarize the reviewed text."}],"stream":false}
   ```

   **Only for Copilot with `--chat-sse`**, change the Copilot body above
   to `"stream":true`. In Bash, set `route=/v1/responses` for ChatGPT or
   `route=/v1/chat/completions` for Copilot. Put only the reviewed body
   in `request.json`. This example reads the **current local ticket**
   without echo, passes it to curl over stdin, and disables curl's startup
   file, proxy settings and retries. Do not use a shell recording session.

   ```bash
   (
     set +x +a
     unset ticket
     IFS= read -rs -p 'One-use local ticket: ' ticket </dev/tty || exit 1
     builtin printf '\n' >/dev/tty
     [[ $ticket =~ ^hr-local-[A-Za-z0-9_-]{43}$ ]] || exit 1
     [[ $route == /v1/responses || $route == /v1/chat/completions ]] || exit 1
     builtin printf 'Authorization: Bearer %s\n' "$ticket" |
       command curl -q --no-buffer --noproxy '*' --retry 0 --fail --silent --show-error \
         --header @- --header 'Content-Type: application/json' \
         --data-binary @request.json "http://127.0.0.1:8787$route"
   )
   ```

4. Use a fresh displayed ticket for each subsequent request. Stop the
   adapter with Ctrl-C; stop the stock proxy separately. A successfully
   closed adapter prints the completed request count. The adapter
   stops admitting requests after 15 minutes, 1–16 configured attempts,
   Ctrl-C, TERM or HUP. Buffered requests already admitted may finish.
   Live mode cancels an active request on these signals or expiration.
   A failed authenticated payload or ambiguous result closes the session.
   The CLI attempts ChatGPT revocation on normal shutdown and drops
   Copilot grants locally. A forced kill can prevent cleanup.

**Scope.** Only length-delimited HTTP/1.1 JSON POSTs up to 1 MiB at
the exact route are accepted on the adapter hop. Incoming URL overrides,
credentials and headers are never used to construct provider requests.
The stock CLI may normalize aliases or honor a separate upstream override
**before** this hop. Only use clients you trust not to redirect their
local ticket. The adapter has no provider URL override and follows no
redirects.

- **ChatGPT** accepts text, text messages, optional instructions and
  matched function-call/output history. No executable tools or remote
  resources. `store:false`, `stream:true` and the selected visible model
  are required. By default, the adapter consumes the public SSE through
  completion before returning re-encoded data events (16 MiB cap).
  Incomplete streams and provider errors do not return partial text in
  this buffered mode. See
  [usage guidance](https://developers.openai.com/siwc/ui-ux-guidelines).
- **Copilot** accepts one user text message per request, non-streaming by
  default. Each attempt starts a fresh SDK session with tools disabled.
  The adapter wraps assistant text in a local Chat Completions envelope
  without inventing usage counts. No multi-turn SDK history or API
  emulation beyond this text shape.

### Incremental ChatGPT output

Only `chatgpt proxy --live-sse --allow-inference` enables incremental
delivery. The same single-use tickets, exact route and model checks apply.
The adapter checks each event, then waits for the local write before
reading more. It accepts UTF-8 `text/event-stream` without content encoding,
starting with `response.created` and contiguous sequence numbers from
0 or 1 through at most 32,768. Lifecycle events must refer to the same
response. This text flow rejects unknown event types rather than
forwarding raw data.
Limits: 1 MiB per event, 16 MiB each for incoming and re-encoded SSE,
180 seconds per turn, 10 seconds per local write and the original
15-minute session deadline. An expiring access grant can end a live
turn sooner; there is no mid-stream refresh.

**Treat all deltas as provisional.** HTTP 200 and curl exit status are
not proof of success. Require a complete `response.completed` event with
final assistant text matching any received output text deltas. Discard
partial text on `event: error`, premature EOF or transport failure.
Before streaming, a provider failure returns an empty HTTP 502. Once
streaming, the adapter sends a generic `incomplete_stream` error if
possible, otherwise closes the connection. It never synthesizes a
successful completion or retries. A disconnect or cancellation stops
the local relay but cannot guarantee cancellation of provider usage.
The CLI attempts revocation after the plan ends, including on error.

### Incremental Copilot output

Only `copilot proxy --chat-sse --allow-inference` accepts `"stream":true`
at `/v1/chat/completions`. It uses the verified official SDK runtime,
not an alternative HTTP endpoint. Each request gets a new isolated
session. It emits only the root assistant's text, never reasoning,
tool data or service diagnostics. The supported shape is one plain
assistant message, not a sequence of tool or agent turns.

The adapter subscribes before sending and reads the generated SDK
[data field `deltaContent`](https://docs.rs/crate/copilot-sdk/2.0.12/source/src/generated/session_events/payloads.rs).
A successful stream needs matching accumulated text, final message,
non-aborted session idle and SDK completion response. **Require both
`finish_reason: "stop"` and `data: [DONE]`**. On error or premature
EOF discard earlier output. A failure after HTTP 200 emits a generic
`incomplete_stream` error if possible, without a success marker.
Never retry automatically.

The SDK's subscription queue is unbounded. The adapter caps all incoming
SDK traffic at 16 MiB per process, pauses new IPC reads during local writes
and limits each turn to 16,384 observed events, 64 KiB per text delta,
4 MiB of text and 8 MiB of re-encoded SSE. The session and local write
limits above also apply; the SDK wait is limited to 120 seconds.
Interruption or disconnect closes the local SDK transport and drops the
private process. This does **not** revoke GitHub App access or guarantee
cancellation of provider usage. Revoke the app in GitHub Settings if needed.

## Verification and scope

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
# On a toolchain supporting the optional SDK:
cargo test --locked --features copilot-sdk
cargo clippy --locked --all-targets --features copilot-sdk -- -D warnings
# Also exercise the real stock binary built from this checkout:
HEADROOM_TEST_PROXY_BIN=/absolute/path/to/headroom cargo test --locked
HEADROOM_TEST_PROXY_BIN=/absolute/path/to/headroom cargo test --locked --features copilot-sdk
```

Tests use only synthetic grants and loopback or in-memory peers. Set
`HEADROOM_TEST_PROXY_BIN` only to a trusted local build. This starts the
stock binary in a temporary home with an empty inherited environment and
checks two-turn behavior, ticket replay rejection, stock table compaction
and absence of synthetic secrets in its output. The live SSE fixture
withholds the terminal event until the client sees an earlier UTF-8 delta.
It also checks truncation, rejection of reflected grants, interruption,
client disconnect and revocation. Without the variable the same requests
go directly to the temporary upstream. The ChatGPT test follows a real
local redirect and callback through signed
identity verification, model choice, complete SSE and revocation. The
RS256 fixture has only a synthetic signed identity and public key. The
Copilot test drives the actual SDK against a fake protocol peer, including
refused wrong-host and wrong-session requests and a missing token callback.
Its streaming fixture withholds completion until a real HTTP reader sees
the first delta and checks mismatched receipts, cancellation and truncation.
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
  enterprise domains or transparent subscription routing.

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
