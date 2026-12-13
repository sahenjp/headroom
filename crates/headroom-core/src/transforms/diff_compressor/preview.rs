// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../../NOTICE and ../../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom af9f752, crates/headroom-core/src/
// transforms/diff_compressor.rs. Preview only: no external store, tracing
// or raw payload logging. Merge overlapping ranges and bound arithmetic.

use super::{DiffCompressionResult, DiffCompressor};
use md5::{Digest, Md5};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::Instant;

/// Per-line-change weight in the change-density base term. The base score is
/// `min(CHANGE_DENSITY_CAP, change_count * CHANGE_DENSITY_WEIGHT)`.
const SCORE_CHANGE_DENSITY_WEIGHT: f64 = 0.03;
/// Cap on the change-density base term; beyond this, additional changes
/// don't keep raising the score.
const SCORE_CHANGE_DENSITY_CAP: f64 = 0.3;
/// Boost added per matching word from the user-query context that appears in
/// the hunk content (case-insensitive substring match).
const SCORE_CONTEXT_WORD_WEIGHT: f64 = 0.2;
const SCORE_CONTEXT_MIN_WORD_LEN: usize = 2;
const SCORE_PRIORITY_PATTERN_BOOST: f64 = 0.3;
/// Cap on the total hunk score after all boosts.
const SCORE_TOTAL_CAP: f64 = 1.0;

/// In-process observations only. File names and normalization details can
/// contain private data. Do not log them without a deliberate redaction policy.
#[derive(Debug, Clone, Default)]
pub struct DiffCompressorStats {
    pub input_lines: usize,
    pub output_lines: usize,
    /// `output_lines / input_lines`. 1.0 means no compression (or input was
    /// returned unchanged); lower is more aggressive compression.
    pub compression_ratio: f64,

    pub files_total: usize,
    pub files_kept: usize,
    /// Names (`old_file -> new_file` from the diff header) of files dropped
    /// when `max_files` fired. Empty unless that cap engaged.
    pub files_dropped: Vec<String>,

    pub hunks_total: usize,
    pub hunks_kept: usize,
    pub hunks_dropped: usize,
    /// Per-file hunk drop counts. Stable iteration order via `BTreeMap`.
    pub hunks_dropped_per_file: BTreeMap<String, usize>,

    pub context_lines_input: usize,
    pub context_lines_kept: usize,
    pub context_lines_trimmed: usize,

    /// Lines in the largest hunk we kept. Useful for spotting cases where
    /// a single oversized hunk dominates the output.
    pub largest_hunk_kept_lines: usize,
    /// Lines in the largest hunk we dropped (per-file cap). 0 if none dropped.
    pub largest_hunk_dropped_lines: usize,

    pub file_mode_normalizations: Vec<(String, String)>,

    pub binary_files_simplified: Vec<String>,

    /// Non-fatal parser hiccups: unrecognized line patterns, malformed
    /// hunk headers, etc. Surfacing them rather than dropping silently.
    pub parse_warnings: Vec<String>,

    pub processing_duration_us: u64,

    /// True if the CCR cache_key was attached to the output (compression
    /// saved >20% of lines AND `enable_ccr` was true).
    pub cache_key_emitted: bool,
    /// When `cache_key_emitted == false`, why. e.g. `"below threshold"`,
    /// `"ccr disabled"`, `"input below min_lines_for_ccr"`.
    pub ccr_skipped_reason: Option<String>,
}

impl DiffCompressor {
    pub fn config(&self) -> &super::DiffCompressorConfig {
        &self.config
    }

    /// Return the v0.46 no-store rendering. Its MD5-derived hint is for
    /// byte compatibility, not authentication or retrieval. For a local
    /// store, use [`Self::compress_for_ccr`] and verify the write instead.
    pub fn compress(&self, content: &str, context: &str) -> DiffCompressionResult {
        self.compress_with_stats(content, context).0
    }

