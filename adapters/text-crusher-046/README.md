# Headroom v0.46.0 TextCrusher

The optional Rust library, preview and local worker use the
[pinned TextCrusher](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623/crates/headroom-core/src/transforms/text_crusher)
and its original BM25 scorer. They extract sentences from **plain prose**.
Keep your source: the library and preview are **lossy** and do not create
recovery entries. Only the opt-in proxy integration below backs its output
with a local CCR entry.

## Run

From this directory, with Rust 1.89 or newer:

```sh
unset ICU4X_DATA_DIR
cargo build --locked
printf '%s\n' '{"content":"One thing. Two things. Three things.","target_ratio":0.4}' |
  ./target/debug/headroom-text-046 --preview
```

The example is deliberately short: all three segments survive. For larger
inputs the release uses recency, query relevance, salience and a shared
set of word trigrams. Text containing CJK characters takes the ICU4X
dictionary and sentence path. Non-CJK token counts are whitespace words,
not provider billing tokens.

`--preview` reads one UTF-8 JSON object through EOF, not a stream. Fields:

- `content`: required text, up to 128 KiB.
- `context`: optional query string, up to 1 KiB. Defaults to empty.
- `target_ratio`: optional finite number. Missing or null uses 0.5;
  v0.46.0 clamps other values to 0.05–1.0. This is a target, not a hard cap.

The entire request is capped at 1 MiB. All limits use bytes. Success writes
one JSON object with `compressed`, `original_tokens`, `compressed_tokens`,
`compression_ratio`, `kept_segments` and `total_segments`. Invalid input,
unknown or duplicate fields, and recognized retrieval markers in the
content fail with exit 2 and no preview. Do not use the preview to replace
structured records, tool results, or prompts.

For Rust, use `headroom_text_046::preview(content, context, target_ratio)`.
The main workspace does not link this crate. No default changes. There is
no runtime network access, model download, external ICU library or cache.
The locked build uses ICU4X 2.2.0 with compiled data and the dictionary
constructor, without the unused auto/LSTM feature. Cargo can fetch pinned
crates on first build; add `--offline` when they are cached.

## Opt in on the ordinary proxy

Linux only, with `/proc` mounted. Build this workspace with
`cargo build --release --locked`. Install the trusted `headroom-text-046`
executable in an operator-controlled location outside the repository.
Use an absolute path to a regular file, not a symlink, a setuid/setgid file or
a group/world-writable file. Record that build's SHA-256 at install time. Do **not** re-pin an
unverified file on every startup. A hash identifies a build, not its safety.

```sh
export HEADROOM_TEXT_CRUSHER_046=1
export HEADROOM_TEXT_CRUSHER_046_BIN=/opt/headroom/bin/headroom-text-046
export HEADROOM_TEXT_CRUSHER_046_BIN_SHA256="$TRUSTED_WORKER_SHA256"
headroom proxy --host 127.0.0.1 --mode token
```

The router reads the settings once. The worker replaces the plain-prose
transform on eligible old tool outputs only: `/v1/messages`,
`/v1/chat/completions`, their aliases, and `/v1/compress`. Require known,
unambiguous producers. The worker receives the output and **the last user
query** (at most 1 KiB), not headers, other conversation history, or tool
arguments. To also select it for Responses HTTP and WebSocket tool outputs
in either wire profile, set `HEADROOM_TEXT_CRUSHER_046_RESPONSES=1` before
startup. Responses uses an empty query. No raw tunnels, MCP or
`native-proxy` support. Lossless and stateless modes do not use this worker.

Only one trusted local process starts lazily per router. The proxy verifies
and executes the same open file. The worker has no network or telemetry code,
no shell and no model. In `--stdio` mode it reads LF-terminated requests
with the preview fields above; replies contain only a one-based `sequence`
and the selected `compressed` text. An invalid frame closes the process.
Both directions are capped at 1 MiB per frame including LF. The HTTP request
limit on this path is 16 MiB, with one in-flight exchange and a shared
three-second worker I/O deadline per request. The request that starts
the worker can spend up to seven extra seconds verifying the local binary
and launching it. That allowance is neither renewed per tool output nor
available to a stalled worker.

Recent or frozen blocks, protected tools, error results and structured
records stay out of the worker. Tags and bracketed text are conservatively
excluded. A busy or unavailable worker leaves that prose unchanged. Bad
pins, startup failures, timeouts or malformed replies disable the worker
until restart. Enabling the Kompress worker as well disables both, rather
than silently substituting a different lossy transform.

Before returning a result the proxy checks that its lines are ordered
verbatim spans, that bytes and estimated tokens shrink including the marker,
and that the CCR original can be read back exactly. Retrieve the appended
`<<ccr:HASH>>` via `POST /v1/retrieve` within the usual local store retention
window. The selection uses the v0.46.0 TextCrusher. Routing, token estimates
and SHA-256 CCR keys belong to this port, not the upstream Rust dispatcher.

