# Local Kompress worker (optional)

This independent Cargo workspace runs the [v0.46.0 Kompress engine](https://github.com/headroomlabs-ai/headroom/blob/af9f752c802aa9f249aa5be89e10f3f6bccb5623/crates/headroom-core/src/transforms/kompress.rs)
on CPU. It is **not** part of the default build and is **off by default**
in the proxy. It has no model downloader, cache discovery, HTTP endpoint or
persistent store. The loader turns ORT telemetry off. The worker handles
one request at a time and reuses its model across input lines.

## Requirements

Use Linux x86-64 with AVX2, Rust 1.89 or newer and a C/C++ build toolchain.
Keep all files outside the repository, in a trusted directory not writable by
other users. Pass three absolute paths. Before loading, the worker checks the
length and SHA-256 of each file. It does not fall back to a system library.

| File | Source | SHA-256 checked by worker |
| --- | --- | --- |
| `libonnxruntime.so.1.24.4` | [Microsoft ORT 1.24.4, Linux x64 CPU](https://github.com/microsoft/onnxruntime/releases/tag/v1.24.4), MIT | `d132535d051344ff5c64c9c200004150559049a81ed330eb4422c1962fb6b7e4` |
| `tokenizer.json` | [ModernBERT-base](https://huggingface.co/answerdotai/ModernBERT-base/tree/8949b909ec900327062f0ebf497f51aef5e6f0c8), Apache-2.0 | `9fd55248d51d33976b324fc11592e28071da7d41e0e9401dfb7082e30574b7b1` |
| `onnx/kompress-int8-wo.onnx` | [Kompress v2 base](https://huggingface.co/headroomlabs/kompress-v2-base/tree/b1563631b35bfdcee37587ad530147497d820d4c/onnx), Apache-2.0 | `c47ddd764dec5cf91fd1f10cf69e5538dd2a49d913828da7f6a993931cc7904f` |

Microsoft's `onnxruntime-linux-x64-1.24.4.tgz` **archive** has SHA-256
`3a211fbea252c1e66290658f1b735b772056149f28321e71c308942cdb54b747`.
The first row above is for the **extracted shared library**, not the archive.
The model is 274,049,435 bytes. No runtime, weights or tokenizer are bundled.

## Run explicitly

From this directory, point `ORT`, `TOK` and `MODEL` at the three local files
in table order. Cargo may fetch locked Rust dependencies on first build;
add `--offline` if those are already cached.

```sh
cargo build --locked --release
printf '%s\n' '{"content":"A short input.","target_ratio":null}' |
  ORT_DISABLE_TELEMETRY=1 TOKENIZERS_PARALLELISM=false \
  ./target/release/headroom-kompress-native \
  --runtime "$ORT" --tokenizer "$TOK" --model "$MODEL" --stdio
```

Send a UTF-8 JSON object per line, with string `content` and optional
`target_ratio` (null for the trained threshold, or a number in 0..=1).
Inputs under 64 words pass through. Each reply has `compressed`,
`original_tokens`, `compressed_tokens`, `compression_ratio` and `model_used`.
These token fields count words, not provider tokens. Frames are capped at
1 MiB including LF. Malformed input, failed startup or an oversized frame
ends the process with a nonzero exit code; the host must retain the original.

This is **lossy** inference. For recoverable output, use the main crate's
[`KompressRequest::compress_with`](../../crates/headroom-core/src/transforms/kompress_wire.rs)
with an explicit local exchange: write the supplied JSON bytes plus LF,
return `Some((200, reply_bytes))` for one valid reply, or `None` on failure.
No HTTP call is needed. Enforce a host deadline, terminate the worker on
timeout, compare complete payload token counts, and supply a verified
local store/read-back. Do not publish a recovery marker from raw worker output.

## Opt in on the Rust HTTP proxy

Only on a trusted Linux host with `/proc` mounted. Install the worker above
as **headroom-kompress-native** outside the repository, not group- or
world-writable. Record the SHA-256 of that trusted build at installation;
do not compute a new pin automatically every time the proxy starts.
Set the following on the proxy process, not on individual requests:

```sh
export HEADROOM_KOMPRESS_NATIVE=1
export HEADROOM_KOMPRESS_NATIVE_BIN=/opt/headroom/bin/headroom-kompress-native
export HEADROOM_KOMPRESS_NATIVE_BIN_SHA256="$TRUSTED_WORKER_SHA256"
export HEADROOM_KOMPRESS_NATIVE_RUNTIME="$ORT"
export HEADROOM_KOMPRESS_NATIVE_TOKENIZER="$TOK"
export HEADROOM_KOMPRESS_NATIVE_MODEL="$MODEL"
headroom proxy --host 127.0.0.1 --mode token
```

All four paths must be absolute. The proxy captures the configuration at
router creation. Without this opt-in the existing transforms are unchanged.
With it, the proxy uses the worker instead of TextCrusher for eligible
plain-text tool outputs on **POST /v1/compress**, **POST /v1/messages** and
**POST /v1/chat/completions** (including their message-route aliases).
For **Responses HTTP and WebSocket** tool results, additionally set
`HEADROOM_KOMPRESS_RESPONSES=1` before starting the proxy. Both the normal
and `HEADROOM_RESPONSES_NATIVE_WIRE=1` profiles are supported. On these
routes the worker does not receive raw tunnel frames or tool outputs with
unknown, unnamed or mismatched producers.
A writable CCR store is required. Existing protected tools, recent
messages, frozen prefixes and lossless mode stay protected. Text with a
less-than sign is conservatively excluded. The worker receives only a
tool output, not the surrounding conversation, provider keys or headers.

By default one worker starts lazily per router and is reused over standard I/O.
There is no model download, remote inference or new listening socket.
The worker uses the trained threshold, not a forced compression ratio.
Inputs need at least 64 words, in addition to the ordinary proxy gates.
Limits: 16 MiB per HTTP body for this path, 1 MiB per worker frame, one
exchange at a time and a shared 20 s worker I/O deadline per request.
Busy workers, unavailable files, bad pins, invalid outputs and timeouts
leave that text intact. Startup, framing and I/O failures disable the worker
until the proxy restarts. No other lossy text transform is tried on failure.

The proxy checks that selected words occur in order and that both byte and
estimated token counts shrink **including** the marker. Before publishing
the marker it reads the original back from CCR and checks exact equality.
The original remains retrievable under the usual store retention policy.

## Optional local readiness

Only in the stateful, non-lossless profile above, an operator can also set
`HEADROOM_KOMPRESS_NATIVE_PREFLIGHT=1`. This starts **one worker per router**
in the background when the router is built with a running Tokio runtime.
The executable pin, asset checks and worker startup canary still apply.
The proxy sends a fixed two-word stdio handshake, below the inference
threshold, with no request, user, account or CCR data. It never uses a
provider, discovers credentials, downloads a model or retries on traffic.

The ordinary proxy's `GET /stats` reports `kompress_native_preflight` as
`pending`, `passed` or `failed` only when this mode was selected. Use the
same listener authentication as for other stats. This is the result of
the startup exchange, not an ongoing health check or latency guarantee.
The listener remains available and eligible text passes through unchanged
while the preflight is pending. An invalid configuration, runtime failure
or 20 s preflight timeout leaves the worker unavailable until restart.
Each later request is still subject to its usual 20 s limit. The fixed
origin profile, stateless mode and lossless mode never start this check.

## Strict verification

Use the unmodified [30 upstream JSON fixtures](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623/tests/parity/fixtures/kompress)
at the pinned commit. Set `FIXTURES` to that directory's absolute path.

```sh
cargo test --locked
ORT_DISABLE_TELEMETRY=1 TOKENIZERS_PARALLELISM=false \
  ./target/release/headroom-kompress-native \
  --runtime "$ORT" --tokenizer "$TOK" --model "$MODEL" --verify "$FIXTURES"
```

The unit tests do not load the model. The separate verification command
checks the complete fixture-set digest, then compares text byte for byte,
both word counts, and the ratio within 1e-6. Success requires
`checked=30 compressed=22 short=8 failures=0`. The eight short inputs are
expected unchanged, not skipped tests. Missing artifacts or fixtures fail.

With the five worker path/pin variables above exported, run from the
repository root to exercise an actual proxy with a loopback HTTP/WS echo
server, an upstream fixture and a temporary SQLite store:

```sh
cargo build --locked -p headroom-cli
python3 scripts/verify_proxy_046.py target/debug/headroom --fixtures "$FIXTURES"
```

For a separate preflight run, add `--preflight` to the verification
command above. It checks disabled modes, a bad pin, listener authorization,
empty CCR storage before traffic and the handshake, then sends the same
requests. This does not replace verification of the default lazy profile.

Use an optimized worker. On slow or busy CPUs even a valid request may
exceed the 20 s deadline and pass through unchanged. The test treats such
a timeout as a failure, not as evidence of parity.