    /// Same rendering with omitted sections and lossy normalizations exposed.
    pub fn compress_with_stats(
        &self,
        content: &str,
        context: &str,
    ) -> (DiffCompressionResult, DiffCompressorStats) {
        let start = Instant::now();
        let mut stats = DiffCompressorStats::default();

        let lines: Vec<&str> = content.split('\n').collect();
        let original_line_count = lines.len();
        stats.input_lines = original_line_count;

        // Short-circuit 1: input below CCR threshold → pass through unchanged.
        // This is the information-preservation path: a 5-line diff isn't worth
        // compressing and the original carries all the signal.
        if original_line_count < self.config.min_lines_for_ccr {
            stats.output_lines = original_line_count;
            stats.compression_ratio = 1.0;
            stats.ccr_skipped_reason = Some("input below min_lines_for_ccr".into());
            stats.processing_duration_us = start.elapsed().as_micros() as u64;
            return (pass_through_result(content, original_line_count), stats);
        }

        // Parse the unified diff into files + hunks (and any pre-diff
        // content — commit headers, email headers — which gets re-emitted
        // verbatim by `format_output`).
        let parsed = parse_diff(&lines);
        let pre_diff_lines = parsed.pre_diff_lines;
        let mut diff_files = parsed.files;
        stats.parse_warnings = parsed.parse_warnings;
        stats.files_total = diff_files.len();
        stats.hunks_total = diff_files.iter().map(|f| f.hunks.len()).sum();
        stats.context_lines_input = diff_files
            .iter()
            .flat_map(|f| f.hunks.iter())
            .map(|h| h.context_lines)
            .sum();

        // Short-circuit 2: parser found no diff sections → pass through.
        // Same info-preservation rationale: malformed or non-diff input is
        // returned verbatim rather than emitted as an empty compressed result.
        if diff_files.is_empty() {
            stats.output_lines = original_line_count;
            stats.compression_ratio = 1.0;
            stats.ccr_skipped_reason = Some("no diff sections parsed".into());
            stats.processing_duration_us = start.elapsed().as_micros() as u64;
            return (pass_through_result(content, original_line_count), stats);
        }

        // Score hunks by relevance to the user query (used only if
        // `max_hunks_per_file` fires).
        score_hunks(&mut diff_files, context);

        if diff_files.len() > self.config.max_files {
            diff_files.sort_by(|a, b| {
                let a_changes = a.total_additions() + a.total_deletions();
                let b_changes = b.total_additions() + b.total_deletions();
                b_changes.cmp(&a_changes)
            });
            let dropped: Vec<DiffFile> = diff_files.split_off(self.config.max_files);
            stats.files_dropped = dropped
                .iter()
                .map(|f| format!("{} -> {}", f.old_file, f.new_file))
                .collect();
        }
        stats.files_kept = diff_files.len();

        for file in diff_files.iter() {
            let label = format!("{} -> {}", file.old_file, file.new_file);
            // File-mode normalization: any original mode line not literally
            // `new file mode 100644` / `deleted file mode 100644` is lost on
            // emit. Includes `100755` (executable), `100600` (private),
            // `120000` (symlink), `160000` (gitlink/submodule), etc.
            if let Some(orig) = &file.original_new_file_mode_line {
                if orig != "new file mode 100644" {
                    stats
                        .file_mode_normalizations
                        .push((label.clone(), orig.clone()));
                }
            }
            if let Some(orig) = &file.original_deleted_file_mode_line {
                if orig != "deleted file mode 100644" {
                    stats
                        .file_mode_normalizations
                        .push((label.clone(), orig.clone()));
                }
            }
            // Binary detail: any line richer than the bare `Binary files
            // differ` (which is virtually all of them — git emits filenames)
            // gets simplified on emit.
            if let Some(orig) = &file.original_binary_line {
                if orig != "Binary files differ" {
                    stats.binary_files_simplified.push(orig.clone());
                }
            }
        }

        // Compress each file's hunks: cap count, then trim context.
        let mut compressed_files: Vec<DiffFile> = Vec::with_capacity(diff_files.len());
        let mut total_additions = 0usize;
        let mut total_deletions = 0usize;
        let mut hunks_kept_total = 0usize;
        let mut hunks_removed_total = 0usize;
        let mut largest_kept = 0usize;
        let mut largest_dropped = 0usize;
        let mut context_kept_total = 0usize;

        for file in diff_files {
            total_additions += file.total_additions();
            total_deletions += file.total_deletions();

            let original_hunk_count = file.hunks.len();
            let file_label = format!("{} -> {}", file.old_file, file.new_file);

            let (selected, dropped) = select_hunks(file.hunks, self.config.max_hunks_per_file);
            let dropped_count = dropped.len();
            if dropped_count > 0 {
                stats
                    .hunks_dropped_per_file
                    .insert(file_label, dropped_count);
                let max_dropped = dropped.iter().map(|h| h.lines.len()).max().unwrap_or(0);
                if max_dropped > largest_dropped {
                    largest_dropped = max_dropped;
                }
            }

            // Trim context inside each kept hunk. Trimming can split a hunk
            // in two, so the kept/removed counts stay per original hunk.
            let selected_count = selected.len();
            let mut compressed_hunks: Vec<DiffHunk> = Vec::with_capacity(selected_count);
            for hunk in selected {
                for trimmed in reduce_context(&hunk, self.config.max_context_lines) {
                    if trimmed.lines.len() > largest_kept {
                        largest_kept = trimmed.lines.len();
                    }
                    context_kept_total += trimmed.context_lines;
                    compressed_hunks.push(trimmed);
                }
            }

            hunks_kept_total += selected_count;
            hunks_removed_total += original_hunk_count - selected_count;

            compressed_files.push(DiffFile {
                hunks: compressed_hunks,
                ..file
            });
        }

        stats.hunks_kept = hunks_kept_total;
        stats.hunks_dropped = hunks_removed_total;
        stats.context_lines_kept = context_kept_total;
        stats.context_lines_trimmed = stats.context_lines_input.saturating_sub(context_kept_total);
        stats.largest_hunk_kept_lines = largest_kept;
        stats.largest_hunk_dropped_lines = largest_dropped;

        let files_affected = compressed_files.len();

        let mut compressed_output = format_output(
            &pre_diff_lines,
            &compressed_files,
            files_affected,
            total_additions,
            total_deletions,
            hunks_removed_total,
        );
        let compressed_line_count = count_split_lines(&compressed_output);

        let savings_threshold = self.config.min_compression_ratio_for_ccr;
        let mut cache_key: Option<String> = None;
        if self.config.enable_ccr
            && (compressed_line_count as f64) < (original_line_count as f64) * savings_threshold
        {
            let key = md5_hex_24(content);
            compressed_output.push('\n');
            compressed_output.push_str(&format!(
                "[{} lines compressed to {}. Retrieve full diff: hash={}]",
                original_line_count, compressed_line_count, key
            ));
            cache_key = Some(key);
            stats.cache_key_emitted = true;
        } else if !self.config.enable_ccr {
            stats.ccr_skipped_reason = Some("ccr disabled".into());
        } else {
            stats.ccr_skipped_reason = Some(format!(
                "compression ratio {:.3} above threshold {:.3}",
                if original_line_count == 0 {
                    1.0
                } else {
                    compressed_line_count as f64 / original_line_count as f64
                },
                savings_threshold
            ));
        }

        stats.output_lines = compressed_line_count;
        stats.compression_ratio = if original_line_count == 0 {
            1.0
        } else {
            compressed_line_count as f64 / original_line_count as f64
        };
        stats.processing_duration_us = start.elapsed().as_micros() as u64;

        let result = DiffCompressionResult {
            compressed: compressed_output,
            original_line_count,
            compressed_line_count,
            files_affected,
            additions: total_additions,
            deletions: total_deletions,
            hunks_kept: hunks_kept_total,
            hunks_removed: hunks_removed_total,
            cache_key,
        };

        (result, stats)
    }
}

