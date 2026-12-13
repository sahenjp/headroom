//! Bounded no-store v0.46.0 selection for prose without CJK characters.
//! Adapted from the pinned Rust TextCrusher and BM25 scorer (see NOTICE).
//! Score metadata is whitespace words; this is not a provider tokenizer.
use super::{TextCrusherConfig, TextCrusherResult};
use regex::Regex;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

const MAX_CONTENT: usize = 128 * 1024;
const MAX_QUERY: usize = 1024;
pub(super) const MAX_SEGMENTS: usize = 8192;

pub(super) fn dense(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF |
        0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x2FA1F)
}

pub(super) fn unchanged(text: &str, count: usize) -> TextCrusherResult {
    let words = text.split_whitespace().count();
    TextCrusherResult {
        compressed: text.to_owned(),
        original_tokens: words,
        compressed_tokens: words,
        compression_ratio: 1.0,
        total_segments: count,
        kept_segments: count,
    }
}

// Avoid the large-input fallback becoming a second, unbounded scorer.
// On rejection, zero segments means segmentation was skipped or stopped.
pub(super) fn refused(text: &str, query: &str, ratio: f64) -> Option<TextCrusherResult> {
    (text.len() > MAX_CONTENT
        || query.len() > MAX_QUERY
        || !ratio.is_finite()
        || crate::ccr::contains_ccr_marker(text)
        || text.contains("Retrieve full diff: hash="))
    .then(|| unchanged(text, 0))
}

// A period inside an identifier, version, decimal or address isn't a
// boundary. A newline is always a boundary, irrespective of punctuation.
fn segments(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    for line in text.split('\n').map(str::trim).filter(|s| !s.is_empty()) {
        let mut start = 0;
        let mut terminal = false;
        for (offset, c) in line.char_indices() {
            if terminal && c.is_whitespace() {
                result.push(line[start..offset].trim());
                start = offset + c.len_utf8();
            }
            terminal = matches!(c, '.' | '?' | '!');
        }
        let last = line[start..].trim();
        if !last.is_empty() {
            result.push(last);
        }
    }
    result
}

// Deliberately not the corpus-IDF scorer used by other transforms. The
// release uses ln(2), k1=1.5, repeated query terms and a long-identifier
// bonus, including UUIDs as a single term. Iterate matched terms in sorted
// order for the same floating-point accumulation as the reference.
static TERM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|\b\d{4,}\b|[a-z0-9_]+",
    )
    .expect("static relevance pattern")
});

pub(super) fn relevance(lines: &[&str], query: &str) -> Vec<f64> {
    let lower = query.to_lowercase();
    let mut terms = BTreeMap::<&str, usize>::new();
    for term in TERM.find_iter(&lower) {
        *terms.entry(term.as_str()).or_default() += 1;
    }
    if terms.is_empty() {
        return vec![0.0; lines.len()];
    }
    // Retain only frequencies of actual matches. The borrowed keys refer
    // to the query, not to each temporary lowercase copy of a segment.
    let mut total = 0usize;
    let mut docs = Vec::with_capacity(lines.len());
    for line in lines {
        let mut matched = BTreeMap::<&str, usize>::new();
        let mut n = 0;
        for term in TERM.find_iter(&line.to_lowercase()) {
            n += 1;
            if let Some((&word, _)) = terms.get_key_value(term.as_str()) {
                *matched.entry(word).or_default() += 1;
            }
        }
        total += n;
        docs.push((n, matched));
    }
    let average = total as f64 / lines.len().max(1) as f64;
    docs.into_iter()
        .map(|(length, matched)| {
            let mut long = false;
            let mut score = 0.0;
            for (term, count) in matched {
                long |= term.len() >= 8;
                let tf = count as f64;
                let norm = tf + 1.5 * (1.0 - 0.75 + 0.75 * length as f64 / average);
                score += (2.0_f64.ln() * (tf * 2.5) / norm) * terms[term] as f64;
            }
            (score / 10.0 + if long { 0.3 } else { 0.0 }).min(1.0)
        })
        .collect()
}

fn salient(word: &str) -> bool {
    if word.bytes().any(|b| b.is_ascii_digit()) {
        return true;
    }
    let bare = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    if matches!(
        bare.as_str(),
        "error"
            | "exception"
            | "failed"
            | "failure"
            | "fail"
            | "warning"
            | "traceback"
            | "assert"
            | "todo"
            | "fixme"
    ) {
        return true;
    }
    let mut letters = word.chars().filter(|c| c.is_alphabetic());
    if letters.clone().take(2).count() == 2 && letters.all(char::is_uppercase) {
        return true;
    }
    let starts_identifier = |s: &str| s.starts_with(|c: char| c.is_alphabetic() || c == '_');
    word.split_once('.')
        .is_some_and(|(a, b)| starts_identifier(a) && starts_identifier(b))
}

