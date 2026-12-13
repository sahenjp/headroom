//! Extractive prose compression, with no I/O or implicit worker.
//!
//! The non-CJK path uses the v0.46.0 byte budget, BM25 scoring and
//! global word trigrams. CJK prose retains the port's local bigram
//! fallback; it is not the release's dictionary-based segmentation.

mod preview;

use std::cmp::Ordering;
use std::collections::HashSet;

use super::{estimate_tokens, Bm25Index};

/// Cue words that raise a segment's salience score.
const CUE_WORDS: &[&str] = &[
    "error",
    "fail",
    "todo",
    "note",
    "important",
    "warning",
    "bug",
    "summary",
];

/// Number of characters at which the salience length factor saturates.
const SALIENCE_LENGTH_BASIS: f64 = 200.0;

/// Configuration for [`TextCrusher`].
#[derive(Debug, Clone, PartialEq)]
pub struct TextCrusherConfig {
    /// Target keep fraction, clamped to 0.05–1.0 (non-CJK: UTF-8 bytes).
    pub target_ratio: f64,
    /// Weight of segment recency (later segments score higher).
    pub w_recency: f64,
    /// Weight of BM25 relevance against the conversation context.
    pub w_relevance: f64,
    /// Weight of cue-word salience.
    pub w_salience: f64,
    /// Short segments are downweighted; the CJK fallback merges them.
    pub min_segment_chars: usize,
    /// Fraction of previously seen shingles at which to skip a segment.
    pub near_dup_threshold: f64,
    /// Inputs with fewer segments are returned unchanged.
    pub min_segments_for_crush: usize,
}

impl Default for TextCrusherConfig {
    fn default() -> Self {
        Self {
            target_ratio: 0.5,
            w_recency: 1.0,
            w_relevance: 2.0,
            w_salience: 1.5,
            min_segment_chars: 12,
            near_dup_threshold: 0.85,
            min_segments_for_crush: 6,
        }
    }
}

/// Deterministic extractive prose compressor.
#[derive(Debug, Clone, Default)]
pub struct TextCrusher {
    /// Tuning knobs.
    pub config: TextCrusherConfig,
}

/// Result of a [`TextCrusher`] run.
#[derive(Debug, Clone, PartialEq)]
pub struct TextCrusherResult {
    /// Compressed text: kept segments trimmed and joined with `\n`.
    pub compressed: String,
    /// Input whitespace words (CJK fallback: estimated tokens).
    pub original_tokens: usize,
    /// Output whitespace words (CJK fallback: estimated tokens).
    pub compressed_tokens: usize,
    /// `compressed_tokens / original_tokens` (1.0 when nothing was crushed).
    pub compression_ratio: f64,
    /// Number of segments kept.
    pub kept_segments: usize,
    /// Number of segments, or zero if rejected before segmentation.
    pub total_segments: usize,
}

impl TextCrusher {
    /// Creates a crusher with the given configuration.
    pub fn new(config: TextCrusherConfig) -> Self {
        Self { config }
    }

    /// Keep selected sentences in input order. This preview is lossy:
    /// callers forwarding results must first provide reliable recovery.
    ///
    /// Preserve inputs larger than 128 KiB, queries larger than 1 KiB,
    /// non-finite ratios, and inputs that already contain recovery markers.
    /// Non-CJK prose over 8,192 segments also passes through unchanged.
    pub fn compress(
        &self,
        content: &str,
        context: &str,
        target_ratio: Option<f64>,
    ) -> TextCrusherResult {
        let ratio = target_ratio.unwrap_or(self.config.target_ratio);
        if let Some(result) = preview::refused(content, context, ratio) {
            return result;
        }
        if !content.chars().any(preview::dense) {
            return preview::compress(&self.config, content, context, ratio);
        }
        self.compress_dense(content, context, target_ratio)
    }

