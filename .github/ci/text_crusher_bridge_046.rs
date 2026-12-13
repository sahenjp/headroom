//! CI-only consumer of the port and the independently locked 0.46 adapter.
//! This checks composition, not production routing or default compatibility.
//! The input is a bounded set of synthetic and release test vectors, not a wire API.
#![forbid(unsafe_code)]

use headroom_core::ccr::{ccr_hash, contains_ccr_marker, extract_ccr_hash, pointer_marker};
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_core::transforms::{TextCrusher, TextCrusherResult};
use headroom_store::ccr::CompressionStore;
use headroom_text_046 as adapter;
use std::io::{self, Read};

fn dense(c: char) -> bool {
    // Match the pure core's private dispatch predicate, on content only.
    matches!(c as u32,
        0x3000..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xac00..=0xd7af |
        0xf900..=0xfaff | 0xff00..=0xffef | 0x20000..=0x2fa1f)
}

fn protected(text: &str) -> bool {
    contains_ccr_marker(text) || text.contains("Retrieve full diff: hash=")
}

// Eligibility is supplied explicitly by the test. No producer, role, or
// structured-content permissions are inferred by this preview.
fn preview(
    allowed: bool,
    text: &str,
    query: &str,
    ratio: Option<f64>,
) -> Option<(&'static str, TextCrusherResult)> {
    if !allowed
        || text.len() > adapter::MAX_CONTENT_BYTES
        || query.len() > adapter::MAX_CONTEXT_BYTES
        || ratio.is_some_and(|r| !r.is_finite())
        || protected(text)
        || protected(query)
        || text.contains(['<', '{', '}', '[', ']', '\0'])
        || query.contains(['<', '\0'])
    {
        return None;
    }
    if !text.chars().any(dense) {
        return Some(("core", TextCrusher::default().compress(text, query, ratio)));
    }
    // Transfer the whole selection. Never graft ICU metadata onto a different body.
    let out = adapter::preview(text, query, ratio).ok()?;
    Some((
        "icu",
        TextCrusherResult {
            compressed: out.compressed,
            original_tokens: out.original_tokens,
            compressed_tokens: out.compressed_tokens,
            compression_ratio: out.compression_ratio,
            kept_segments: out.kept_segments,
            total_segments: out.total_segments,
        },
    ))
}

// Require ordered, nonoverlapping UTF-8 spans before storing even a test result.
fn extractive(mut rest: &str, selected: &str) -> bool {
    if protected(selected) || selected.contains("<<ccr:") {
        return false;
    }
    for line in selected.split('\n') {
        if line.is_empty() || line.trim() != line {
            return false;
        }
        let Some((_, tail)) = rest.split_once(line) else {
            return false;
        };
        rest = tail;
    }
    true
}

fn recover(
    store: Option<&CompressionStore>,
    original: &str,
    selected: &str,
) -> Option<(String, String)> {
    let store = store?;
    if selected == original || !extractive(original, selected) {
        return None;
    }
    let key = ccr_hash(original);
    let marked = format!("{selected}\n{}", pointer_marker(&key));
    let counter = EstimatingTokenCounter::new();
    let before = counter.count_text(original);
    let after = counter.count_text(&marked);
    if marked.len() >= original.len() || after >= before {
        return None;
    }
    // The store uses estimates including the marker, never the ICU word units.
    let saved = store
        .store_original(
            original,
            selected,
            before as i64,
            after as i64,
            None,
            Some("text_crusher_046"),
        )
        .ok()?;
    if saved != key || !store.matches_original(&key, original) {
        return None;
    }
    let read_key = extract_ccr_hash(&marked)?;
    let entry = store.retrieve(&read_key)?;
    if read_key != key
        || entry.hash != key
        || entry.original_content != original
        || entry.compressed_content != selected
        || entry.original_tokens != before as i64
        || entry.compressed_tokens != after as i64
        || entry.retrieval_count != 1
    {
        return None;
    }
    Some((marked, entry.original_content))
}

