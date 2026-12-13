//! Verified, CCR-free tool-output folds for Headroom v0.46.0.
//!
//! The wire syntax follows the pinned upstream lossless_compaction.py;
//! the compact_lossless entry point does **not** strip ANSI, discard diff metadata, split
//! prefixed clocks as a fallback, or read environment variables. Gate
//! eligibility, kill switches and token savings at the caller. Older
//! presentation helpers in transforms::lossless retain their own syntax.
//!
//! ```
//! use headroom_core::pipeline::compact_lossless;
//! let text = "still waiting for the build lock\n".repeat(4);
//! let fold = compact_lossless(&text, "log", false).unwrap();
//! assert_eq!(fold.text, "still waiting for the build lock\n... (repeated 4 times)\n");
//! assert_eq!(fold.expand(), Some(text));
//! ```

mod runs;
mod search;
pub(crate) use search::timestamp as timestamp_row;

use crate::ccr::contains_ccr_marker;
use crate::transforms::path_heading::{path_unheading, PathHeading as Paths};

/// Cap the input, intermediates and each inverse, independently of user counts.
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// Retain the selected inverse, not just a human-readable strategy name.
/// A newline followed by a number is not a reliable format discriminator.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LosslessCodec {
    LineRuns,
    ConfigBlocks,
    SearchHeading,
    /// Python's optional last-resort file heading, split at the first colon.
    SearchHeadingLegacy,
    SearchDirHeading {
        backslash: bool,
    },
    PathHeading {
        backslash: bool,
    },
}

impl LosslessCodec {
    fn strategy(self) -> &'static str {
        match self {
            Self::LineRuns => "line_runs",
            Self::ConfigBlocks => "config_blocks",
            Self::SearchHeading | Self::SearchHeadingLegacy => "search_heading",
            Self::SearchDirHeading { .. } => "search_dir_heading",
            Self::PathHeading { .. } => "path_heading",
        }
    }

    /// Expand a known representation, never more than max_bytes of UTF-8
    /// (and at most 16 MiB). Not an automatic detector or integrity check.
    pub fn expand(self, text: &str, max_bytes: usize) -> Option<String> {
        if text.len() > MAX_BYTES {
            return None;
        }
        let limit = max_bytes.min(MAX_BYTES);
        match self {
            Self::LineRuns => runs::expand_runs(text, limit),
            Self::ConfigBlocks => runs::expand_config(text, limit),
            Self::SearchHeading | Self::SearchHeadingLegacy | Self::SearchDirHeading { .. } => {
                search::expand_search(text, self, limit)
            }
            Self::PathHeading { backslash } => path_unheading(text, limit, backslash),
        }
    }
}

/// A strictly shorter representation that decoded to the exact original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LosslessFold {
    pub text: String,
    pub strategy: &'static str,
    pub codec: LosslessCodec,
    original_bytes: usize,
}

impl LosslessFold {
    pub fn expand(&self) -> Option<String> {
        self.codec
            .expand(&self.text, self.original_bytes)
            .filter(|s| s.len() == self.original_bytes)
    }
}

/// Try a byte-reversible fold for 'log', 'text', 'config', 'search' or
/// 'paths'. Pass listing=true only for known file listings (backslash
/// separators). None means keep the original. Block search is bounded
/// to 20,000 lines, file-heading search to 131,072 lines.
pub fn compact_lossless(content: &str, kind: &str, listing: bool) -> Option<LosslessFold> {
    compact(content, kind, listing, false)
}

/// As in Python v0.46.0, if the whole-clock file fold is not useful,
/// also consider splitting a clock such as worker[9:04:12 at its first
/// colon. This can obscure an hour for a reader of the folded side, so
/// it is opt-in. The exact inverse is carried on the returned fold.
pub fn compact_search_compat(content: &str) -> Option<LosslessFold> {
    compact(content, "search", false, true)
}

