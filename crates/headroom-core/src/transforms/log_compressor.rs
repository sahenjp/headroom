//! Compressor for build, test and lint logs.
//!
//! [`LogCompressor::compress`] classifies every line as error, warning,
//! stack-trace frame, summary or plain, then keeps: error lines (first and
//! last always, each with up to [`LogCompressorConfig::error_context_lines`]
//! nearby context lines), warnings (deduplicated by normalized text),
//! summary lines, and up to [`LogCompressorConfig::max_stack_traces`] stack
//! traces. Long traces are collapsed to their head plus application-code
//! frames — runtime/stdlib frames (`site-packages`, `node_modules`, cargo
//! registry, `std::`, ...) are replaced with `"[... N frames collapsed]"`.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::ccr;

/// Substrings (any case) that identify a runtime/stdlib stack-trace frame.
///
/// Note: a bare `~/` is deliberately not treated as a runtime marker — user
/// application code commonly lives under `~`; only toolchain locations such
/// as `.rustup` and the cargo registry are matched.
const RUNTIME_MARKERS: &[&str] = &[
    "site-packages",
    "dist-packages",
    "urllib",
    "typing.py",
    "/json/",
    "json.py",
    "/python3",
    "lib/python",
    "cargo/registry",
    "/rustc/",
    ".rustup",
    "std::",
    "core::",
    "alloc::",
    "library/std",
    "library/core",
    "node_modules",
];

/// Log format detected (or requested) for a compression run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Auto-detection requested; `compress` always returns a concrete format.
    Auto,
    /// pytest output.
    Pytest,
    /// cargo/rustc output.
    Cargo,
    /// Jest output.
    Jest,
    /// Anything else.
    Generic,
}

/// Configuration for [`LogCompressor`].
#[derive(Debug, Clone, PartialEq)]
pub struct LogCompressorConfig {
    /// Maximum error lines kept.
    pub max_errors: usize,
    /// Plain context lines kept on either side of a retained event.
    pub error_context_lines: usize,
    /// Always keep the first error line.
    pub keep_first_error: bool,
    /// Always keep the last error line.
    pub keep_last_error: bool,
    /// Maximum stack-trace blocks kept.
    pub max_stack_traces: usize,
    /// Line count at which a stack-trace block is collapsed or truncated.
    pub stack_trace_max_lines: usize,
    /// Maximum warning lines kept.
    pub max_warnings: usize,
    /// Deduplicate warnings by normalized text.
    pub dedupe_warnings: bool,
    /// Always keep summary lines.
    pub keep_summary_lines: bool,
    /// Hard cap on the compressed output line count.
    pub max_total_lines: usize,
    /// Allow a retrieval marker in the store-aware candidate path.
    pub enable_ccr: bool,
    /// Minimum original lines to attempt compression, even with CCR disabled.
    pub min_lines_for_ccr: usize,
    /// Require a strictly smaller compressed/original byte ratio than this for CCR.
    pub min_compression_ratio_for_ccr: f64,
    /// Collapse runtime frames in over-long stack traces.
    pub collapse_runtime_frames: bool,
    /// Head frames kept when collapsing a stack trace.
    pub trace_head_frames: usize,
    /// Application-code frames kept when collapsing a stack trace.
    pub trace_app_frames: usize,
}

impl Default for LogCompressorConfig {
    fn default() -> Self {
        Self {
            max_errors: 10,
            error_context_lines: 3,
            keep_first_error: true,
            keep_last_error: true,
            max_stack_traces: 3,
            stack_trace_max_lines: 20,
            max_warnings: 5,
            dedupe_warnings: true,
            keep_summary_lines: true,
            max_total_lines: 100,
            enable_ccr: true,
            min_lines_for_ccr: 50,
            min_compression_ratio_for_ccr: 0.5,
            collapse_runtime_frames: true,
            trace_head_frames: 3,
            trace_app_frames: 5,
        }
    }
}

/// Compressor for build, test and lint logs.
#[derive(Debug, Clone, Default)]
pub struct LogCompressor {
    /// Tuning knobs.
    pub config: LogCompressorConfig,
}

/// Result of a [`LogCompressor::compress`] run.
#[derive(Debug, Clone, PartialEq)]
pub struct LogCompressionResult {
    /// Compressed log; the original text when nothing was dropped.
    ///
    /// The appended CCR marker line is not counted in
    /// `compressed_line_count` or `compression_ratio`.
    pub compressed: String,
    /// The original input.
    pub original: String,
    /// Line count of the input.
    pub original_line_count: usize,
    /// Number of selected lines, excluding omission and retrieval summaries.
    pub compressed_line_count: usize,
    /// Format detected in the input.
    pub format_detected: LogFormat,
    /// Compressed/original byte ratio before any retrieval marker.
    pub compression_ratio: f64,
    /// CCR cache key of the original content (`None` without a marker).
    pub cache_key: Option<String>,
}

