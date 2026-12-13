# Headroom v0.46.0 TextCrusher preview

This optional Rust library and one-shot command use the
[pinned TextCrusher](https://github.com/headroomlabs-ai/headroom/tree/af9f752c802aa9f249aa5be89e10f3f6bccb5623/crates/headroom-core/src/transforms/text_crusher)
and its original BM25 scorer. They extract sentences from **plain prose**.
Keep your source: this is **lossy** and does not create a recovery entry.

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

The command reads one UTF-8 JSON object through EOF, not a stream. Fields:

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
This separate Cargo workspace is not loaded by the main CLI, proxy or MCP.
It does not change their defaults, permission checks or CCR keys. There is
no runtime network access, model download, external ICU library or cache.
The locked build uses ICU4X 2.2.0 with compiled data and the dictionary
constructor, without the unused auto/LSTM feature. Cargo can fetch pinned
crates on first build; add `--offline` when they are cached.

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
ratio. It also checks the four upstream module digests, the six captured
files and all registry versions/checksums against the release lock.
These checks are supplemental, not a replacement for the default-core
compatibility report.
