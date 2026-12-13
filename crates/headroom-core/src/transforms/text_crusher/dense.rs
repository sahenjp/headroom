//! Dense-script selection adapted from v0.46.0 TextCrusher (Apache-2.0).
//! See NOTICE. The caller keeps its original guards and configuration.
//! Scoring keys may be folded; output is always selected from the input.

use super::preview::{self, dense as is_cjk};
use super::{TextCrusherConfig, TextCrusherResult};
use icu_segmenter::{
    SentenceSegmenter, SentenceSegmenterBorrowed, WordSegmenter, WordSegmenterBorrowed,
};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

mod reference_unicode;
use reference_unicode::{ReferenceChar, ReferenceStr};

// ICU segmenters resolved ONCE and reused (compiled_data is static, so the
// borrowed view is 'static). A fresh segmenter per call would dominate this
// compressor's request-path budget -- compress() tokenizes every segment.
static SENTENCE_SEGMENTER: LazyLock<SentenceSegmenterBorrowed<'static>> =
    LazyLock::new(|| SentenceSegmenter::new(Default::default()));
static WORD_SEGMENTER: LazyLock<WordSegmenterBorrowed<'static>> =
    LazyLock::new(|| WordSegmenter::new_dictionary(Default::default()));

/// Token count for the reported ratio: ASCII whitespace words for non-CJK
/// (unchanged), CJK-aware tokens when CJK is present. Whitespace-splitting would
/// count a space-free CJK string as ONE token, making compression_ratio nonsense
/// (a newline-joined N-segment output looks like N tokens vs a 1-token input).
fn count_tokens(s: &str) -> usize {
    if s.chars().any(is_cjk) {
        tokens(s).len()
    } else {
        s.split_whitespace().count()
    }
}

const KEYWORDS: [&str; 10] = [
    "error",
    "exception",
    "failed",
    "failure",
    "fail",
    "warning",
    "traceback",
    "assert",
    "todo",
    "fixme",
];

fn passthrough(content: &str, n_segments: usize) -> TextCrusherResult {
    let toks = count_tokens(content);
    TextCrusherResult {
        compressed: content.to_string(),
        original_tokens: toks,
        compressed_tokens: toks,
        compression_ratio: 1.0,
        kept_segments: n_segments,
        total_segments: n_segments,
    }
}

pub(super) fn compress(
    cfg: &TextCrusherConfig,
    content: &str,
    context: &str,
    ratio: f64,
) -> TextCrusherResult {
    let ratio = ratio.clamp(0.05, 1.0);
    let Some(segments) = split_segments_icu(content) else {
        return preview::unchanged(content, 0);
    };
    if segments.len() < cfg.min_segments_for_crush {
        return passthrough(content, segments.len());
    }

    let n = segments.len();
    let total_bytes: usize = segments.iter().map(|s| s.len()).sum();
    // .max(1) so a tiny input never truncates the budget to 0 (which would
    // admit nothing and silently fall back to a 100% passthrough).
    let target_bytes = ((total_bytes as f64 * ratio) as usize).max(1);

    let seg_tokens: Vec<Vec<String>> = segments.iter().map(|s| tokens(s)).collect();

    // CJK content: relevance via a local BM25 over the ICU word tokens (the
    // shared ASCII BM25Scorer scores zero terms for CJK). Dispatch on the
    // CONTENT only -- pure-ASCII content keeps the shared scorer even when
    // the query is CJK, so English output stays byte-identical.
    let relevance: Vec<f64> = if segments.iter().any(|s| s.chars().any(is_cjk)) {
        relevance_cjk(&seg_tokens, context)
    } else {
        let seg_refs: Vec<&str> = segments.iter().map(|s| s.as_str()).collect();
        // The only dense characters may have been trimmed (e.g. U+3000).
        preview::relevance(&seg_refs, context)
    };

    let mut scores = vec![0.0f64; n];
    for i in 0..n {
        let recency = (i as f64 + 1.0) / n as f64;
        let rel = relevance.get(i).copied().unwrap_or(0.0);
        // CJK segments have no spaces, so split_whitespace yields one giant
        // "word" and zero salience; use the already-computed ICU tokens.
        let (salient, word_count) = if segments[i].chars().any(is_cjk) {
            let s = seg_tokens[i].iter().filter(|w| is_salient(w)).count();
            (s, seg_tokens[i].len())
        } else {
            let words: Vec<&str> = segments[i].split_whitespace().collect();
            (words.iter().filter(|w| is_salient(w)).count(), words.len())
        };
        let salience = salient as f64 / (word_count as f64 + 1.0);
        let mut score =
            cfg.w_recency * recency + cfg.w_relevance * rel + cfg.w_salience * salience;
        if segments[i].len() < cfg.min_segment_chars {
            score *= 0.25;
        }
        scores[i] = score;
    }

    // Highest score first; stable tiebreak by index for determinism.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        scores[b]
            .partial_cmp(&scores[a])
            .unwrap_or(Ordering::Equal)
            .then(a.cmp(&b))
    });

    let mut kept = vec![false; n];
    let mut seen: HashSet<String> = HashSet::new();
    let mut kept_bytes = 0usize;
    let mut kept_count = 0usize;
    for &i in &order {
        if kept_bytes >= target_bytes {
            break;
        }
        let sh = shingles(&seg_tokens[i], 3);
        if !sh.is_empty() {
            let covered =
                sh.iter().filter(|s| seen.contains(*s)).count() as f64 / sh.len() as f64;
            if covered >= cfg.near_dup_threshold {
                continue; // near-duplicate: most shingles already kept
            }
        }
        kept[i] = true;
        kept_count += 1;
        for s in sh {
            seen.insert(s);
        }
        kept_bytes += segments[i].len();
    }

    if kept_count == 0 {
        return passthrough(content, n);
    }

    let compressed = (0..n)
        .filter(|&i| kept[i])
        .map(|i| segments[i].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let orig_tok = count_tokens(content);
    let comp_tok = count_tokens(&compressed);
    TextCrusherResult {
        compression_ratio: if orig_tok > 0 {
            comp_tok as f64 / orig_tok as f64
        } else {
            1.0
        },
        compressed,
        original_tokens: orig_tok,
        compressed_tokens: comp_tok,
        kept_segments: kept_count,
        total_segments: n,
    }
}