/// Internal per-line classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineClass {
    Error,
    Warning,
    TraceFrame,
    TraceHeader,
    Summary,
    Plain,
}

/// One emitted output line: an original line or an inserted note.
#[derive(Debug, Clone, PartialEq)]
enum OutLine {
    Original(usize),
    Inserted(String),
}

impl LogCompressor {
    /// Creates a compressor with the given configuration.
    pub fn new(config: LogCompressorConfig) -> Self {
        Self { config }
    }

    /// Prepare a marker-bearing candidate for callers with CCR storage.
    ///
    /// This method does not perform I/O. The caller must save the original
    /// under the returned SHA-256 key before publishing the candidate, or
    /// return the original. Never use a reference MD5 hint as a store key.
    pub fn compress_for_ccr(
        &self,
        content: &str,
        context: &str,
        bias: f64,
    ) -> LogCompressionResult {
        let mut result = self.compress(content, context, bias);
        if self.config.enable_ccr
            && result.compressed.len() < content.len()
            && result.compression_ratio < self.config.min_compression_ratio_for_ccr
        {
            let hash = ccr::ccr_hash(content);
            result.compressed.push_str(&format!(
                "\n[{} lines compressed to {}. Retrieve more: hash={hash}]",
                result.original_line_count, result.compressed_line_count,
            ));
            result.cache_key = Some(hash);
        }
        result
    }

    /// Compresses a build/test/lint log without a store, as in v0.46.0.
    ///
    /// The result retains the original but never claims retrieval is possible.
    /// For a storage-backed candidate use [`Self::compress_for_ccr`].
    ///
    /// `context` and `bias` are accepted for signature parity with the
    /// other transforms and reserved for future relevance-based selection;
    /// the current rule-based selection does not use them. Returns the input
    /// unchanged when nothing is dropped.
    pub fn compress(&self, content: &str, context: &str, bias: f64) -> LogCompressionResult {
        let _ = (context, bias);
        // v0.46.0: min_lines_for_ccr gates *selection*, not just the
        // retrieval marker. split('\n') counts the empty final field.
        let original_line_count = content.split('\n').count();
        if original_line_count < self.config.min_lines_for_ccr {
            return LogCompressionResult {
                compressed: content.to_owned(),
                original_line_count,
                compressed_line_count: original_line_count,
                original: content.to_owned(),
                format_detected: LogFormat::Generic,
                compression_ratio: 1.0,
                cache_key: None,
            };
        }
        let lines: Vec<&str> = content.split('\n').collect();
        let format_detected = detect_format(content);

        let mut classes: Vec<LineClass> = lines.iter().map(|l| classify_line(l)).collect();
        promote_numbered_frames(&lines, &mut classes);
        let blocks = find_trace_blocks(&classes);
        let mut block_of: Vec<Option<usize>> = vec![None; lines.len()];
        for (bi, &(start, end)) in blocks.iter().enumerate() {
            for slot in &mut block_of[start..end] {
                *slot = Some(bi);
            }
        }

        let marked = self.mark_kept_lines(&lines, &classes);
        let kept_blocks = self.config.max_stack_traces.min(blocks.len());
        let out = self.assemble(&lines, &classes, &blocks, &block_of, &marked, kept_blocks);

        let out = self.add_plain_context(out, &classes);

        let modified = out.len() < lines.len()
            || out.iter().any(|o| matches!(o, OutLine::Inserted(_)))
            || kept_blocks < blocks.len();
        // Safety: when the keep-rules retain nothing, return the input
        // unchanged instead of an empty body.
        if !modified || out.is_empty() {
            return LogCompressionResult {
                compressed: content.to_string(),
                original: content.to_string(),
                original_line_count,
                compressed_line_count: original_line_count,
                format_detected,
                compression_ratio: 1.0,
                cache_key: None,
            };
        }

        let emitted: HashSet<usize> = out
            .iter()
            .filter_map(|o| match o {
                OutLine::Original(j) => Some(*j),
                OutLine::Inserted(_) => None,
            })
            .collect();
        let mut omitted_levels = [0usize; 4]; // ERROR, FAIL, WARN, INFO
        let mut omitted = 0usize;
        for (index, line) in lines.iter().enumerate() {
            if emitted.contains(&index) {
                continue;
            }
            omitted += 1;
            match severity_of_dropped_line(line) {
                Some("ERROR") => omitted_levels[0] += 1,
                Some("FAIL") => omitted_levels[1] += 1,
                Some("WARN") => omitted_levels[2] += 1,
                Some("INFO") => omitted_levels[3] += 1,
                _ => {}
            }
        }
        let mut body: Vec<String> = out
            .iter()
            .map(|o| match o {
                OutLine::Original(j) => lines[*j].to_string(),
                OutLine::Inserted(s) => s.clone(),
            })
            .collect();
        let compressed_line_count = out.len();
        if omitted > 0 {
            let parts: Vec<String> = ["ERROR", "FAIL", "WARN", "INFO"]
                .iter()
                .zip(omitted_levels)
                .filter(|(_, count)| *count > 0)
                .map(|(name, count)| format!("{count} {name}"))
                .collect();
            if parts.is_empty() {
                body.push(format!("[{omitted} lines omitted]"));
            } else {
                body.push(format!("[{omitted} lines omitted: {}]", parts.join(", ")));
            }
        }
        let compressed = body.join("\n");
        let compression_ratio = compressed.len() as f64 / content.len().max(1) as f64;

        LogCompressionResult {
            compressed,
            original: content.to_string(),
            original_line_count,
            compressed_line_count,
            format_detected,
            compression_ratio,
            cache_key: None,
        }
    }