// The relevance tokens and overlap tokens are different in the release.
// Use all sub-windows for short segments and word trigrams otherwise.
fn shingles(line: &str) -> HashSet<String> {
    let words: Vec<_> = line
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
        .map(|word| {
            word.chars()
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .collect();
    let min = if words.len() < 3 { 1 } else { 3 };
    let mut result = HashSet::new();
    for size in min..=words.len().min(3) {
        for slice in words.windows(size) {
            result.insert(slice.join("\u{1}"));
        }
    }
    result
}

pub(super) fn compress(
    cfg: &TextCrusherConfig,
    text: &str,
    query: &str,
    ratio: f64,
) -> TextCrusherResult {
    let lines = segments(text);
    let n = lines.len();
    if n == 0 || n < cfg.min_segments_for_crush || n > MAX_SEGMENTS {
        return unchanged(text, n);
    }
    let mut scores = relevance(&lines, query);
    let mut bytes = 0;
    for (i, line) in lines.iter().enumerate() {
        bytes += line.len();
        let mut words = 0;
        let mut specific = 0;
        for word in line.split_whitespace() {
            words += 1;
            specific += usize::from(salient(word));
        }
        let recency = (i + 1) as f64 / n as f64;
        let salience = specific as f64 / (words + 1) as f64;
        scores[i] =
            cfg.w_recency * recency + cfg.w_relevance * scores[i] + cfg.w_salience * salience;
        if line.len() < cfg.min_segment_chars {
            scores[i] *= 0.25;
        }
    }
    let mut order: Vec<_> = (0..n).collect();
    order.sort_by(|&a, &b| {
        scores[b]
            .partial_cmp(&scores[a])
            .unwrap_or(Ordering::Equal)
            .then(a.cmp(&b))
    });
    let target = ((bytes as f64 * ratio.clamp(0.05, 1.0)) as usize).max(1);
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    let mut used = 0;
    for i in order {
        if used >= target {
            break;
        }
        let here = shingles(lines[i]);
        if !here.is_empty() {
            let covered = here.intersection(&seen).count() as f64 / here.len() as f64;
            if covered >= cfg.near_dup_threshold {
                continue;
            }
        }
        seen.extend(here);
        selected.push(i);
        used += lines[i].len();
    }
    if selected.is_empty() {
        return unchanged(text, n);
    }
    selected.sort_unstable();
    let compressed = selected
        .iter()
        .map(|&i| lines[i])
        .collect::<Vec<_>>()
        .join("\n");
    let before = text.split_whitespace().count();
    let after = compressed.split_whitespace().count();
    TextCrusherResult {
        compressed,
        original_tokens: before,
        compressed_tokens: after,
        compression_ratio: after as f64 / before as f64,
        kept_segments: selected.len(),
        total_segments: n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transforms::text_crusher::TextCrusher;

    #[test]
    fn sentence_boundaries_and_overlap_preserve_identifiers() {
        assert_eq!(
            segments("  v3.14 queue.check?   Yes!\r\nFirst line\n\nΑΒΓ. next   "),
            ["v3.14 queue.check?", "Yes!", "First line", "ΑΒΓ.", "next"]
        );
        assert_eq!(shingles("ΟΣ").into_iter().next().unwrap(), "οσ");
        assert_eq!(shingles("alpha beta").len(), 3);
        assert_eq!(shingles("alpha beta gamma delta").len(), 2);
        assert_eq!(shingles("!!!").len(), 0);
    }

    #[test]
    fn repeated_query_terms_and_uuid_bonus_do_not_match_uuid_fragments() {
        let uuid = "550e8400-e29b-41d4-a716-000000000003";
        let docs = [uuid, "550e8400", "elsewhere"];
        let once = relevance(&docs, uuid);
        let twice = relevance(&docs, &format!("{uuid} {uuid}"));
        assert_eq!(once[1..], [0.0, 0.0]);
        assert!((once[0] - (2_f64.ln() / 10.0 + 0.3)).abs() < 1e-12);
        assert!((twice[0] - (2_f64.ln() / 5.0 + 0.3)).abs() < 1e-12);
    }

    #[test]
    fn word_counts_and_global_coverage_are_independent_of_whitespace() {
        let raw = "Alpha beta gamma.\nDelta epsilon zeta.\nOK!\nOK!\nOK!\nOK!";
        let out = TextCrusher::default().compress(raw, "", Some(1.0));
        assert_eq!(
            out.compressed,
            "Alpha beta gamma.\nDelta epsilon zeta.\nOK!"
        );
        assert_eq!((out.total_segments, out.kept_segments), (6, 3));
        assert_eq!((out.original_tokens, out.compressed_tokens), (10, 7));
        assert_eq!(out.compression_ratio, 0.7);
    }

    #[test]
    fn bounded_preview_refuses_without_truncation_or_emptying_output() {
        let small = "A short sentence about travel and weather. ".repeat(12);
        for (text, query, ratio) in [
            ("a".repeat(MAX_CONTENT + 1), "", 0.5),
            (small.clone(), &"x".repeat(MAX_QUERY + 1), 0.5),
            (small.clone(), "", f64::NAN),
            (format!("{small}<<ccr:123456789abc>>"), "", 0.5),
            (
                format!("{small}Retrieve full diff: hash=123456789abc"),
                "",
                0.5,
            ),
            ("go! ".repeat(MAX_SEGMENTS + 1), "", 0.5),
        ] {
            let out = TextCrusher::default().compress(&text, query, Some(ratio));
            assert_eq!(out.compressed, text);
            assert_eq!(out.original_tokens, out.compressed_tokens);
            assert_eq!(out.compression_ratio, 1.0);
        }
        let out = TextCrusher::default().compress(&small, "", Some(0.0));
        assert_eq!(out.kept_segments, 1);
        assert_eq!(
            out.compressed,
            small.split_once(". ").unwrap().0.to_owned() + "."
        );
    }
}
