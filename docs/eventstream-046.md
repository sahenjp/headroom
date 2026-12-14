# EventStream checks for v0.46.0

The default relay still forwards bytes unchanged. No gateway credentials,
provider routing or signing are enabled by these checks.

## Fixed-origin binary validation

On `headroom native-proxy` or the standalone `headroom-proxy` example,
`--bedrock-validate-eventstream-crc true` opts into checking the prelude,
declared frame lengths and both CRCs before forwarding each original frame.
The flag overrides `HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC`;
omit both for the original relay. Explicit `false` is refused. This option
cannot be combined with the dedicated Vertex caller profile.

The check covers successful POSTs to `/model/ID/invoke-with-response-stream`
and `/model/ID/converse-stream` on the existing fixed origin. Expect HTTP
200 and a single `application/vnd.amazon.eventstream` content type with
identity encoding. No SSE conversion or typed header decoding occurs here.
The limit per frame is the smaller of 32 MiB and `--max-body-bytes`. A
missing or invalid first frame returns HTTP 502; a later error interrupts
the stream without emitting the invalid frame. Non-success HTTP responses
keep the existing error path. These checks do not guarantee that an entire
reply will arrive or that the provider's application payload is valid.

## Caller contract

* `EventStreamParser::new()` checks both CRCs by default and caps a single
  message at 32 MiB. Feed bounded chunks with `push`, drain with
  `next_message` until it returns `Ok(None)`, and reject any buffered
  bytes at EOF. Drop the parser on error. The cap is **not** a limit on
  queued bytes if a caller keeps pushing without draining.
* `parse_eventstream` reads the first message only. `MessageBuilder` is
  for fixtures; use `try_build` for variable-length fields. An oversized
  name, value or total is rejected instead of wrapping its wire length.
* `OutputMode::from_accept` selects the caller's desired representation.
  Binary consumers retain the original frames; `translate_message` does
  not reconstruct those bytes. It handles the pinned helper's event names
  and single-line payloads, not arbitrary provider-specific JSON codecs.
* The port redacts exception previews and rejects raw line breaks and
  unsafe event names instead of emitting ambiguous SSE. The comparison
  measures exception **kinds**, not exception text. These are deliberate
  differences. The explicit header preview helper is not a redactor.

## Reproduction

Use a trusted checkout of `headroomlabs-ai/headroom` at
`af9f752c802aa9f249aa5be89e10f3f6bccb5623` and locked, already available
Cargo dependencies. Never point the verifier at an untrusted compiler,
source tree or binary. The probe checks source hashes before compiling
the two reference modules.

```sh
cargo test --locked --offline -p headroom-proxy --lib --test bedrock --test sse_contract_046
cargo build --locked --offline -p headroom-proxy --lib
python3 -IB scripts/verify_eventstream_046.py \
  --upstream "$UPSTREAM" --port "$PWD" --target "$TARGET/debug" \
  --candidate-proxy "$TARGET/debug/libheadroom_proxy.rlib" \
  --rustc "$RUSTC_PATH"
```

`TARGET` is the local Cargo target directory; `RUSTC_PATH` is the actual
compiler matching the artifacts. To check an independently compiled
upstream proxy library as well, append `--reference-target "$REF_TARGET/debug"`
and `--reference-proxy "$REF_RLIB"` from the **same toolchain**. The
reference source wrapper otherwise uses the candidate's dependencies.
The script verifies parser and translator tests plus all 22,578 synthetic
transcript records. These include repeated chunk boundaries, not 22,578
distinct production requests. This is not a cloud dispatch qualification.