    /// Add context on both sides of selected entries. Scan disjoint ranges
    /// in order, even for an unusually large radius. A neighbour must never
    /// evict a selected error, duplicate a warning or undo frame collapse.
    fn add_plain_context(&self, out: Vec<OutLine>, classes: &[LineClass]) -> Vec<OutLine> {
        let radius = self.config.error_context_lines;
        let spare = self.config.max_total_lines.saturating_sub(out.len());
        if spare == 0 || radius == 0 || out.is_empty() {
            return out;
        }
        let mut extras = Vec::new();
        let mut covered = 0;
        for item in &out {
            let OutLine::Original(index) = *item else {
                continue;
            };
            let start = covered.max(index.saturating_sub(radius));
            let end = index
                .saturating_add(radius)
                .saturating_add(1)
                .min(classes.len());
            extras.extend(
                (start..end)
                    .filter(|&i| classes[i] == LineClass::Plain)
                    .take(spare - extras.len()),
            );
            if extras.len() == spare {
                break;
            }
            covered = end;
        }
        if extras.is_empty() {
            return out;
        }
        let mut result = Vec::with_capacity(out.len() + extras.len());
        let mut extra = extras.into_iter().peekable();
        for item in out {
            if let OutLine::Original(index) = item {
                while let Some(i) = extra.next_if(|&i| i < index) {
                    result.push(OutLine::Original(i));
                }
            }
            result.push(item);
        }
        result.extend(extra.map(OutLine::Original));
        result
    }

    /// Mark errors, warnings and summaries independently of the context budget.
    fn mark_kept_lines(&self, lines: &[&str], classes: &[LineClass]) -> Vec<bool> {
        let mut marked = vec![false; lines.len()];

        let error_indices: Vec<usize> = (0..lines.len())
            .filter(|&i| classes[i] == LineClass::Error)
            .collect();
        let kept_errors: Vec<usize> = if error_indices.len() <= self.config.max_errors {
            error_indices
        } else {
            let mut selected: Vec<usize> = error_indices[..self.config.max_errors].to_vec();
            if self.config.keep_last_error {
                let last = *error_indices.last().expect("non-empty");
                if !selected.contains(&last) {
                    selected.pop();
                    selected.push(last);
                }
            }
            selected.sort_unstable();
            selected
        };
        for &e in &kept_errors {
            marked[e] = true;
        }

        let mut seen: HashSet<String> = HashSet::new();
        let mut kept_warnings = 0usize;
        for i in 0..lines.len() {
            if classes[i] != LineClass::Warning {
                continue;
            }
            let normalized = normalize_ws(lines[i]);
            if self.config.dedupe_warnings && !seen.insert(normalized) {
                continue;
            }
            if kept_warnings >= self.config.max_warnings {
                continue;
            }
            kept_warnings += 1;
            marked[i] = true;
        }

        if self.config.keep_summary_lines {
            for i in 0..lines.len() {
                if classes[i] == LineClass::Summary {
                    marked[i] = true;
                }
            }
        }
        marked
    }