fn compact(content: &str, kind: &str, listing: bool, legacy_clocks: bool) -> Option<LosslessFold> {
    use LosslessCodec::*;
    if content.is_empty() || content.len() > MAX_BYTES || contains_ccr_marker(content) {
        return None;
    }
    let mut best = None;
    let mut best_chars = content.chars().count();
    let mut offer = |text: String, codec: LosslessCodec| {
        if text.len() >= content.len() || contains_ccr_marker(&text) {
            return false;
        }
        let chars = text.chars().count();
        if chars >= best_chars || codec.expand(&text, content.len()).as_deref() != Some(content) {
            return false;
        }
        best_chars = chars;
        best = Some(LosslessFold {
            text,
            strategy: codec.strategy(),
            codec,
            original_bytes: content.len(),
        });
        true
    };
    match kind {
        "log" | "text" => {
            offer(runs::collapse_runs(content)?, LineRuns);
        }
        "config" => {
            let collapsed = runs::collapse_runs(content)?;
            if let Some(blocks) = runs::fold_blocks(&collapsed) {
                offer(blocks, ConfigBlocks);
            } else {
                offer(collapsed, LineRuns);
            }
        }
        "search" => {
            let whole = search::search_heading(content, true)
                .is_some_and(|files| offer(files, SearchHeading));
            if legacy_clocks && !whole && search::contains_clock(content) {
                if let Some(files) = search::search_heading(content, false) {
                    offer(files, SearchHeadingLegacy);
                }
            }
            for backslash in [false, true] {
                if backslash && !content.contains('\\') {
                    break;
                }
                if let Some(dirs) = search::search_dir_heading(content, backslash) {
                    offer(dirs, SearchDirHeading { backslash });
                }
            }
        }
        "paths" if listing => {
            let chosen = Paths.fold_listing(content)?;
            offer(
                chosen.text,
                LosslessCodec::PathHeading {
                    backslash: chosen.backslash,
                },
            );
        }
        "paths" => {
            offer(
                Paths.fold(content)?,
                LosslessCodec::PathHeading { backslash: false },
            );
        }
        _ => return None,
    }
    best
}

// Split only on LF, leaving CR and all other bytes intact. Charge a
// separator before each non-first line or after every line for trailing LF.
struct Lines {
    buf: String,
    limit: usize,
    trailing: bool,
    started: bool,
}

impl Lines {
    fn new(input: &str, limit: usize) -> Self {
        Self {
            buf: String::new(),
            limit,
            trailing: input.ends_with('\n'),
            started: false,
        }
    }

    fn push(&mut self, parts: &[&str]) -> Option<()> {
        let cost = parts
            .iter()
            .try_fold(usize::from(self.started || self.trailing), |total, s| {
                total.checked_add(s.len())
            })?;
        if cost > self.limit - self.buf.len() {
            return None;
        }
        if self.started && !self.trailing {
            self.buf.push('\n');
        }
        for s in parts {
            self.buf.push_str(s);
        }
        if self.trailing {
            self.buf.push('\n');
        }
        self.started = true;
        Some(())
    }

    fn repeat(&mut self, line: &str, count: usize) -> Option<()> {
        // Reject the *entire* untrusted count before copying even once.
        let cost = (line.len() + 1)
            .checked_mul(count)?
            .checked_sub(usize::from(!self.started && !self.trailing))?;
        if cost > self.limit - self.buf.len() {
            return None;
        }
        for _ in 0..count {
            self.push(&[line])?;
        }
        Some(())
    }

    fn finish(self) -> String {
        self.buf
    }
}

#[cfg(test)]
mod captured {
    use super::*;
    use crate::transforms::path_heading::path_heading;
    use serde_json::Value;

    #[test]
    fn all_nine_upstream_tool_outputs_match_all_four_python_wire_folds() {
        let fixtures: Value =
            serde_json::from_str(include_str!("../tests/fixtures/lossless_046.json")).unwrap();
        let known_paths: Value =
            serde_json::from_str(include_str!("../tests/fixtures/path_heading_046.json")).unwrap();
        let cases = fixtures["captured"].as_object().unwrap();
        assert_eq!(cases.len(), 9);
        let mut shrunk = 0;
        for (name, case) in cases {
            let prior = &known_paths[name];
            let original = case["input"]
                .as_str()
                .or_else(|| prior["input"].as_str())
                .unwrap();
            for (key, raw) in [
                ("collapse_runs", runs::collapse_runs(original).unwrap()),
                (
                    "search_heading",
                    search::search_heading(original, false).unwrap(),
                ),
                (
                    "search_dir_heading",
                    search::search_dir_heading(original, false).unwrap(),
                ),
                ("path_heading", path_heading(original)),
            ] {
                let expected = case[key]
                    .as_str()
                    .or_else(|| prior["python"][key].as_str())
                    .unwrap_or(original);
                assert_eq!(raw, expected, "{name}: {key}");
            }
            for kind in ["text", "search", "paths"] {
                if let Some(fold) = compact_lossless(original, kind, false) {
                    assert_eq!(fold.expand().as_deref(), Some(original), "{name}: {kind}");
                    assert!(fold.text.len() < original.len());
                    shrunk += 1;
                }
            }
        }
        assert!(shrunk >= 6, "only {shrunk} useful folds");
    }
}
