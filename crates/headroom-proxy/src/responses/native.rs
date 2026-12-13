//! Optional raw-frame adapter for the Rust v0.46.0 Responses wire shape.
//! See headroomlabs-ai/headroom af9f752, live_zone.rs:2830–3007.
//! This is independent of the multipart-aware Python-compatible HTTP path.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use headroom_core::content::{detect_content_type, ContentType};
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_store::ccr::CompressionStore;
use serde_json::{value::RawValue, Value};

use super::{is_protected_call, protected_name};
use crate::compress_request::{
    compress_text_with_native, CompressionSummary, RequestCompressConfig,
};
use crate::kompress_native::Attempt;

type Fields<'a> = HashMap<String, &'a RawValue>;

// Use a borrowed value's position, not a substring search. The identical
// string can also occur in instructions, a quoted example or another call.
fn output_span(frame: &[u8], item: &RawValue) -> Option<Range<usize>> {
    let fields: Fields<'_> = serde_json::from_str(item.get()).ok()?;
    let token = fields.get("output")?.get();
    let start = (token.as_ptr() as usize).checked_sub(frame.as_ptr() as usize)?;
    let end = start.checked_add(token.len())?;
    (token.starts_with('"') && frame.get(start..end)? == token.as_bytes()).then_some(start..end)
}

/// Try the native string-only Responses profile on an unencoded JSON body.
///
/// On `None`, forward the **original bytes** untouched. This is an explicit
/// opt-in for a single, unwrapped frame; HTTP and WS defaults do not change.
/// Honors all local exclusions and bounds. For a verified current-turn delta,
/// set `protect_recent: 0` to consider every sibling, not only the last one.
/// The wire selection follows the pinned native handler, but compression
/// uses this port's router, token estimator and store-backed recovery rules.
pub fn compress_native_frame(
    frame: &[u8],
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
) -> Option<(Vec<u8>, CompressionSummary)> {
    compress_frame(frame, config, store, false, None)
}

/// Native profile for an already-authorized Responses WebSocket frame.
/// Call after connection-level bypass, size and prior call-ID checks.
/// Accept bare initial bodies or exactly one response.create envelope;
/// changes splice into the original frame, never a normalized copy.
/// None means forward the untouched original.
pub fn compress_native_ws_frame(
    frame: &[u8],
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
) -> Option<(Vec<u8>, CompressionSummary)> {
    compress_frame(frame, config, store, true, None)
}

pub(crate) fn compress_frame(
    frame: &[u8],
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
    websocket: bool,
    native: Option<&Attempt>,
) -> Option<(Vec<u8>, CompressionSummary)> {
    if config.protect_all_tool_results || config.protect_tool_results.iter().any(|t| t == "*") {
        return None;
    }
    let source = std::str::from_utf8(frame).ok()?;
    if !headroom_core::compaction::parses_faithfully(source) {
        return None;
    }
    let mut expected: Value = serde_json::from_str(source).ok()?;
    let mut fields: Fields<'_> = serde_json::from_str(source).ok()?;
    let mut payload = &mut expected;
    if websocket {
        if payload.get("type").is_some_and(|v| v != "response.create") {
            return None;
        }
        if fields.contains_key("response") {
            // A conflicting flat and wrapped payload cannot be correlated
            // with the same session history. Do not pick a winner.
            if payload["type"] != "response.create"
                || fields.contains_key("input")
                || fields.contains_key("messages")
            {
                return None;
            }
            let inner = *fields.get("response")?;
            fields = serde_json::from_str(inner.get()).ok()?;
            if fields.contains_key("response") {
                return None;
            }
            payload = payload.get_mut("response")?;
        }
        if fields.contains_key("input") && fields.contains_key("messages") {
            return None;
        }
    }
    let field = if payload.get("input").is_some() {
        "input"
    } else {
        "messages"
    };
    let items = payload.get_mut(field)?.as_array_mut()?;
    let end = items.len().saturating_sub(config.protect_recent);
    if config.frozen_message_count >= end {
        return None;
    }

    let raw_items: Vec<&RawValue> = serde_json::from_str(fields.get(field)?.get()).ok()?;
    let protected: HashSet<String> = items
        .iter()
        .filter_map(|call| {
            let id = call["call_id"].as_str()?;
            is_protected_call(call, config).then(|| id.to_owned())
        })
        .collect();

    let mut summary = CompressionSummary::default();
    let counter = EstimatingTokenCounter::default();
    let mut rewritten = Vec::new();
    let mut cursor = 0;
    for (i, item) in items
        .iter_mut()
        .enumerate()
        .take(end)
        .skip(config.frozen_message_count)
    {
        if !matches!(
            item["type"].as_str(),
            Some("function_call_output" | "local_shell_call_output" | "apply_patch_call_output")
        ) || item["call_id"]
            .as_str()
            .is_some_and(|id| protected.contains(id))
            || item["name"]
                .as_str()
                .is_some_and(|n| protected_name(n, config))
            || item["is_error"] == true
            || item["status"].as_str().is_some_and(|s| s != "completed")
        {
            continue;
        }
        let Some(Value::String(text)) = item.get_mut("output") else {
            continue;
        };
        // Count unescaped UTF-8 bytes, not characters or encoded JSON bytes.
        if text.len() < config.min_chars_for_block_compression.max(512)
            || (text.len() < 5120 && detect_content_type(text) == ContentType::PlainText)
        {
            continue;
        }
        let before = counter.count_text(text);
        if !compress_text_with_native(text, "", config, store, &mut summary, native).ok()? {
            continue;
        }
        let after = counter.count_text(text);
        let span = output_span(frame, raw_items.get(i)?)?;
        let encoded = serde_json::to_vec(text).ok()?;
        if encoded.len() >= span.len() || after >= before {
            return None;
        }
        rewritten.extend_from_slice(frame.get(cursor..span.start)?);
        rewritten.extend_from_slice(&encoded);
        cursor = span.end;
        summary.tokens_before += before as i64;
        summary.tokens_after += after as i64;
    }
    if cursor == 0 || !summary.markers_available(store) {
        return None;
    }
    rewritten.extend_from_slice(frame.get(cursor..)?);
    // Fail open if raw slots and parsed values ever disagree.
    if rewritten.len() >= frame.len()
        || serde_json::from_slice::<Value>(&rewritten).ok()? != expected
    {
        return None;
    }
    Some((rewritten, summary))
}