    /// Walks the input and produces the emitted lines, handling trace blocks
    /// as units (kept, collapsed or truncated; blocks beyond
    /// `max_stack_traces` are dropped entirely).
    fn assemble(
        &self,
        lines: &[&str],
        classes: &[LineClass],
        blocks: &[(usize, usize)],
        block_of: &[Option<usize>],
        marked: &[bool],
        kept_blocks: usize,
    ) -> Vec<OutLine> {
        let mut out: Vec<OutLine> = Vec::new();
        let mut i = 0usize;
        while i < lines.len() {
            if let Some(bi) = block_of[i] {
                let &(start, end) = &blocks[bi];
                if bi < kept_blocks {
                    let block_len = end - start;
                    if block_len <= self.config.stack_trace_max_lines {
                        for j in start..end {
                            out.push(OutLine::Original(j));
                        }
                    } else if self.config.collapse_runtime_frames {
                        out.extend(self.collapse_block(lines, classes, start, end));
                    } else {
                        for j in start..start + self.config.stack_trace_max_lines {
                            out.push(OutLine::Original(j));
                        }
                        out.push(OutLine::Inserted(format!(
                            "[... {} lines elided]",
                            block_len - self.config.stack_trace_max_lines
                        )));
                    }
                }
                i = end;
            } else {
                if marked[i] {
                    out.push(OutLine::Original(i));
                }
                i += 1;
            }
        }
        out.truncate(self.config.max_total_lines);
        out
    }

    /// Collapses one over-long trace block: message/chain-head lines, the
    /// first `trace_head_frames` frames, up to `trace_app_frames`
    /// application-code frames, then `"[... N frames collapsed]"`.
    fn collapse_block(
        &self,
        lines: &[&str],
        classes: &[LineClass],
        start: usize,
        end: usize,
    ) -> Vec<OutLine> {
        let frames: Vec<usize> = (start..end)
            .filter(|&j| classes[j] == LineClass::TraceFrame)
            .collect();
        let head: Vec<usize> = frames
            .iter()
            .take(self.config.trace_head_frames)
            .copied()
            .collect();
        let mut app: Vec<usize> = Vec::new();
        for &f in frames.iter().skip(self.config.trace_head_frames) {
            if app.len() >= self.config.trace_app_frames {
                break;
            }
            if !is_runtime_frame(lines[f]) {
                app.push(f);
            }
        }
        let kept: HashSet<usize> = head.iter().chain(app.iter()).copied().collect();
        let dropped_frames = frames.len() - kept.len();

        let mut out: Vec<OutLine> = Vec::new();
        for (j, class) in classes.iter().enumerate().take(end).skip(start) {
            if *class == LineClass::TraceHeader || kept.contains(&j) {
                out.push(OutLine::Original(j));
            }
        }
        if dropped_frames > 0 {
            out.push(OutLine::Inserted(format!(
                "[... {dropped_frames} frames collapsed]"
            )));
        }
        out
    }
}

/// Classifies a single log line.
fn classify_line(line: &str) -> LineClass {
    let trimmed = line.trim_start();
    let lower = trimmed.to_lowercase();
    if is_summary_line(&lower) {
        LineClass::Summary
    } else if is_error_line(trimmed, &lower) {
        LineClass::Error
    } else if lower.contains("warning") || lower.contains("deprecated") || lower.contains("warn:") {
        LineClass::Warning
    } else if is_trace_header(trimmed) {
        LineClass::TraceHeader
    } else if is_trace_frame(trimmed) {
        LineClass::TraceFrame
    } else {
        LineClass::Plain
    }
}

/// Summary lines are checked first so that totals such as
/// `"error: aborting due to ..."` classify as summaries, not errors.
fn is_summary_line(lower: &str) -> bool {
    lower.starts_with("test result:")
        || lower.starts_with("finished")
        || lower.starts_with("compiling")
        || lower.starts_with("running")
        || lower.starts_with("doc-tests")
        || lower.starts_with("tests:")
        || lower.starts_with("test suites:")
        || lower.starts_with("suites:")
        || lower.starts_with("snapshots:")
        || lower.starts_with("time:")
        || lower.contains("error: aborting")
        || lower.starts_with("warning: `")
        || (lower.contains("passed") && (lower.contains("failed") || lower.contains("skipped")))
}

