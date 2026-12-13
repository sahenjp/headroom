//! Bounded, opt-in prose previews with the pinned v0.46.0 TextCrusher.
//! This crate never reads a store, rewrites a request or emits retrieval keys.
#![forbid(unsafe_code)]

use std::{error::Error, fmt};

mod config;
mod crusher;
mod reference_unicode;

// Pinned upstream BM25 path and tests with a versioned scoring profile.
#[doc(hidden)]
pub mod relevance {
    mod base;
    mod bm25;
    pub use base::{default_batch_score, RelevanceScore, RelevanceScorer};
    pub use bm25::BM25Scorer;
}

pub use crusher::TextCrusherResult;

pub const UPSTREAM_REVISION: &str = "af9f752c802aa9f249aa5be89e10f3f6bccb5623";
pub const MAX_CONTENT_BYTES: usize = 128 * 1024;
pub const MAX_CONTEXT_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewError {
    ContentLimit,
    ContextLimit,
    InvalidRatio,
    ProtectedMarker,
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ContentLimit => "content exceeds 128 KiB",
            Self::ContextLimit => "context exceeds 1 KiB",
            Self::InvalidRatio => "target_ratio must be finite",
            Self::ProtectedMarker => "not previewing text that contains a retrieval marker",
        })
    }
}

impl Error for PreviewError {}

/// Return an extractive, potentially lossy preview of **plain prose**.
///
/// Keep the original. This is not an offload or a request filter. The release
/// clamps finite ratios to [0.05, 1.0]; the default target is 0.5.
///
///     let text = "First item. Other item. More details.";
///     let result = headroom_text_046::preview(text, "", None).unwrap();
///     assert_eq!(result.compressed, text);
///     assert_eq!(result.total_segments, 3);
pub fn preview(
    content: &str,
    context: &str,
    target_ratio: Option<f64>,
) -> Result<TextCrusherResult, PreviewError> {
    if content.len() > MAX_CONTENT_BYTES {
        return Err(PreviewError::ContentLimit);
    }
    if context.len() > MAX_CONTEXT_BYTES {
        return Err(PreviewError::ContextLimit);
    }
    if target_ratio.is_some_and(|v| !v.is_finite()) {
        return Err(PreviewError::InvalidRatio);
    }
    if [
        "<<ccr:",
        "Retrieve original: hash=",
        "Retrieve more: hash=",
        "Retrieve full diff: hash=",
    ]
    .iter()
    .any(|marker| content.contains(marker))
    {
        return Err(PreviewError::ProtectedMarker);
    }
    Ok(crusher::TextCrusher::default().compress(content, context, target_ratio))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_are_in_utf8_bytes_and_never_truncate() {
        let body = "é".repeat(MAX_CONTENT_BYTES / 2);
        assert_eq!(body.len(), MAX_CONTENT_BYTES);
        assert!(preview(&body, &"x".repeat(MAX_CONTEXT_BYTES), None).is_ok());
        assert_eq!(
            preview(&(body + "x"), "", None).unwrap_err(),
            PreviewError::ContentLimit,
        );
        assert_eq!(
            preview("", &"語".repeat(MAX_CONTEXT_BYTES / 3 + 1), None).unwrap_err(),
            PreviewError::ContextLimit,
        );
    }

    #[test]
    fn rejects_non_finite_targets_and_protected_text() {
        for target in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert_eq!(
                preview("text", "", Some(target)).unwrap_err(),
                PreviewError::InvalidRatio,
            );
        }
        for marker in [
            "<<ccr:123456789abc>>",
            "[Retrieve more: hash=123456789abc]",
            "Retrieve original: hash=123456789abc",
            "Retrieve full diff: hash=123456789abc",
        ] {
            assert_eq!(
                preview(marker, "", None).unwrap_err(),
                PreviewError::ProtectedMarker,
            );
        }
    }
}
