//! Opt-in, transport-free wire adapter for the documented POST /compress
//! contract in headroomlabs-ai/headroom v0.46.0, headroom/transforms/
//! kompress_remote.py. This is NOT a model, an HTTP client, or the Headroom
//! Cloud messages API. It does not read credentials, inspect environment
//! variables, open sockets, or enable a proxy route.
//!
//! The host supplies an approved exchange (which sees content), a counter
//! for complete payloads, and a local write/read-back. It must enforce
//! egress restrictions, a deadline and a response bound during transport.
//! This adapter adds stricter output, size and recovery checks than Python.

use std::borrow::Cow;

use crate::ccr::{ccr_hash, kompress_words_marker, RETRIEVAL_MARKER_RE};
use crate::compaction::parses_faithfully;
use serde::Serialize;
use serde_json::Value;

pub const DEFAULT_ENDPOINT_PATH: &str = "/compress";
pub const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Only these two fields go to the exchange. In particular a pre-protection
/// original supplied to compress_with stays on the local side.
#[derive(Serialize)]
pub struct KompressRequest<'a> {
    pub content: &'a str,
    pub target_ratio: Option<f64>,
}

impl<'a> KompressRequest<'a> {
    /// Invoke a caller-supplied exchange only for eligible input. The
    /// exchange takes (relative path, JSON bytes), and returns a status and
    /// JSON bytes, or None on failure. The local store takes (key, source,
    /// compressed) and returns the actual retrieved original, or None.
    /// A marker may only be published after exact read-back and net savings.
    /// The caller must restore protected tags before final delivery.
    pub fn compress_with(
        &self,
        ccr_original: Option<&str>,
        exchange: impl FnOnce(&str, &[u8]) -> Option<(u16, Vec<u8>)>,
        count_tokens: impl Fn(&str) -> usize,
        store_then_read: impl FnOnce(&str, &str, &str) -> Option<String>,
    ) -> Cow<'a, str> {
        let unchanged = Cow::Borrowed(self.content);
        let source = ccr_original.unwrap_or(self.content);
        let before = words(self.content).count();
        if before < 64
            || self.target_ratio.is_some_and(|v| !(0.0..=1.0).contains(&v))
            || source.is_empty()
            || RETRIEVAL_MARKER_RE.is_match(self.content)
            || RETRIEVAL_MARKER_RE.is_match(source)
        {
            return unchanged;
        }
        let Some(compressed) = serde_json::to_vec(self)
            .ok()
            .and_then(|bytes| exchange(DEFAULT_ENDPOINT_PATH, &bytes))
            .and_then(|(status, body)| decode_reply(status, &body))
        else {
            return unchanged;
        };
        if compressed.len() >= self.content.len() || RETRIEVAL_MARKER_RE.is_match(&compressed) {
            return unchanged;
        }
        // A Kompress output is an ordered selection of input words, not a
        // rewrite. Reject new words and pre-existing retrieval markers.
        let mut original_words = words(self.content);
        let mut after = 0usize;
        for word in words(&compressed) {
            if !original_words.any(|candidate| candidate == word) {
                return unchanged;
            }
            after += 1;
        }
        if after == 0 {
            return unchanged;
        }
        let key = ccr_hash(source);
        let lines = source.matches('\n').count() + 1;
        let marked = format!(
            "{compressed}{}",
            kompress_words_marker(before, after, lines, &key)
        );
        if marked.len() >= self.content.len()
            || count_tokens(&marked) >= count_tokens(self.content)
            || store_then_read(&key, source, &compressed).as_deref() != Some(source)
        {
            return unchanged;
        }
        Cow::Owned(marked)
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    // Python str.split also recognizes the four ASCII information separators.
    text.split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|w| !w.is_empty())
}

/// Decode a stateless Kompress response, without publishing it. Do not trust
/// remote token estimates or a supplied cache key for local recovery.
pub fn decode_reply(status: u16, body: &[u8]) -> Option<String> {
    if !(200..300).contains(&status) || body.len() > MAX_REPLY_BYTES {
        return None;
    }
    let json = std::str::from_utf8(body).ok()?;
    if !parses_faithfully(json) {
        return None;
    }
    let mut value: Value = serde_json::from_str(json).ok()?;
    let fields = value.as_object_mut()?;
    for name in ["original_tokens", "compressed_tokens"] {
        if let Some(n) = fields.get(name) {
            n.as_u64().or_else(|| n.as_str()?.parse::<u64>().ok())?;
        }
    }
    if let Some(v) = fields.get("compression_ratio") {
        let ratio = v.as_f64().or_else(|| v.as_str()?.parse().ok())?;
        if !ratio.is_finite() {
            return None;
        }
    }
    if fields.get("model_used").is_some_and(|v| !v.is_string()) {
        return None;
    }
    match fields.remove("compressed")? {
        Value::String(s) => Some(s),
        _ => None,
    }
}
