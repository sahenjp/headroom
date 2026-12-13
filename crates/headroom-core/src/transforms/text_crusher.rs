//! Extractive prose compression, with no I/O or implicit worker.
//!
//! Both paths use a UTF-8 byte budget and global word trigrams. Content
//! containing CJK uses the v0.46.0 ICU dictionary and sentence boundaries.

mod dense;
mod preview;

/// Configuration for [`TextCrusher`].
#[derive(Debug, Clone, PartialEq)]
pub struct TextCrusherConfig {
    /// Target keep fraction, clamped to 0.05–1.0 (UTF-8 bytes).
    pub target_ratio: f64,
    /// Weight of segment recency (later segments score higher).
    pub w_recency: f64,
    /// Weight of BM25 relevance against the conversation context.
    pub w_relevance: f64,
    /// Weight of cue-word salience.
    pub w_salience: f64,
    /// Downweight segments shorter than this UTF-8 byte length.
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
    /// Input tokens (ICU words for CJK, whitespace words otherwise).
    pub original_tokens: usize,
    /// Output tokens (ICU words for CJK, whitespace words otherwise).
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
    /// Stop dense segmentation if it would exceed 8,192 segments, and
    /// return the original text with zero segment counts. Non-CJK prose
    /// over the same limit is also preserved.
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
        dense::compress(&self.config, content, context, ratio)
    }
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
    fn short_segments_are_penalized_but_never_merged() {
        let content = "Hi there. Ok. This is a much longer sentence with details inside.";
        let result = crusher().compress(content, "", Some(0.5));
        assert_eq!(
            result.total_segments, 3,
            "v0.46.0 penalizes but does not merge"
        );
        let cjk = "駅。\n川。\nこれは別の文です。";
        let dense = crusher().compress(cjk, "", Some(0.5));
        assert_eq!((dense.total_segments, dense.kept_segments), (3, 3));
        assert_eq!(dense.compressed, cjk);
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
        for text in ["first line\nsecond line", "一行目\n二行目"] {
            assert_eq!(crusher().compress(text, "", None).total_segments, 2);
        }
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

    #[test]
    fn cjk_release_capture_preserves_selection_and_all_counts() {
        // Same input and expected output as v0.46.0 unicode_d46b3fb761b1.
        let sentence = |i: usize| format!("句子 {i} 描述了系统在主题 {i} 上的行为细节。");
        let text = (0..12).map(sentence).collect::<Vec<_>>().join(" ");
        let expected = (7..12).map(sentence).collect::<Vec<_>>().join("\n");
        let out = crusher().compress(&text, "系统", Some(0.4));
        assert_eq!(out.compressed, expected);
        assert_eq!((out.original_tokens, out.compressed_tokens), (144, 60));
        assert_eq!((out.kept_segments, out.total_segments), (5, 12));
        assert_eq!(out.compression_ratio.to_bits(), (60.0_f64 / 144.0).to_bits());
    }

    #[test]
    fn dense_dispatch_is_based_on_content_not_the_query() {
        let text = "First line.\nSecond line.\nThird line.\nFourth line.\nFifth line.\nLast line.";
        let cfg = TextCrusherConfig::default();
        assert_eq!(
            crusher().compress(text, "配送 ＡＰＩ", Some(0.4)),
            preview::compress(&cfg, text, "配送 ＡＰＩ", 0.4)
        );
        let mixed = "東京ＡＰＩで出荷を確認。\r\nPlain text in English.\n東京から大阪まで。\n\
                     上海的公交系统。\n요청 번호 8입니다。\nCheck status 42.";
        let cfg = TextCrusherConfig {
            min_segments_for_crush: 7,
            ..cfg
        };
        let out = TextCrusher::new(cfg).compress(mixed, "API", Some(0.2));
        assert_eq!(out.compressed, mixed);
        assert_eq!((out.total_segments, out.kept_segments), (6, 6));
        let kept = crusher().compress(mixed, "API", Some(0.2));
        assert!(kept.kept_segments < 6);
        assert!(kept.compressed.lines().all(|s| mixed.contains(s)));
    }

    #[test]
    fn dense_limits_and_retrieval_markers_precede_segmentation() {
        let body = "東京の倉庫から出荷しました。".repeat(20);
        for (text, query) in [
            ("界".repeat(128 * 1024 / 3 + 1), String::new()),
            (body.clone(), "界".repeat(1024 / 3 + 1)),
            (format!("{body}Retrieve original: hash=123456789abc"), String::new()),
            (format!("{body}Retrieve more: hash=123456789abc"), String::new()),
            (format!("{body}<<ccr:123456789abc>>"), String::new()),
        ] {
            let out = crusher().compress(&text, &query, Some(0.2));
            assert_eq!(out.compressed, text);
            assert_eq!((out.total_segments, out.kept_segments), (0, 0));
            assert_eq!(out.original_tokens, out.compressed_tokens);
        }
    }

    #[test]
    fn dense_config_keeps_its_own_weights_and_coverage_threshold() {
        let body = "東京 API。\r\n福岡 cloud。\r\n京都 river。\r\n\
                    大阪 train。\r\n千葉 sea。\r\n奈良 temple。\r\n";
        let cfg = TextCrusherConfig {
            target_ratio: 0.1,
            w_recency: 0.0,
            w_relevance: 0.0,
            w_salience: 0.0,
            min_segment_chars: 0,
            near_dup_threshold: 1.0,
            min_segments_for_crush: 6,
        };
        let first = TextCrusher::new(cfg.clone()).compress(body, "奈良", None);
        assert_eq!(first.compressed, "東京 API。");
        assert_eq!((first.original_tokens, first.compressed_tokens), (12, 2));
        let recency = crusher().compress(body, "", Some(0.1));
        assert_eq!(recency.compressed, "奈良 temple。");
        let duplicates = "東京大学。\r\n".repeat(8);
        let out = crusher().compress(&duplicates, "", Some(1.0));
        assert_eq!(out.compressed, "東京大学。");
        assert_eq!((out.total_segments, out.kept_segments), (8, 1));
        let off = TextCrusher::new(TextCrusherConfig {
            near_dup_threshold: 1.01,
            ..cfg
        })
        .compress(&duplicates, "", Some(1.0));
        assert_eq!((off.total_segments, off.kept_segments), (8, 8));
    }

    #[test]
    fn dense_segment_limit_includes_sparse_fallback_pieces() {
        let limit = "界\n".repeat(8192);
        let out = crusher().compress(&limit, "", None);
        assert_eq!(out.total_segments, 8192);
        let sparse = format!("{}{}", "界\n".repeat(8191), "界".repeat(61));
        for text in [limit + "界", sparse] {
            let out = crusher().compress(&text, &"q".repeat(1024), Some(0.4));
            assert_eq!(out.compressed, text);
            assert_eq!((out.total_segments, out.kept_segments), (0, 0));
            assert_eq!(out.original_tokens, out.compressed_tokens);
            assert_eq!(out.compression_ratio.to_bits(), 1.0_f64.to_bits());
        }
    }

    #[test]
    fn dense_sparse_lines_and_exact_byte_limits() {
        let sparse = "界".repeat(121);
        let out = crusher().compress(&sparse, "", None);
        assert_eq!((out.total_segments, out.kept_segments), (4, 4));
        assert_eq!(out.compressed, sparse);

        let text = format!("界{}", " ".repeat(128 * 1024 - "界".len()));
        let query = "x".repeat(1024);
        let allowed = crusher().compress(&text, &query, None);
        assert_eq!((allowed.total_segments, allowed.kept_segments), (1, 1));
        assert_eq!(allowed.compressed, text);
        let oversize = crusher().compress(&text, &(query + "x"), None);
        assert_eq!((oversize.total_segments, oversize.kept_segments), (0, 0));
        assert_eq!(oversize.compressed, text);
    }
}