fn is_error_line(trimmed: &str, lower: &str) -> bool {
    lower.contains("error")
        || lower.contains("failed")
        || lower.contains("exception")
        || lower.contains("panicked")
        || lower.starts_with("panic")
        || (trimmed.starts_with("E ") && trimmed.len() > 2)
        || trimmed.contains('\u{2715}')
        || trimmed.contains('\u{2717}')
}

fn is_trace_header(trimmed: &str) -> bool {
    trimmed.starts_with("Traceback (most recent")
        || trimmed == "stack backtrace:"
        || trimmed.starts_with("During handling of the above")
}

fn is_trace_frame(trimmed: &str) -> bool {
    trimmed.starts_with("at ") || (trimmed.starts_with("File \"") && trimmed.contains(", line "))
}

/// Promotes rustc-style numbered backtrace frames (`"   0: foo::bar"`)
/// that sit next to an existing trace line.
fn promote_numbered_frames(lines: &[&str], classes: &mut [LineClass]) {
    static NUMBERED: OnceLock<Regex> = OnceLock::new();
    let numbered =
        NUMBERED.get_or_init(|| Regex::new(r"^\d+:\s+\S").expect("static regex is valid"));
    for i in 0..lines.len() {
        if classes[i] != LineClass::Plain {
            continue;
        }
        if !numbered.is_match(lines[i].trim_start()) {
            continue;
        }
        let prev = i > 0
            && matches!(
                classes[i - 1],
                LineClass::TraceFrame | LineClass::TraceHeader
            );
        let next = i + 1 < lines.len()
            && matches!(
                classes[i + 1],
                LineClass::TraceFrame | LineClass::TraceHeader
            );
        if prev || next {
            classes[i] = LineClass::TraceFrame;
        }
    }
}

/// Finds maximal runs of trace header/frame lines as `[start, end)` blocks.
fn find_trace_blocks(classes: &[LineClass]) -> Vec<(usize, usize)> {
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < classes.len() {
        if matches!(classes[i], LineClass::TraceFrame | LineClass::TraceHeader) {
            let start = i;
            while i < classes.len()
                && matches!(classes[i], LineClass::TraceFrame | LineClass::TraceHeader)
            {
                i += 1;
            }
            blocks.push((start, i));
        } else {
            i += 1;
        }
    }
    blocks
}

/// Severity of a dropped line for the omission marker. Counting happens only
/// after retained line identities are known, so retained errors are never
/// advertised as omitted.
fn severity_of_dropped_line(line: &str) -> Option<&'static str> {
    let tokens: Vec<String> = line
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.iter().any(|t| matches!(t.as_str(), "error" | "fatal" | "critical")) {
        Some("ERROR")
    } else if tokens.iter().any(|t| matches!(t.as_str(), "fail" | "failed" | "failure")) {
        Some("FAIL")
    } else if tokens.iter().any(|t| matches!(t.as_str(), "warn" | "warning" | "deprecated")) {
        Some("WARN")
    } else if tokens.iter().any(|t| t == "info") {
        Some("INFO")
    } else {
        None
    }
}