fn guard_checks() {
    assert_eq!(adapter::MAX_CONTENT_BYTES, 128 * 1024);
    assert_eq!(adapter::MAX_CONTEXT_BYTES, 1024);
    let sample = "東京大学。\r\n".repeat(8);
    let mut refusals = 0;
    let mut refuse = |allowed, text: &str, query: &str, ratio| {
        assert!(preview(allowed, text, query, ratio).is_none());
        refusals += 1;
    };
    refuse(false, &sample, "", None);
    for marker in [
        "<<ccr:123456789abc>>",
        "<<ccr:unfinished",
        "Retrieve more: hash=123456789abc",
        "Retrieve original: hash=123456789abc",
        "Retrieve full diff: hash=123456789abc",
    ] {
        refuse(true, &format!("{sample}{marker}"), "", None);
        refuse(true, &sample, marker, None);
    }
    for suffix in ["[1]", "{}", "<tag>", "\0"] {
        refuse(true, &format!("{sample}{suffix}"), "", None);
    }
    refuse(true, &sample, "\0", None);
    for ratio in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        refuse(true, &sample, "", Some(ratio));
    }
    refuse(true, &"東".repeat(43691), "", None);
    refuse(true, &sample, &("é".repeat(512) + "x"), None);
    assert_eq!(
        preview(true, "one example.", "東京", None).unwrap().0,
        "core"
    );

    let store = CompressionStore::open_memory().unwrap();
    let raw = format!("First. 東京。 Third. Last. {sample}");
    assert!(extractive(&raw, "東京。\nLast."));
    let invalid = [
        "",
        "Invented.",
        "Last.\nFirst.",
        "First.\nFirst.",
        "First.\n",
        " First.",
        "First.\nrst.",
        "東京。\n<<ccr:123456789abc>>",
    ];
    for bad in invalid {
        assert!(!extractive(&raw, bad));
        assert!(recover(Some(&store), &raw, bad).is_none());
    }
    assert!(recover(None, &raw, "First.").is_none());
    assert!(recover(Some(&store), "First. Last.", "First.").is_none());
    assert!(recover(Some(&store), &raw, &raw).is_none());
    assert_eq!(store.stats().unwrap().entries, 0);
    print!(
        "{}\0{refusals}\0{}\0",
        adapter::UPSTREAM_REVISION,
        invalid.len()
    );
}

// Test framing: NUL-delimited UTF-8 fields. Report the exact ratio bits and
// full bytes of both paths, separate from the marked and recovered strings.
fn emit(result: &TextCrusherResult) {
    print!(
        "{}\0{}\0{}\0{:016x}\0{}\0{}\0",
        result.compressed,
        result.original_tokens,
        result.compressed_tokens,
        result.compression_ratio.to_bits(),
        result.kept_segments,
        result.total_segments,
    );
}

fn main() {
    guard_checks();
    let mut vectors = String::new();
    io::stdin()
        .take(65537)
        .read_to_string(&mut vectors)
        .unwrap();
    assert!(vectors.len() <= 65536 && vectors.ends_with('\0'));
    let mut fields = vectors.split_terminator('\0');
    while let Some(target) = fields.next() {
        let ratio = (target != "-").then(|| target.parse::<f64>().unwrap());
        let query = fields.next().unwrap();
        let text = fields.next().unwrap();
        let (route, result) = preview(true, text, query, ratio).unwrap();
        let baseline = TextCrusher::default().compress(text, query, ratio);
        let store = CompressionStore::open_memory().unwrap();
        let restored = recover(Some(&store), text, &result.compressed);
        let changed = result.compressed != text;
        assert_eq!(restored.is_some(), changed);
        assert_eq!(store.stats().unwrap().entries, usize::from(changed));
        print!("{route}\0");
        emit(&baseline);
        emit(&result);
        let (marked, original) = restored.unwrap_or_default();
        print!("{marked}\0{original}\0");
    }
}