/// CJK path: ICU/UAX#29 sentence boundaries per line, then the length fallback.
fn split_segments_icu(text: &str) -> Option<Vec<String>> {
    let seg = *SENTENCE_SEGMENTER;
    let mut out = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut prev = 0usize;
        for b in seg.segment_str(trimmed) {
            if b > prev {
                split_long(&mut out, trimmed[prev..b].trim())?;
                prev = b;
            }
        }
        if prev < trimmed.len() {
            split_long(&mut out, trimmed[prev..].trim())?;
        }
    }
    Some(out)
}

// Enforce the bound as sentences and fallback pieces arrive, before allocating
// another segment or constructing any per-segment tokens and score maps.
fn push_segment(out: &mut Vec<String>, s: &str) -> Option<()> {
    if !s.is_empty() {
        if out.len() >= preview::MAX_SEGMENTS {
            return None;
        }
        out.push(s.to_owned());
    }
    Some(())
}

/// Split terminator-sparse CJK at secondary punctuation or a hard char cap.
fn split_long(out: &mut Vec<String>, s: &str) -> Option<()> {
    if s.chars().count() <= 60 || !s.chars().any(is_cjk) {
        return push_segment(out, s);
    }
    let mut start = 0;
    let mut count = 0;
    for (i, c) in s.char_indices() {
        count += 1;
        let soft = c.is_whitespace() || matches!(c, '、' | '，' | '；' | '：' | '·' | '…');
        if (soft && count >= 20) || count >= 40 {
            let end = i + c.len_utf8();
            push_segment(out, s[start..end].trim())?;
            start = end;
            count = 0;
        }
    }
    push_segment(out, s[start..].trim())
}

/// Word-unit tokenization for shingles/relevance, dispatched on content: ICU
/// word segmentation for CJK, the original ASCII alnum-run tokenizer otherwise.
fn tokens(text: &str) -> Vec<String> {
    if text.chars().any(is_cjk) {
        tokens_icu(text)
    } else {
        tokens_ascii(text)
    }
}