    fn compress_dense(
        &self,
        content: &str,
        context: &str,
        target_ratio: Option<f64>,
    ) -> TextCrusherResult {
        let segments = merge_short(split_sentences(content), self.config.min_segment_chars);
        let total_segments = segments.len();
        let original_tokens = estimate_tokens(content.chars().count());
        if total_segments < self.config.min_segments_for_crush {
            return TextCrusherResult {
                compressed: content.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                compression_ratio: 1.0,
                kept_segments: total_segments,
                total_segments,
            };
        }

        let trimmed: Vec<&str> = segments.iter().map(|s| s.trim()).collect();
        let lengths: Vec<usize> = trimmed.iter().map(|s| s.chars().count()).collect();
        let total_chars: usize = lengths.iter().sum();

        let query = tokenize_cjk_aware(context);
        let docs: Vec<Vec<String>> = trimmed.iter().map(|s| tokenize_cjk_aware(s)).collect();
        let relevance = Bm25Index::new(docs.clone()).normalized_scores(&query);

        let mut scores = vec![0.0; total_segments];
        for i in 0..total_segments {
            let recency = if total_segments > 1 {
                i as f64 / (total_segments - 1) as f64
            } else {
                1.0
            };
            let salience = salience_of(trimmed[i], lengths[i]);
            scores[i] = self.config.w_relevance * relevance[i]
                + self.config.w_recency * recency
                + self.config.w_salience * salience;
        }

        // Score order: highest score first, ties broken by original position.
        let mut order: Vec<usize> = (0..total_segments).collect();
        order.sort_by(|&a, &b| {
            scores[b]
                .partial_cmp(&scores[a])
                .unwrap_or(Ordering::Equal)
                .then(a.cmp(&b))
        });

        let target = target_ratio
            .unwrap_or(self.config.target_ratio)
            .clamp(0.05, 1.0);
        let target_chars = target * total_chars as f64;
        let shingles: Vec<HashSet<String>> = docs.iter().map(|d| word_shingles(d)).collect();

        let mut kept: Vec<usize> = Vec::new();
        let mut kept_chars = 0usize;
        for &index in &order {
            if kept_chars as f64 >= target_chars {
                break;
            }
            let near_dup = kept.iter().any(|&k| {
                shingle_jaccard(&shingles[index], &shingles[k], &docs[index], &docs[k])
                    >= self.config.near_dup_threshold
            });
            if near_dup {
                continue;
            }
            kept.push(index);
            kept_chars += lengths[index];
        }

        if kept.len() == total_segments {
            return TextCrusherResult {
                compressed: content.to_string(),
                original_tokens,
                compressed_tokens: original_tokens,
                compression_ratio: 1.0,
                kept_segments: total_segments,
                total_segments,
            };
        }

        kept.sort_unstable();
        let compressed = kept
            .iter()
            .map(|&i| trimmed[i])
            .collect::<Vec<_>>()
            .join("\n");
        let compressed_tokens = estimate_tokens(compressed.chars().count());
        let compression_ratio = if original_tokens > 0 {
            compressed_tokens as f64 / original_tokens as f64
        } else {
            1.0
        };
        TextCrusherResult {
            compressed,
            original_tokens,
            compressed_tokens,
            compression_ratio,
            kept_segments: kept.len(),
            total_segments,
        }
    }
}

/// Splits text into sentence segments, keeping the trailing punctuation.
fn split_sentences(content: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    for ch in content.chars() {
        current.push(ch);
        if matches!(ch, '.' | '!' | '?' | '\n' | '。' | '！' | '？') {
            segments.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// Merges segments shorter than `min_chars` into their predecessor.
///
/// A short leading segment is held back and merged with the next one; a short
/// trailing segment is appended to the last merged segment.
fn merge_short(segments: Vec<String>, min_chars: usize) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    let mut pending = String::new();
    for segment in segments {
        if pending.is_empty() {
            if segment.trim().chars().count() < min_chars {
                pending = segment;
            } else {
                merged.push(segment);
            }
        } else {
            pending.push_str(&segment);
            if pending.trim().chars().count() >= min_chars {
                merged.push(std::mem::take(&mut pending));
            }
        }
    }
    if !pending.is_empty() {
        match merged.last_mut() {
            Some(last) => last.push_str(&pending),
            None => merged.push(pending),
        }
    }
    merged
}

/// Tokenizes prose into lowercase ASCII words plus CJK bigrams.
///
/// ASCII words keep the historical `[a-zA-Z0-9_]+` behavior. Dense-script
/// runs contribute character bigrams (or one character for a one-character
/// run), which gives BM25 and shingling real identity for Japanese, Chinese
/// and Korean text instead of an empty token set.
fn tokenize_cjk_aware(text: &str) -> Vec<String> {
    fn is_dense(c: char) -> bool {
        matches!(c,
            '\u{1100}'..='\u{11ff}'
            | '\u{3000}'..='\u{303f}'
            | '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{ac00}'..='\u{d7af}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff00}'..='\u{ffef}'
            | '\u{20000}'..='\u{2a6df}')
    }

    fn flush_ascii(buf: &mut String, out: &mut Vec<String>) {
        if !buf.is_empty() {
            out.push(std::mem::take(buf).to_lowercase());
        }
    }
    fn flush_cjk(buf: &mut Vec<char>, out: &mut Vec<String>) {
        if buf.len() == 1 {
            out.push(buf[0].to_string());
        } else {
            for pair in buf.windows(2) {
                out.push(pair.iter().collect());
            }
        }
        buf.clear();
    }

    let mut out = Vec::new();
    let mut ascii = String::new();
    let mut cjk = Vec::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk, &mut out);
            ascii.push(ch);
        } else if is_dense(ch) {
            flush_ascii(&mut ascii, &mut out);
            cjk.push(ch);
        } else {
            flush_ascii(&mut ascii, &mut out);
            flush_cjk(&mut cjk, &mut out);
        }
    }
    flush_ascii(&mut ascii, &mut out);
    flush_cjk(&mut cjk, &mut out);
    out
}