## Verify

```sh
cargo test --locked
```

That command includes six pinned CLI captures, the upstream Rust unit tests,
bounds and negative cases. To compare the actual command against a fresh
native oracle, also use Python 3.11+ and the same rustc that built the
reference. Supply trusted local builds only: verification executes code
from the selected binary and Rust library. Hashes identify files, not trust.

```sh
python3 -IB verify.py "$PINNED_SOURCE" "$ORACLE_TARGET/debug/libheadroom_core.rlib" \
  ./target/debug/headroom-text-046
```

Use the [reference setup](../../docs/compatibility-046.md). The checker
compares the six captures and 512 generated ASCII, Japanese, Chinese,
Korean and mixed-script cases against the pinned Rust library. It checks
the full UTF-8 content and all five metadata fields, including the numeric
ratio. All 518 ordered selections must also match in one worker process.
It checks the four upstream module digests, the six captured
files and all registry versions/checksums against the release lock.
These checks are supplemental, not a replacement for the default-core
compatibility report.

For the optional Linux runtime, also supply a trusted build of the main
workspace's `headroom` CLI. The following test uses a loopback echo server,
a temporary SQLite store, the pinned release and a trusted worker; no
account, remote endpoint or model is needed:

```sh
python3 -IB verify_proxy.py "$PINNED_SOURCE" "$ORACLE_TARGET/debug/libheadroom_core.rlib" \
  ../../target/debug/headroom ./target/release/headroom-text-046
```

This compares the actual tool-result selection to the Rust reference on
Chat and Messages, plus both Responses HTTP and WebSocket wire profiles.
It separately checks the local pointer, recovered bytes, default, opt-out,
missing-worker and protected paths. A timeout is a test failure, not a pass.

## Optional Unicode 18 scoring profile

The worker normally follows its compiler, just like v0.46.0. Rust 1.89.0
uses Unicode 16.0.0; the reference built with Rust 1.100.1 uses 18.0.0.
Even with identical ICU4X 2.2.0 word boundaries, some newer letters can
change token counts and which sentences survive. To target the latter
build explicitly on the MSRV:

```sh
cargo build --locked --offline --features reference-unicode18
```

The option affects scoring, not the returned spelling, storage, or wire
protocol. It does not enable a worker or change the main workspace. Treat
this as a new binary: review it and install it with a new trusted hash if
you choose to use it. The profile accepts precisely Unicode 16.0.0 and
18.0.0 compiler tables. For 18 it uses native methods; for 16 it applies
the generated scalar changes. Unsupported versions fail at compile time.
The ordinary build remains available on those compilers.

The small scoring delta is generated offline, not at build time. It
covers only the properties and casing used here, including the context of
Greek final sigma. It is **not** a general Unicode normalizer or a different
ICU dictionary. See NOTICE for the pinned compiler commits and licensing.

### Replay

Use trusted toolchains with `RUST16` and `RUST18` set to their installation
prefixes. Keep Rust 1.100.1 first on PATH for the full reference library.
Use empty, absolute scratch directories for `NATIVE` and `PROJECTED`.
The offline cache must already contain the locked adapter dependencies.

```sh
export PATH="$RUST18/bin:$PATH"
python3 -IB tools/unicode_delta.py \
  --rust16 "$RUST16/bin/rustc" --rust18 "$RUST18/bin/rustc"
export RUSTC="$RUST16/bin/rustc"
"$RUST16/bin/cargo" build --locked --offline --target-dir "$NATIVE"
"$RUST16/bin/cargo" build --locked --offline --target-dir "$PROJECTED" \
  --features reference-unicode18
python3 -IB verify_unicode.py "$PINNED_SOURCE" \
  "$ORACLE_TARGET/debug/libheadroom_core.rlib" \
  "$NATIVE/debug/headroom-text-046" "$PROJECTED/debug/headroom-text-046" \
  --worker-rustc "$RUSTC" --deps "$NATIVE/debug" \
  --proxy ../../target/debug/headroom
```

The scalar verifier checks both pinned rustc commits and native probe
hashes before comparing all 1,112,064 Unicode scalars. Pass `--write`
only to regenerate the delta. The differential separately compares the
native worker with the four pristine upstream modules compiled with the
same compiler, and the projected worker with the full v0.46.0 reference.
The upstream workspace lock requires Rust 1.90 for tree-sitter; the
isolated module check does not claim a full Rust 1.89 upstream build.
Repeat with both workers built using Rust 1.100.1 for a native control.

The 433 extended and 321 CJK diagnostic requests share one captured
fixture. Together with 197 plain and 96 additional requests, they cover
1,046 distinct inputs. The optional Linux `--proxy` check uses loopback
HTTP and a temporary SQLite store to verify the selected text and exact
original recovery. It does not make provider requests. This does not
change or certify the default core's separate CJK behavior.