#[derive(Debug, Clone)]
struct DiffHunk {
    header: String,
    lines: Vec<String>,
    additions: usize,
    deletions: usize,
    context_lines: usize,
    /// Relevance score; only meaningful when `max_hunks_per_file` fires.
    score: f64,
}

#[derive(Debug, Clone)]
struct DiffFile {
    header: String,
    old_file: String,
    new_file: String,
    hunks: Vec<DiffHunk>,
    is_binary: bool,
    is_new_file: bool,
    is_deleted_file: bool,
    rename_lines: Vec<String>,
    /// Full original `new file mode <NNNNNN>` line if present. Captured so
    /// we can detect when emit-time normalization to `100644` lost the
    /// executable bit (or any other mode signal).
    original_new_file_mode_line: Option<String>,
    /// Full original `deleted file mode <NNNNNN>` line if present.
    original_deleted_file_mode_line: Option<String>,
    /// Full original `Binary files X and Y differ` line if present.
    /// Captured so we can detect when emit simplifies to `Binary files differ`.
    original_binary_line: Option<String>,
}

impl DiffFile {
    fn total_additions(&self) -> usize {
        self.hunks.iter().map(|h| h.additions).sum()
    }
    fn total_deletions(&self) -> usize {
        self.hunks.iter().map(|h| h.deletions).sum()
    }
}

fn hunk_header_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"^(?:",
            // Regular @@ ... @@
            r"@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@",
            r"|",
            // 3-way merge @@@ ... @@@
            r"@@@ -\d+(?:,\d+)? -\d+(?:,\d+)? \+\d+(?:,\d+)? @@@",
            r"|",
            // 4-way merge @@@@ ... @@@@
            r"@@@@ -\d+(?:,\d+)? -\d+(?:,\d+)? -\d+(?:,\d+)? \+\d+(?:,\d+)? @@@@",
            r")(.*)$"
        ))
        .expect("static regex compiles")
    })
}