/// Normalized warning text: trimmed, whitespace-collapsed, lowercased.
fn normalize_ws(line: &str) -> String {
    line.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Detects the log format from its content.
fn detect_format(content: &str) -> LogFormat {
    let lower = content.to_lowercase();
    if lower.contains("test suites:")
        || lower.contains("tests:")
        || lower.contains("snapshots:")
        || content.contains('\u{2715}')
        || content.contains('\u{2713}')
    {
        return LogFormat::Jest;
    }
    if lower.contains("compiling")
        || lower.contains("finished `")
        || lower.contains("error[e")
        || (lower.contains("test result:") && lower.contains("running"))
    {
        return LogFormat::Cargo;
    }
    if lower.contains("test result:")
        || lower.contains("short test summary")
        || lower.contains("collected ")
        || lower.contains("=== ")
    {
        return LogFormat::Pytest;
    }
    LogFormat::Generic
}

/// `true` when the stack-trace frame comes from runtime/stdlib code.
fn is_runtime_frame(line: &str) -> bool {
    RUNTIME_MARKERS.iter().any(|m| line.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The small fixtures below exercise the selector itself. Opt in
    // explicitly so the default short-input guard does not mask it.
    fn selector_config() -> LogCompressorConfig {
        LogCompressorConfig {
            min_lines_for_ccr: 0,
            enable_ccr: false,
            ..Default::default()
        }
    }

    #[test]
    fn pytest_log_keeps_errors_and_summaries() {
        let mut lines: Vec<&str> = vec![
            "============================= test session starts ==============================",
            "collected 30 items",
        ];
        lines.extend(std::iter::repeat_n("tests/test_ok.py .", 25));
        lines.extend([
            "=================================== FAILURES ===================================",
            "_________________________________ test_widget _________________________________",
            "Traceback (most recent call last):",
            r#"  File "/app/tests/test_widget.py", line 10, in test_widget"#,
            "    assert widget.count == 2",
            "E   assert 1 == 2",
            "test result: 1 failed, 29 passed in 0.05s",
            "=========================== short test summary info ============================",
            "FAILED tests/test_widget.py::test_widget - assert 1 == 2",
            "1 failed, 29 passed in 0.05s",
        ]);
        let content = lines.join("\n");
        let compressor = LogCompressor::new(selector_config());
        let result = compressor.compress(&content, "", 1.0);
        assert_eq!(result.format_detected, LogFormat::Pytest);
        assert!(result
            .compressed
            .contains("FAILED tests/test_widget.py::test_widget"));
        assert!(result
            .compressed
            .contains("test result: 1 failed, 29 passed in 0.05s"));
        assert!(result.compressed.contains("E   assert 1 == 2"));
        assert!(result
            .compressed
            .contains("Traceback (most recent call last):"));
        assert_eq!(result.compressed.matches("tests/test_ok.py .").count(), 1); // nearest to trace
        assert_eq!(result.original_line_count, 37);
        assert_eq!(result.compressed_line_count, 11);
        assert_eq!(result.cache_key, None, "selector test disables CCR");
    }

    #[test]
    fn cargo_log_keeps_errors_and_dedupes_warnings() {
        let mut lines: Vec<&str> = vec!["Compiling headroom-core v0.1.0 (/home/user/headroom)"];
        lines.extend(std::iter::repeat_n(
            "checking filler item for the build log",
            30,
        ));
        lines.extend([
            "warning: unused variable: `x`",
            "warning: unused variable: `x`",
            "warning: unused variable: `x`",
            "warning: unused import: std::collections::HashMap",
            "warning: unused variable: `y`",
            "error[E0308]: mismatched types expected `i32` found `String`",
            "  --> src/main.rs:42:5",
            "error: aborting due to 1 previous error",
            "Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.14s",
        ]);
        let content = lines.join("\n");
        let compressor = LogCompressor::new(selector_config());
        let result = compressor.compress(&content, "", 1.0);
        assert_eq!(result.format_detected, LogFormat::Cargo);
        assert_eq!(
            result.compressed.matches("unused variable: `x`").count(),
            1,
            "identical warnings deduplicated"
        );
        assert!(result.compressed.contains("warning: unused import"));
        assert!(result.compressed.contains("error[E0308]"));
        assert!(result
            .compressed
            .contains("error: aborting due to 1 previous error"));
        assert!(result.compressed.contains("Finished `dev` profile"));
        assert!(
            result.compressed.contains("  --> src/main.rs:42:5"),
            "error context kept"
        );
        assert_eq!(result.compressed.matches("checking filler item").count(), 6); // three at each edge
        assert_eq!(result.compressed_line_count, 14);
        assert_eq!(result.cache_key, None, "selector test disables CCR");
    }

    #[test]
    fn long_stack_traces_collapse_runtime_frames() {
        let mut lines: Vec<&str> = vec![
            "Traceback (most recent call last):",
            r#"  File "/app/src/main.py", line 5, in run"#,
            r#"  File "/app/src/worker.py", line 9, in handle"#,
            r#"  File "/app/src/task.py", line 3, in execute"#,
        ];
        lines.extend(std::iter::repeat_n(
            r#"  File "/usr/lib/python3.11/site-packages/requests/api.py", line 115, in get"#,
            25,
        ));
        lines.extend([
            r#"  File "/app/src/app.py", line 20, in main"#,
            r#"  File "/app/src/entry.py", line 2, in start"#,
            "ValueError: invalid input for the worker task",
            "ERROR: job failed during processing",
        ]);
        let content = lines.join("\n");
        let compressor = LogCompressor::new(selector_config());
        let result = compressor.compress(&content, "", 1.0);
        assert!(result.compressed.contains("[... 25 frames collapsed]"));
        assert!(
            result.compressed.contains(r#"/app/src/app.py"#),
            "app frames kept"
        );
        assert!(
            !result.compressed.contains("site-packages"),
            "runtime frames dropped"
        );
        assert!(result.compressed.contains("ValueError: invalid input"));
        assert_eq!(result.compressed_line_count, 9); // selected lines include the frame marker, not the omission note
    }

    #[test]
    fn warnings_are_deduplicated() {
        let mut lines: Vec<&str> = Vec::new();
        lines.extend(std::iter::repeat_n("warning: unused variable: `x`", 10));
        lines.extend([
            "warning: deprecated API usage detected",
            "warning: disk space is almost full",
            "all good in the end",
        ]);
        let content = lines.join("\n");
        let compressor = LogCompressor::new(selector_config());
        let result = compressor.compress(&content, "", 1.0);
        assert_eq!(result.compressed.matches("unused variable: `x`").count(), 1);
        assert!(result.compressed.contains("deprecated API usage detected"));
        assert!(result.compressed.contains("disk space is almost full"));
    }

    #[test]
    fn error_caps_keep_first_and_last() {
        let mut lines: Vec<String> = Vec::new();
        for i in 0..20 {
            if matches!(i, 2 | 6 | 10 | 14 | 18) {
                lines.push(format!("error: failure number {}", (i - 2) / 4));
            } else {
                lines.push(format!("filler line {i}"));
            }
        }
        let content = lines.join("\n");
        let compressor = LogCompressor::new(LogCompressorConfig {
            max_errors: 2,
            ..selector_config()
        });
        let result = compressor.compress(&content, "", 1.0);
        assert!(result.compressed.contains("error: failure number 0"));
        assert!(result.compressed.contains("error: failure number 4"));
        assert!(!result.compressed.contains("error: failure number 1"));
        assert!(!result.compressed.contains("error: failure number 2"));
        assert_eq!(result.compressed_line_count, 11); // 2 errors plus 9 surrounding lines
    }

    #[test]
    fn total_line_cap_truncates_output() {
        let lines: Vec<String> = (0..30)
            .map(|i| format!("Compiling crate number {i}"))
            .collect();
        let content = lines.join("\n");
        let compressor = LogCompressor::new(LogCompressorConfig {
            max_total_lines: 10,
            ..selector_config()
        });
        let result = compressor.compress(&content, "", 1.0);
        assert_eq!(result.compressed_line_count, 10);
        assert_eq!(result.compressed.lines().count(), 11); // includes the omission note
    }

    #[test]
    fn ccr_marker_appended_for_large_shrunk_logs() {
        let mut lines: Vec<String> = (0..50)
            .map(|i| format!("filler line {i} of the log stream"))
            .collect();
        lines.push("error: something went wrong in stage two".to_string());
        for i in 0..3 {
            lines.push(format!("plain detail line {i}"));
        }
        lines.push("error: another failure happened here".to_string());
        for i in 0..4 {
            lines.push(format!("plain tail line {i}"));
        }
        lines.push("Finished build in 2.00s".to_string());
        let content = lines.join("\n");
        assert_eq!(content.lines().count(), 60);
        let compressor = LogCompressor::default();
        let unmarked = compressor.compress(&content, "", 1.0);
        assert!(unmarked.cache_key.is_none());
        assert!(!ccr::contains_ccr_marker(&unmarked.compressed));
        let result = compressor.compress_for_ccr(&content, "", 1.0);
        assert_eq!(result.compressed_line_count, 13);
        assert!(result
            .compressed
            .contains("[60 lines compressed to 13. Retrieve more: hash="));
        assert_eq!(result.cache_key, Some(ccr::ccr_hash(&content)));
        assert!(!result.compressed.contains("filler line 20 of"));
        assert_eq!(
            result.compression_ratio,
            unmarked.compressed.len() as f64 / content.len() as f64
        );
    }

    #[test]
    fn nothing_dropped_passes_through() {
        let content = [
            "Compiling a",
            "Compiling b",
            "error: bad thing happened",
            "warning: watch out for this",
            "Finished dev profile fast",
        ]
        .join("\n");
        let compressor = LogCompressor::new(selector_config());
        let result = compressor.compress(&content, "", 1.0);
        assert_eq!(result.compressed, content);
        assert_eq!(result.compression_ratio, 1.0);
        assert_eq!(result.cache_key, None);
        assert_eq!(result.format_detected, LogFormat::Cargo);
    }

    #[test]
    fn jest_log_detected() {
        let content = [
            "PASS src/a.test.js",
            "\u{2715} renders the button",
            "Tests: 1 failed, 2 passed, 1 skipped",
            "Test Suites: 1 failed, 1 total",
        ]
        .join("\n");
        let compressor = LogCompressor::new(selector_config());
        let result = compressor.compress(&content, "", 1.0);
        assert_eq!(result.format_detected, LogFormat::Jest);
        assert!(result.compressed.contains("renders the button"));
        assert!(result
            .compressed
            .contains("Tests: 1 failed, 2 passed, 1 skipped"));
    }

    #[test]
    fn release_046_selects_only_adjacent_context_and_counts_utf8_bytes() {
        let mut lines: Vec<String> = (0..80)
            .map(|n| format!("INFO module {n} 正常に処理中"))
            .collect();
        lines[40] = "ERROR 配送の再試行が必要".to_owned();
        let original = lines.join("\r\n");
        let preview = LogCompressor::default().compress(&original, "", 1.0);
        let expected = format!(
            "{}\r\n[73 lines omitted: 73 INFO]",
            lines[37..44].join("\r\n")
        );
        assert_eq!(preview.compressed, expected);
        assert_eq!(preview.compressed_line_count, 7);
        assert_eq!(
            preview.compression_ratio,
            expected.len() as f64 / original.len() as f64
        );
        assert_eq!(preview.original, original);
        assert!(preview.cache_key.is_none());
        let engine = LogCompressor::new(LogCompressorConfig {
            min_compression_ratio_for_ccr: preview.compression_ratio,
            ..Default::default()
        });
        assert_eq!(engine.compress_for_ccr(&original, "", 1.0), preview);
    }

    #[test]
    fn context_is_bounded_and_never_displaces_selected_errors() {
        let raw = format!(
            "{}ERROR first\n{}ERROR last",
            "INFO item\n".repeat(40),
            "INFO padding\n".repeat(40)
        );
        let engine = LogCompressor::new(LogCompressorConfig {
            error_context_lines: usize::MAX,
            max_total_lines: 3,
            ..Default::default()
        });
        let r = engine.compress(&raw, "", 1.0);
        assert_eq!(r.compressed_line_count, 3);
        assert_eq!(
            r.compressed,
            "INFO item\nERROR first\nERROR last\n[79 lines omitted: 79 INFO]"
        );
    }

    #[test]
    fn generic_log_detected() {
        let content = "just some text\nwith no format markers\nending plainly here";
        let compressor = LogCompressor::default();
        let result = compressor.compress(content, "", 1.0);
        assert_eq!(result.format_detected, LogFormat::Generic);
        assert_eq!(result.compressed, content, "nothing kept -> passthrough");
    }

    #[test]
    fn deterministic_for_identical_calls() {
        let mut lines: Vec<String> = (0..55)
            .map(|i| format!("filler line {i} of the log stream"))
            .collect();
        lines.push("error: boom".to_string());
        lines.push("warning: careful".to_string());
        lines.push("Finished".to_string());
        let content = lines.join("\n");
        let compressor = LogCompressor::default();
        let first = compressor.compress(&content, "context", 1.5);
        let second = compressor.compress(&content, "context", 1.5);
        assert_eq!(first, second);
    }

    #[test]
    fn omission_marker_counts_dropped_levels_only() {
        let mut lines: Vec<String> = (0..20).map(|i| format!("INFO setup detail {i}")).collect();
        lines.push("ERROR retained failure".to_string());
        lines.push("warning: retained warning".to_string());
        lines.push("WARN dropped helper".to_string());
        lines.push("FAILED dropped test".to_string());
        lines.push("Finished".to_string());
        let content = lines.join("\n");
        let compressor = LogCompressor::new(LogCompressorConfig {
            max_errors: 1,
            error_context_lines: 0,
            keep_last_error: false,
            max_warnings: 1,
            ..selector_config()
        });
        let result = compressor.compress(&content, "", 1.0);
        let marker = result
            .compressed
            .lines()
            .find(|line| line.contains("lines omitted"))
            .expect("omission marker");
        assert!(marker.contains("1 FAIL"), "{marker}");
        assert!(marker.contains("1 WARN"), "{marker}");
        assert!(marker.contains("20 INFO"), "{marker}");
        assert!(!marker.contains("1 ERROR"), "retained error miscounted: {marker}");
    }

    #[test]
    fn omission_marker_is_bare_without_recognized_levels() {
        let mut lines: Vec<String> = (0..20).map(|i| format!("plain debug detail {i}")).collect();
        lines.push("error: retained anchor".to_string());
        let content = lines.join("\n");
        let result = LogCompressor::new(selector_config()).compress(&content, "", 1.0);
        assert!(result.compressed.contains("[17 lines omitted]"));
        assert_eq!(result.compressed.matches("plain debug detail").count(), 3);
    }
}