/// ASCII path (unchanged): lowercased alphanumeric/underscore runs.
fn tokens_ascii(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric_046() || c == '_' {
            for lc in c.lower_046() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Fold full-width ASCII variants (Ａ-Ｚ, ０-９, full-width punctuation) to their
/// half-width form, and the ideographic space to a normal space. Real CJK text
/// mixes these with normal ASCII; folding makes a token match regardless of
/// width. Only the internal token KEY is folded -- the kept output stays verbatim.
fn width_fold(c: char) -> char {
    match c as u32 {
        0xFF01..=0xFF5E => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        0x3000 => ' ',
        _ => c,
    }
}

/// CJK path: ICU WordSegmenter (dictionary) word units; width-folded, lowercased.
fn tokens_icu(text: &str) -> Vec<String> {
    let seg = *WORD_SEGMENTER;
    let mut out = Vec::new();
    let mut prev = 0usize;
    for b in seg.segment_str(text) {
        if b > prev {
            let w = text[prev..b].trim();
            if !w.is_empty() && w.chars().any(|c| c.is_alphanumeric_046()) {
                out.push(w.chars().map(width_fold).collect::<String>().lower_046());
            }
            prev = b;
        }
    }
    out
}

/// BM25 over ICU tokens. Unlike the non-CJK scorer, this uses corpus
/// frequencies, k1=1.2, b=0.75 and no identifier bonus. Normalize by the
/// maximum so relevance still fits the weights shared with plain prose.
fn relevance_cjk(seg_tokens: &[Vec<String>], context: &str) -> Vec<f64> {
    use std::collections::HashMap;
    let n = seg_tokens.len();
    // Fix the order of floating-point accumulation across requests.
    let qtokens: BTreeSet<String> = tokens(context).into_iter().collect();
    if n == 0 || qtokens.is_empty() {
        return vec![0.0; n];
    }
    let mut df: HashMap<&str, usize> = HashMap::new();
    for toks in seg_tokens {
        let uniq: HashSet<&str> = toks.iter().map(|s| s.as_str()).collect();
        for t in uniq {
            *df.entry(t).or_insert(0) += 1;
        }
    }
    let nf = n as f64;
    let idf = |t: &str| -> f64 {
        let d = *df.get(t).unwrap_or(&0) as f64;
        (((nf - d + 0.5) / (d + 0.5)) + 1.0).ln()
    };
    let (k1, b) = (1.2_f64, 0.75_f64);
    let avgdl = (seg_tokens.iter().map(|t| t.len()).sum::<usize>() as f64 / nf).max(1.0);
    let mut out = vec![0.0f64; n];
    for (i, toks) in seg_tokens.iter().enumerate() {
        let mut tf: HashMap<&str, usize> = HashMap::new();
        for t in toks {
            *tf.entry(t.as_str()).or_insert(0) += 1;
        }
        let dl = toks.len() as f64;
        let mut score = 0.0;
        for q in &qtokens {
            if let Some(&f) = tf.get(q.as_str()) {
                let f = f as f64;
                score += idf(q) * (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * dl / avgdl));
            }
        }
        out[i] = score;
    }
    let max = out.iter().cloned().fold(0.0f64, f64::max);
    if max > 0.0 {
        for s in &mut out {
            *s /= max;
        }
    }
    out
}

fn shingles(words: &[String], k: usize) -> HashSet<String> {
    let mut set = HashSet::new();
    if words.is_empty() {
        return set;
    }
    if words.len() < k {
        // Short segment: emit every sub-window (1..=len) so identical/overlapping
        // short segments still near-dup-match each other. (They can't match a
        // longer segment's k-grams, but short segments are score-penalized and
        // rarely survive selection anyway.)
        for size in 1..=words.len() {
            for w in words.windows(size) {
                set.insert(w.join("\u{1}"));
            }
        }
        return set;
    }
    for w in words.windows(k) {
        set.insert(w.join("\u{1}"));
    }
    set
}

/// A word carries specific, hard-to-reconstruct information if it has a digit,
/// is an error/status keyword, is ALLCAPS (2+ letters), or is a dotted
/// identifier (`foo.bar`).
fn is_salient(word: &str) -> bool {
    if word.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    let lower = word
        .trim_matches(|c: char| !c.is_alphanumeric_046())
        .lower_046();
    if KEYWORDS.contains(&lower.as_str()) {
        return true;
    }
    let alpha: Vec<char> = word.chars().filter(|c| c.is_alphabetic_046()).collect();
    if alpha.len() >= 2 && alpha.iter().all(|c| c.is_uppercase_046()) {
        return true;
    }
    if let Some(dot) = word.find('.') {
        let a = &word[..dot];
        let b = &word[dot + 1..];
        if !a.is_empty()
            && !b.is_empty()
            && a.chars()
                .next()
                .is_some_and(|c| c.is_alphabetic_046() || c == '_')
            && b.chars()
                .next()
                .is_some_and(|c| c.is_alphabetic_046() || c == '_')
        {
            return true;
        }
    }
    false
}