/// Extracts the new-file starting line number (`+N`) from any hunk header,
/// regardless of whether it's regular or combined-diff. Used for in-order
/// resort after middle-hunk selection.
fn hunk_new_range_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\+(\d+)").expect("static regex compiles"))
}

fn diff_git_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^diff --git a/(.+) b/(.+)$").expect("static regex compiles"))
}

fn diff_combined_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^diff --combined (.+)$").expect("static regex compiles"))
}

fn diff_cc_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^diff --cc (.+)$").expect("static regex compiles"))
}

/// Returns true if `line` is any kind of `diff --…` file-section header
/// (regular `--git`, or the combined-diff `--combined` / `--cc` variants).
fn is_diff_header(line: &str) -> bool {
    diff_git_regex().is_match(line)
        || diff_combined_regex().is_match(line)
        || diff_cc_regex().is_match(line)
}

fn old_file_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^--- (a/(.+)|/dev/null)$").expect("static regex compiles"))
}

fn new_file_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\+\+\+ (b/(.+)|/dev/null)$").expect("static regex compiles"))
}

fn binary_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^Binary files .+ differ$").expect("static regex compiles"))
}

struct ParsedDiff {
    pre_diff_lines: Vec<String>,
    files: Vec<DiffFile>,
    parse_warnings: Vec<String>,
}

fn parse_diff(lines: &[&str]) -> ParsedDiff {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current_file: Option<DiffFile> = None;
    let mut current_hunk: Option<DiffHunk> = None;
    let mut pre_diff_lines: Vec<String> = Vec::new();
    let warnings: Vec<String> = Vec::new();

    for &line in lines {
        if is_diff_header(line) {
            if let Some(h) = current_hunk.take() {
                if let Some(f) = current_file.as_mut() {
                    f.hunks.push(h);
                }
            }
            if let Some(f) = current_file.take() {
                files.push(f);
            }
            current_file = Some(DiffFile {
                header: line.to_string(),
                old_file: String::new(),
                new_file: String::new(),
                hunks: Vec::new(),
                is_binary: false,
                is_new_file: false,
                is_deleted_file: false,
                rename_lines: Vec::new(),
                original_new_file_mode_line: None,
                original_deleted_file_mode_line: None,
                original_binary_line: None,
            });
            continue;
        }

        if current_file.is_none() {
            pre_diff_lines.push(line.to_string());
            continue;
        }

        if let Some(f) = current_file.as_mut() {
            if line.starts_with("new file mode") {
                f.is_new_file = true;
                f.original_new_file_mode_line = Some(line.to_string());
            } else if line.starts_with("deleted file mode") {
                f.is_deleted_file = true;
                f.original_deleted_file_mode_line = Some(line.to_string());
            } else if line.starts_with("rename ")
                || line.starts_with("similarity ")
                || line.starts_with("copy ")
                || line.starts_with("dissimilarity ")
            {
                f.rename_lines.push(line.to_string());
            } else if binary_regex().is_match(line) {
                f.is_binary = true;
                f.original_binary_line = Some(line.to_string());
            }
        }

        // `--- a/file` or `--- /dev/null`.
        if old_file_regex().is_match(line) {
            if let Some(f) = current_file.as_mut() {
                f.old_file = line.to_string();
            }
            continue;
        }

        // `+++ b/file` or `+++ /dev/null`.
        if new_file_regex().is_match(line) {
            if let Some(f) = current_file.as_mut() {
                f.new_file = line.to_string();
            }
            continue;
        }

        // Hunk header.
        if hunk_header_regex().is_match(line) {
            if let Some(h) = current_hunk.take() {
                if let Some(f) = current_file.as_mut() {
                    f.hunks.push(h);
                }
            }
            current_hunk = Some(DiffHunk {
                header: line.to_string(),
                lines: Vec::new(),
                additions: 0,
                deletions: 0,
                context_lines: 0,
                score: 0.0,
            });
            continue;
        }

        // Hunk content.
        if let Some(h) = current_hunk.as_mut() {
            let parents = hunk_parents(&h.header);
            if parents > 1 && !line.starts_with('\\') {
                let (added, deleted) = combined_change(line, parents);
                if deleted {
                    h.deletions += 1;
                } else if added {
                    h.additions += 1;
                } else {
                    h.context_lines += 1;
                }
                h.lines.push(line.to_string());
            } else if line.starts_with('+') && !line.starts_with("+++") {
                h.additions += 1;
                h.lines.push(line.to_string());
            } else if line.starts_with('-') && !line.starts_with("---") {
                h.deletions += 1;
                h.lines.push(line.to_string());
            } else if line.starts_with(' ') || line.is_empty() {
                h.context_lines += 1;
                h.lines.push(line.to_string());
            } else {
                // "Other" line: `\ No newline at end of file`, trailing
                // junk like comments, etc. Append verbatim — the context
                // trim later decides whether it survives based on
                // proximity to a `+`/`-` line.
                h.lines.push(line.to_string());
            }
        }
    }

    if let Some(h) = current_hunk.take() {
        if let Some(f) = current_file.as_mut() {
            f.hunks.push(h);
        }
    }
    if let Some(f) = current_file.take() {
        files.push(f);
    }

    ParsedDiff {
        pre_diff_lines,
        files,
        parse_warnings: warnings,
    }
}