/// Cue-word, digit and length salience of a segment, normalized to `[0, 1]`.
fn salience_of(text: &str, char_len: usize) -> f64 {
    let lower = text.to_lowercase();
    let cues = CUE_WORDS
        .iter()
        .filter(|cue| lower.contains(*cue))
        .count()
        .min(4) as f64;
    let digits = if text.chars().any(|c| c.is_ascii_digit()) || text.contains('%') {
        1.0
    } else {
        0.0
    };
    let length = (char_len as f64 / SALIENCE_LENGTH_BASIS).min(1.0);
    (cues / 4.0) * 0.5 + digits * 0.25 + length * 0.25
}

/// Word 4-shingles of a token list (empty when fewer than four words).
fn word_shingles(tokens: &[String]) -> HashSet<String> {
    if tokens.len() < 4 {
        return HashSet::new();
    }
    tokens.windows(4).map(|w| w.join(" ")).collect()
}

/// Jaccard similarity of two shingle sets.
///
/// Segments with fewer than four words have no shingles; two such segments
/// compare as near-duplicates only when their word lists are identical.
fn shingle_jaccard(
    a: &HashSet<String>,
    b: &HashSet<String>,
    tokens_a: &[String],
    tokens_b: &[String],
) -> f64 {
    if a.is_empty() && b.is_empty() {
        return if tokens_a == tokens_b { 1.0 } else { 0.0 };
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    intersection / union
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crusher() -> TextCrusher {
        TextCrusher::default()
    }

    #[test]
    fn crushes_to_about_the_target_ratio() {
        let content: Vec<String> = (0..12)
            .map(|i| {
                format!(
                    "Segment number {i} talks about topic {i} with plenty of unique filler words."
                )
            })
            .collect();
        let content = content.join(" ");
        let result = crusher().compress(&content, "", Some(0.5));
        assert!(result.kept_segments >= 5, "kept too few: {:?}", result);
        assert!(result.kept_segments <= 8, "kept too many: {:?}", result);
        assert!(result.kept_segments < result.total_segments);
        assert_eq!(result.total_segments, 12);
        assert!(result.compression_ratio > 0.3 && result.compression_ratio < 0.85);
        assert_ne!(result.compressed, content);
    }

    #[test]
    fn kept_text_is_verbatim() {
        let content: Vec<String> = (0..10)
            .map(|i| format!("Sentence {i} carries unique payload words number {i} here."))
            .collect();
        let content = content.join(" ");
        let result = crusher().compress(&content, "", Some(0.5));
        for line in result.compressed.lines() {
            assert!(
                content.contains(line),
                "kept line is not a substring of the input: {line:?}"
            );
        }
    }

    #[test]
    fn near_duplicate_segments_are_suppressed() {
        let a =
            "The quick brown fox jumps over the lazy dog near the river bank every single morning.";
        let a_prime =
            "The quick brown fox jumps over the lazy dog near the river bank every single evening.";
        let mut segments = vec![a.to_string(), a_prime.to_string()];
        for i in 0..8 {
            segments.push(format!(
                "Completely unrelated sentence {i} describing entirely different subject matter."
            ));
        }
        let content = segments.join(" ");
        let result = crusher().compress(&content, "", Some(0.99));
        assert_eq!(result.total_segments, 10);
        assert_eq!(result.kept_segments, 9, "one of the dup pair must drop");
        assert!(result.compressed.contains("evening"));
        assert!(!result.compressed.contains("morning"));
    }

    #[test]
    fn context_relevance_prioritizes_matching_segments() {
        let mut segments: Vec<String> = Vec::new();
        for i in 0..10 {
            let seg = if i == 3 {
                "The database connection pool exhausted all available connections again today."
            } else if i == 7 {
                "A database connection pool leak was detected during the nightly check."
            } else {
                "Generic filler sentence about unrelated everyday topics and plain weather."
            };
            segments.push(seg.to_string());
        }
        let content = segments.join(" ");
        let result = crusher().compress(
            &content,
            "database connection pool exhausted leak",
            Some(0.3),
        );
        assert!(result.compressed.contains("exhausted all available"));
        assert!(result.compressed.contains("leak was detected"));
        assert!(result.kept_segments < result.total_segments);
    }

    #[test]
    fn passthrough_for_short_inputs() {
        let content = "One sentence here. Another one follows. Third one is last.";
        let result = crusher().compress(content, "", Some(0.5));
        assert_eq!(result.compressed, content);
        assert_eq!(result.compression_ratio, 1.0);
        assert_eq!(result.kept_segments, 3);
        assert_eq!(result.total_segments, 3);
    }

    #[test]
    fn short_segments_are_separate_in_the_release_and_merged_in_the_dense_fallback() {
        let content = "Hi there. Ok. This is a much longer sentence with details inside.";
        let result = crusher().compress(content, "", Some(0.5));
        assert_eq!(
            result.total_segments, 3,
            "v0.46.0 penalizes but does not merge"
        );
        let dense = crusher().compress_dense(content, "", Some(0.5));
        assert_eq!(
            dense.total_segments, 2,
            "dense fallback still merges short segments"
        );
        assert_eq!(dense.compressed, content);
        assert_eq!(result.compressed, content);
    }

    #[test]
    fn dense_ratio_floor_applies_to_call_and_config() {
        let text: String = (0..40)
            .map(|i| format!("出荷番号{i:02}の荷物を倉庫で確認しました。"))
            .collect();
        let floor = crusher().compress(&text, "", Some(0.05));
        assert_eq!(
            floor.compressed,
            "出荷番号38の荷物を倉庫で確認しました。\n出荷番号39の荷物を倉庫で確認しました。"
        );
        assert_eq!((floor.kept_segments, floor.total_segments), (2, 40));
        let ordinary = crusher().compress(&text, "", None);
        assert_eq!(ordinary.kept_segments, 20);
        for ratio in [-0.1, 0.0, 0.001, 0.049] {
            let configured = TextCrusher::new(TextCrusherConfig {
                target_ratio: ratio,
                ..Default::default()
            });
            assert_eq!(crusher().compress(&text, "", Some(ratio)), floor);
            assert_eq!(configured.compress(&text, "", None), floor);
            assert_eq!(configured.compress(&text, "", Some(0.5)), ordinary);
        }
    }

    #[test]
    fn dense_ratio_floor_preserves_refusals() {
        let text = "東京で出荷記録を確認しました。".repeat(12);
        for (input, ratio) in [
            (text.clone(), f64::NAN),
            (text.clone(), f64::INFINITY),
            (text.clone(), f64::NEG_INFINITY),
            (format!("{text}<<ccr:0123456789ab>>"), 0.0),
            (format!("{text}Retrieve full diff: hash=0123456789ab"), -0.1),
        ] {
            let out = crusher().compress(&input, "", Some(ratio));
            assert_eq!(out.compressed, input);
            assert_eq!((out.kept_segments, out.total_segments), (0, 0));
            assert_eq!(out.original_tokens, out.compressed_tokens);
            assert_eq!(out.compression_ratio, 1.0);
        }
    }

    #[test]
    fn cjk_sentences_are_not_collapsed_as_empty_near_duplicates() {
        let segments = [
            "東京の交通網は朝の時間帯に大変混雑する。",
            "大阪の地下鉄は観光客にとって使いやすい。",
            "札幌の雪景色は毎年多くの人を引きつける。",
            "福岡の屋台料理は夜の街で人気がある。",
            "京都の寺巡りは春と秋に特に好まれる。",
            "横浜の港には大型船が定期的に入港する。",
        ];
        let content = segments.join("\n");
        let result = crusher().compress(&content, "交通 地下鉄 雪 屋台 寺 港", Some(0.5));
        assert_eq!(result.total_segments, 6);
        assert!(
            result.kept_segments >= 3,
            "distinct CJK sentences must not collapse to one: {result:?}"
        );
    }

    #[test]
    fn cjk_context_terms_select_relevant_sentences() {
        let segments = [
            "猫は静かな窓辺で眠っている。",
            "犬は広い庭で元気に走っている。",
            "鳥は朝日の中で高く鳴いている。",
            "馬は開けた草原を自由に進んでいる。",
            "魚は透明な川の流れに沿って泳ぐ。",
            "兎は柔らかな草の影に隠れている。",
        ];
        let content = segments.join("\n");
        let result = crusher().compress(&content, "透明な川で泳ぐ魚", Some(0.2));
        assert!(
            result.compressed.contains("魚は透明な川"),
            "CJK BM25 relevance lost the fish sentence: {}",
            result.compressed
        );
    }

    #[test]
    fn newline_is_a_sentence_boundary() {
        assert_eq!(split_sentences("first line\nsecond line").len(), 2);
        assert_eq!(split_sentences("一行目\n二行目").len(), 2);
    }

    #[test]
    fn deterministic_for_identical_calls() {
        let content: Vec<String> = (0..12)
            .map(|i| format!("Sentence {i} has a unique set of words about subject {i} today."))
            .collect();
        let content = content.join(" ");
        let first = crusher().compress(&content, "subject words", Some(0.5));
        let second = crusher().compress(&content, "subject words", Some(0.5));
        assert_eq!(first, second);
    }
}