/// Priority patterns matching `headroom.transforms.error_detection.PRIORITY_PATTERNS_DIFF`:
/// ERROR + IMPORTANCE + SECURITY. Used in scoring so error-relevant hunks
/// survive `max_hunks_per_file` capping.
fn priority_patterns() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            Regex::new(r"(?i)\b(error|exception|fail(?:ed|ure)?|fatal|critical|crash|panic)\b")
                .unwrap(),
            Regex::new(r"(?i)\b(important|note|todo|fixme|hack|xxx|bug|fix)\b").unwrap(),
            Regex::new(r"(?i)\b(security|auth|password|secret|token)\b").unwrap(),
        ]
    })
}

/// True for CJK ideographs, kana, and Hangul.
fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

/// CJK character bigrams from the CJK runs of a (lowercased) query. A spaceless
/// CJK query rarely appears verbatim in a hunk, but its bigrams do, so these let
/// a CJK query still boost the hunks it partially overlaps.
fn cjk_bigrams(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut run: Vec<char> = Vec::new();
    for c in text.chars() {
        if is_cjk_char(c) {
            run.push(c);
        } else {
            for w in run.windows(2) {
                out.insert(w.iter().collect::<String>());
            }
            run.clear();
        }
    }
    for w in run.windows(2) {
        out.insert(w.iter().collect::<String>());
    }
    out
}

fn score_hunks(files: &mut [DiffFile], context: &str) {
    let context_lower = context.to_lowercase();
    let context_words: Vec<&str> = context_lower.split_whitespace().collect();
    // Spaceless CJK queries don't survive whitespace-splitting into matchable
    // words; add CJK character bigrams so they can still boost overlapping hunks.
    let cjk_bg = cjk_bigrams(&context_lower);

    for file in files.iter_mut() {
        for hunk in file.hunks.iter_mut() {
            let mut score: f64 = 0.0;
            // Base score from change density (capped).
            score += (hunk.additions as f64 + hunk.deletions as f64) * SCORE_CHANGE_DENSITY_WEIGHT;
            if score > SCORE_CHANGE_DENSITY_CAP {
                score = SCORE_CHANGE_DENSITY_CAP;
            }

            let hunk_content_lower = hunk.lines.join("\n").to_lowercase();

            for word in &context_words {
                if word.len() > SCORE_CONTEXT_MIN_WORD_LEN && hunk_content_lower.contains(word) {
                    score += SCORE_CONTEXT_WORD_WEIGHT;
                }
            }
            for bg in &cjk_bg {
                if hunk_content_lower.contains(bg.as_str()) {
                    score += SCORE_CONTEXT_WORD_WEIGHT;
                }
            }

            for pat in priority_patterns() {
                if pat.is_match(&hunk_content_lower) {
                    score += SCORE_PRIORITY_PATTERN_BOOST;
                    break;
                }
            }

            if score > SCORE_TOTAL_CAP {
                score = SCORE_TOTAL_CAP;
            }
            hunk.score = score;
        }
    }
}

fn select_hunks(hunks: Vec<DiffHunk>, max_per_file: usize) -> (Vec<DiffHunk>, Vec<DiffHunk>) {
    if hunks.len() <= max_per_file {
        return (hunks, Vec::new());
    }
    if hunks.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut indexed: Vec<(usize, DiffHunk)> = hunks.into_iter().enumerate().collect();

    let first = indexed.remove(0);
    let last = if !indexed.is_empty() {
        Some(indexed.pop().unwrap())
    } else {
        None
    };
    let middle: Vec<(usize, DiffHunk)> = indexed;

    let remaining_slots = if last.is_some() {
        max_per_file.saturating_sub(2)
    } else {
        max_per_file.saturating_sub(1)
    };

    // Sort middle by score desc; pick top.
    let mut middle_sorted = middle;
    middle_sorted.sort_by(|a, b| {
        b.1.score
            .partial_cmp(&a.1.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let (kept_middle, dropped_middle): (Vec<_>, Vec<_>) = middle_sorted
        .into_iter()
        .enumerate()
        .partition(|(rank, _)| *rank < remaining_slots);
    let kept_middle: Vec<(usize, DiffHunk)> = kept_middle.into_iter().map(|(_, x)| x).collect();
    let dropped_middle: Vec<DiffHunk> = dropped_middle.into_iter().map(|(_, (_, h))| h).collect();

    // Reassemble in original order using the captured indices.
    let mut selected: Vec<(usize, DiffHunk)> = Vec::with_capacity(max_per_file);
    selected.push(first);
    selected.extend(kept_middle);
    if let Some(l) = last {
        selected.push(l);
    }
    selected.sort_by(|a, b| {
        let la = extract_line_number(&a.1.header);
        let lb = extract_line_number(&b.1.header);
        la.cmp(&lb)
    });

    (
        selected.into_iter().map(|(_, h)| h).collect(),
        dropped_middle,
    )
}

/// Number of `+`/`-` prefix columns on a hunk's lines: one per parent, so 1
/// for `@@` and N for a combined-diff `@@@…` header with N parents.
fn hunk_parents(header: &str) -> usize {
    header
        .bytes()
        .take_while(|&b| b == b'@')
        .count()
        .saturating_sub(1)
        .max(1)
}

/// `(is_addition, is_deletion)` for a combined-diff hunk line. A change can
/// sit in any parent column, e.g. ` -old` / ` +new` against the second parent.
fn combined_change(line: &str, parents: usize) -> (bool, bool) {
    let cols = &line.as_bytes()[..parents.min(line.len())];
    (cols.contains(&b'+'), cols.contains(&b'-'))
}

fn extract_line_number(header: &str) -> usize {
    // Use the dedicated `+N` regex — works for both `@@` and `@@@` headers.
    // The previous implementation captured group(1) of the hunk-header
    // regex, which was the line number for `@@` only; under the new combined
    // diff regex, group(1) is the `@`-prefix.
    if let Some(caps) = hunk_new_range_regex().captures(header) {
        if let Some(m) = caps.get(1) {
            if let Ok(n) = m.as_str().parse::<usize>() {
                return n;
            }
        }
    }
    0
}

/// Trim each hunk's context to `max_context` lines around its changes.
///
/// Dropping context moves where a hunk starts and can leave a gap between
/// two changes, so every contiguous run of kept lines becomes its own hunk
/// with a header recomputed from the original line numbers (the same hunks
/// `git diff -U<max_context>` prints). A hunk that loses no lines keeps its
/// header byte-for-byte.
fn reduce_context(hunk: &DiffHunk, max_context: usize) -> Vec<DiffHunk> {
    let parents = hunk_parents(&hunk.header);
    let change_kind = |l: &str| -> (bool, bool) {
        if parents > 1 {
            combined_change(l, parents)
        } else {
            (l.starts_with('+'), l.starts_with('-'))
        }
    };

    // Lines past the extent the header declares (the empty string left by a
    // trailing newline, a format-patch signature) are not part of the hunk:
    // they never count as a change, ride along with the last run, and are
    // not numbered.
    let ranges = parse_hunk_ranges(&hunk.header, parents);
    let body_len = ranges
        .as_ref()
        .map_or(hunk.lines.len(), |r| hunk_body_len(&hunk.lines, parents, r));

    let signature = (body_len..hunk.lines.len()).find(|&i| hunk.lines[i] == "-- ");

    // An edit before any signature means the header understates its hunk.
    // That is malformed input, so the hunk passes through as it came.
    let understated = hunk.lines[body_len..signature.unwrap_or(hunk.lines.len())]
        .iter()
        .any(|l| {
            let (added, deleted) = change_kind(l);
            added || deleted
        });
    if understated {
        return vec![build_hunk(
            hunk.header.clone(),
            hunk.lines.clone(),
            &change_kind,
            hunk.score,
        )];
    }

    // Indices of `+`/`-` lines.
    let change_positions: Vec<usize> = hunk
        .lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let (added, deleted) = change_kind(l);
            if i < body_len && (added || deleted) {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    let mut keep = std::collections::BTreeSet::new();
    if change_positions.is_empty() {
        keep.extend(0..max_context.min(hunk.lines.len()));
    } else {
        // Indices to keep: each change + `max_context` lines either side.
        // Sorted positions produce monotone intervals. Avoid repeatedly
        // walking the entire hunk when the context radius is very large.
        let mut covered = 0;
        for pos in change_positions {
            let lo = pos.saturating_sub(max_context).max(covered);
            let hi = pos
                .saturating_add(max_context)
                .saturating_add(1)
                .min(hunk.lines.len());
            keep.extend(lo..hi);
            covered = hi;
        }

        for (i, line) in hunk.lines.iter().enumerate() {
            if line.starts_with('\\') {
                keep.insert(i);
            }
        }
    }

    // A format-patch signature and what follows it stay whatever the context
    // radius, up to the blank lines at the very end.
    let last = hunk.lines.iter().rposition(|l| !l.is_empty());
    if let (Some(signature), Some(last)) = (signature, last) {
        keep.extend(signature..=last);
    }

    let untouched = keep.range(..body_len).next().is_none() || keep.len() == hunk.lines.len();
    let Some(ranges) = ranges.filter(|_| !untouched) else {
        // Nothing trimmed, or a header we can't renumber: one hunk under
        // the original header.
        return vec![build_hunk(
            hunk.header.clone(),
            keep.iter().map(|&i| hunk.lines[i].clone()).collect(),
            &change_kind,
            hunk.score,
        )];
    };

    // Split the kept lines into contiguous runs.
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for &i in &keep {
        match runs.last_mut() {
            Some(run) if i >= body_len || run.last() == Some(&(i - 1)) => run.push(i),
            _ => runs.push(vec![i]),
        }
    }

    let marker = "@".repeat(parents + 1);
    let (mut old_next, mut new_next) = (ranges.old_next, ranges.new_next);
    let mut out = Vec::with_capacity(runs.len());
    let mut pos = 0usize;
    for run in runs {
        // Advance the line numbers over everything before this run.
        while pos < run[0] {
            advance(&hunk.lines[pos], parents, &mut old_next, &mut new_next);
            pos += 1;
        }
        let (old_start, new_start) = (old_next.clone(), new_next);
        for &i in run.iter().filter(|&&i| i < body_len) {
            advance(&hunk.lines[i], parents, &mut old_next, &mut new_next);
        }
        pos = run[run.len() - 1] + 1;

        let mut header = marker.clone();
        for (start, next) in old_start.iter().zip(&old_next) {
            header.push_str(&format_range('-', *start, next - start, parents > 1));
        }
        header.push_str(&format_range(
            '+',
            new_start,
            new_next - new_start,
            parents > 1,
        ));
        header.push(' ');
        header.push_str(&marker);
        header.push_str(&ranges.heading);

        out.push(build_hunk(
            header,
            run.iter().map(|&i| hunk.lines[i].clone()).collect(),
            &change_kind,
            hunk.score,
        ));
    }
    out
}

fn build_hunk(
    header: String,
    lines: Vec<String>,
    change_kind: &dyn Fn(&str) -> (bool, bool),
    score: f64,
) -> DiffHunk {
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut context_lines = 0usize;
    for line in &lines {
        let (added, deleted) = change_kind(line);
        if deleted {
            deletions += 1;
        } else if added {
            additions += 1;
        } else {
            context_lines += 1;
        }
    }
    DiffHunk {
        header,
        lines,
        additions,
        deletions,
        context_lines,
        score,
    }
}

/// Line numbers parsed from a hunk header: where each old side (one per
/// parent) and the new side start, how many lines each spans, and the
/// trailing section heading (` def foo():`).
struct HunkRanges {
    old_next: Vec<usize>,
    old_len: Vec<usize>,
    new_next: usize,
    new_len: usize,
    heading: String,
}

/// `None` if the header doesn't have the `@@ -a,b +c,d @@` shape (with one
/// `-` range per parent).
fn parse_hunk_ranges(header: &str, parents: usize) -> Option<HunkRanges> {
    let marker = "@".repeat(parents + 1);
    let rest = header.strip_prefix(&marker)?;
    let end = rest.find(&format!(" {marker}"))?;
    let heading = rest[end + 1 + marker.len()..].to_string();
    let ranges: Vec<&str> = rest[..end].split_whitespace().collect();
    if ranges.len() != parents + 1 {
        return None;
    }
    // Returns (next line number, line count). A zero-length range names the
    // line *before* the hunk, except in a combined header, where it names the
    // next one.
    let parse = |range: &str, sign: char| -> Option<(usize, usize)> {
        let body = range.strip_prefix(sign)?;
        let (start, count) = match body.split_once(',') {
            Some((s, c)) => (s.parse::<usize>().ok()?, c.parse::<usize>().ok()?),
            None => (body.parse::<usize>().ok()?, 1),
        };
        Some((
            if count == 0 && parents == 1 {
                start.checked_add(1)?
            } else {
                start
            },
            count,
        ))
    };
    let old = ranges[..parents]
        .iter()
        .map(|r| parse(r, '-'))
        .collect::<Option<Vec<_>>>()?;
    let (new_next, new_len) = parse(ranges[parents], '+')?;
    Some(HunkRanges {
        old_next: old.iter().map(|&(n, _)| n).collect(),
        old_len: old.iter().map(|&(_, c)| c).collect(),
        new_next,
        new_len,
        heading,
    })
}

/// Number of leading lines that make up the hunk its header describes.
fn hunk_body_len(lines: &[String], parents: usize, ranges: &HunkRanges) -> usize {
    let (mut old, mut new) = (ranges.old_next.clone(), ranges.new_next);
    let done = |old: &[usize], new: usize| {
        new - ranges.new_next >= ranges.new_len
            && old
                .iter()
                .zip(&ranges.old_next)
                .zip(&ranges.old_len)
                .all(|((o, start), len)| o - start >= *len)
    };
    let mut n = 0;
    while n < lines.len() && !done(&old, new) {
        advance(&lines[n], parents, &mut old, &mut new);
        n += 1;
    }
    n
}

/// Step the per-side line numbers over one hunk line.
fn advance(line: &str, parents: usize, old_next: &mut [usize], new_next: &mut usize) {
    if line.starts_with('\\') {
        return;
    }
    let cols = line.as_bytes();
    let col = |j: usize| cols.get(j).copied().unwrap_or(b' ');
    let deleted = (0..parents).any(|j| col(j) == b'-');
    // A deleted line exists only in the parents marked `-`; any other line
    // is in the result and in every parent not marked `+`.
    for (j, next) in old_next.iter_mut().enumerate() {
        let in_parent = if deleted {
            col(j) == b'-'
        } else {
            col(j) != b'+'
        };
        if in_parent {
            *next = next.saturating_add(1);
        }
    }
    if !deleted {
        *new_next = new_next.saturating_add(1);
    }
}

/// One side of a hunk header, as git writes it: ` -12,3`, ` -12` for a
/// single line, and the line before the hunk for an empty range. Combined
/// headers always carry the count and name the next line for an empty range.
fn format_range(sign: char, next_line: usize, count: usize, combined: bool) -> String {
    if combined {
        return format!(" {sign}{next_line},{count}");
    }
    let start = if count == 0 {
        next_line.saturating_sub(1)
    } else {
        next_line
    };
    if count == 1 {
        format!(" {sign}{start}")
    } else {
        format!(" {sign}{start},{count}")
    }
}

fn format_output(
    pre_diff_lines: &[String],
    files: &[DiffFile],
    files_affected: usize,
    total_additions: usize,
    total_deletions: usize,
    hunks_removed: usize,
) -> String {
    let mut out_lines: Vec<String> = Vec::new();

    for l in pre_diff_lines {
        out_lines.push(l.clone());
    }

    for f in files {
        out_lines.push(f.header.clone());

        for l in &f.rename_lines {
            out_lines.push(l.clone());
        }

        if f.is_new_file {
            out_lines.push("new file mode 100644".into());
        } else if f.is_deleted_file {
            out_lines.push("deleted file mode 100644".into());
        }

        if f.is_binary {
            out_lines.push("Binary files differ".into());
            continue;
        }

        if !f.old_file.is_empty() {
            out_lines.push(f.old_file.clone());
        }
        if !f.new_file.is_empty() {
            out_lines.push(f.new_file.clone());
        }

        for h in &f.hunks {
            out_lines.push(h.header.clone());
            for l in &h.lines {
                out_lines.push(l.clone());
            }
        }
    }

    // Summary footer — only when we touched at least one file.
    if hunks_removed > 0 || files_affected > 0 {
        let mut parts = Vec::with_capacity(3);
        parts.push(format!("{} files changed", files_affected));
        parts.push(format!("+{} -{} lines", total_additions, total_deletions));
        if hunks_removed > 0 {
            parts.push(format!("{} hunks omitted", hunks_removed));
        }
        out_lines.push(format!("[{}]", parts.join(", ")));
    }

    out_lines.join("\n")
}

fn pass_through_result(content: &str, line_count: usize) -> DiffCompressionResult {
    DiffCompressionResult {
        compressed: content.to_string(),
        original_line_count: line_count,
        compressed_line_count: line_count,
        files_affected: 0,
        additions: 0,
        deletions: 0,
        hunks_kept: 0,
        hunks_removed: 0,
        cache_key: None,
    }
}

fn count_split_lines(s: &str) -> usize {
    s.split('\n').count()
}

/// v0.46.0 no-store hint only. Never passed to the port's CCR store.
fn md5_hex_24(text: &str) -> String {
    hex::encode(&Md5::digest(text.as_bytes())[..12])
}
