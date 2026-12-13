// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors
// Adapted from v0.46.0 content_detector.py and recursive_json.py; see NOTICE.
// Local changes: UTF-8 byte offsets, bounded containers and parser depth,
// one-pass detection of concatenated objects, no lossy span dispatch.

//! Recognize JSON in a tool result without handing record boundaries to a
//! prose compressor. Detection (what the content looks like) and eligibility
//! (whether a Rust compressor can consume it safely) are distinct.

use std::collections::HashMap;
use std::ops::Range;

use serde_json::{json, Value};

use super::{ContentType, DetectionResult};

/// Decode just the first value; surrounding shell text is measured separately.
fn decode_first(text: &str) -> Option<(Value, usize)> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    Some((values.next()?.ok()?, values.byte_offset()))
}

/// A run must comprise only objects. Retain no list of decoded values:
/// detection needs the count, not all of the web-search result bodies.
fn object_count(mut suffix: &str) -> Option<usize> {
    let mut count = 1;
    loop {
        suffix = suffix.trim_start();
        if suffix.is_empty() {
            return (count >= 2).then_some(count);
        }
        if !suffix.starts_with('{') {
            return None;
        }
        let (Value::Object(_), used) = decode_first(suffix)? else {
            return None;
        };
        count += 1;
        suffix = &suffix[used..];
    }
}

/// The boolean distinguishes an actual array from a wrapper or object
/// classified under the same upstream wire name, "json_array".
pub(super) fn detect(text: &str) -> Option<(DetectionResult, bool)> {
    let text = text.trim();
    let start = text.find(['[', '{'])?;
    if text.starts_with('"') && serde_json::from_str::<String>(text).is_ok() {
        return None; // a quoted JSON scalar is not a document
    }
    let (value, used) = decode_first(&text[start..])?;
    let whole = start == 0 && used == text.len();
    if !whole {
        if start == 0 && value.is_object() {
            if let Some(count) = object_count(&text[used..]) {
                return Some((
                    DetectionResult::new(
                        ContentType::JsonArray,
                        1.0,
                        json!({"item_count": count,"is_dict_array": true,"concatenated": true}),
                    ),
                    false,
                ));
            }
        }
        // Use code points for v0.46.0's 60% gate, not bytes. A multibyte
        // prefix must not flip the decision for a wrapped JSON payload.
        if (text[start..start + used].chars().count() as f64) < text.chars().count() as f64 * 0.6 {
            return None;
        }
    }
    match value {
        Value::Array(items) => {
            let records = !items.is_empty() && items.iter().all(Value::is_object);
            Some((
                DetectionResult::new(
                    ContentType::JsonArray,
                    if records { 1.0 } else { 0.8 },
                    json!({"item_count": items.len(), "is_dict_array": records}),
                ),
                whole,
            ))
        }
        Value::Object(_) => Some((
            DetectionResult::new(
                ContentType::JsonArray,
                0.9,
                json!({"is_dict_array": false,"is_object": true}),
            ),
            false,
        )),
        _ => None,
    }
}

/// Keep truncated documents out of the prose and log fallbacks (#1306).
/// A clock, [INFO] or an INI section is not a JSON array.
pub(super) fn looks_truncated(text: &str) -> bool {
    let text = text.trim_start();
    if text.starts_with('{') {
        return true;
    }
    let Some(rest) = text.strip_prefix('[') else {
        return false;
    };
    let rest = rest.trim_start();
    if rest.starts_with(['{', '[', '"', ']']) {
        return true;
    }
    let token = rest
        .split([',', ']', ' ', '\t', '\n', '\r'])
        .next()
        .unwrap_or("");
    matches!(token, "true" | "false" | "null") || token.parse::<f64>().is_ok()
}

/// A valid JSON container in the original UTF-8 tool output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonDocument {
    /// Half-open byte range, always safe to use for slicing the original.
    pub range: Range<usize>,
    /// Contains a list of at least two items with at least 80% objects.
    pub carries_record_array: bool,
}

/// A partial scan must never be interpreted as proof of absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonScan {
    pub documents: Vec<JsonDocument>,
    pub complete: bool,
}

fn carries_records(value: &Value) -> bool {
    match value {
        Value::Array(items) => {
            (items.len() >= 2
                && items.iter().filter(|v| v.is_object()).count() >= items.len() - items.len() / 5)
                || items.iter().any(carries_records)
        }
        Value::Object(fields) => fields.values().any(carries_records),
        _ => false,
    }
}

const MAX_CONTAINERS: usize = 131_072;
const MAX_DEPTH: usize = 127; // serde_json's recursion limit

/// Record every opener reached outside a string on this walk. Zero is
/// "unclosed"; an actual end is always positive. Unmatched openers no
/// longer trigger a walk to the end of the same suffix at each position.
fn scan_from(
    bytes: &[u8],
    start: usize,
    known: &mut HashMap<usize, usize>,
    remaining: &mut usize,
) -> bool {
    let mut stack = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    for (i, &ch) in bytes.iter().enumerate().skip(start) {
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                quoted = false;
            }
            continue;
        }
        match ch {
            b'"' => quoted = true,
            b'[' | b'{' => {
                if known.len() >= MAX_CONTAINERS || stack.len() >= MAX_DEPTH {
                    return false;
                }
                stack.push(i);
                known.insert(i, 0);
            }
            b']' | b'}' => {
                let Some(open) = stack.pop() else { break };
                if !matches!((bytes[open], ch), (b'[', b']') | (b'{', b'}')) {
                    break;
                }
                known.insert(open, i + 1);
                if stack.is_empty() {
                    break;
                }
            }
            _ => {}
        }
    }
    true
}

/// Find valid containers left-to-right, including those inside malformed
/// wrappers, but never report a child of an already accepted document.
/// Bound walking and validation separately. The budgets apply to UTF-8
/// bytes in this port; over-budget or over-depth text is left untouched.
pub fn scan_json_documents(text: &str) -> JsonScan {
    let mut result = JsonScan {
        documents: Vec::new(),
        complete: true,
    };
    let Some(mut i) = text.find(['[', '{']) else {
        return result;
    };
    let bytes = text.as_bytes();
    let budget = bytes.len().saturating_mul(4).saturating_add(4096);
    let mut remaining = budget;
    let mut known = HashMap::new();
    while i < bytes.len() {
        if matches!(bytes[i], b'[' | b'{') {
            if !known.contains_key(&i) && !scan_from(bytes, i, &mut known, &mut remaining) {
                result.complete = false;
                return result;
            }
            if let Some(&end) = known.get(&i) {
                if end != 0 {
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }

    let mut parse_budget = budget;
    let mut covered = 0;
    for (a, &ch) in bytes.iter().enumerate() {
        if a < covered || !matches!(ch, b'[' | b'{') {
            continue;
        }
        let Some(&b) = known.get(&a) else { continue };
        if b == 0 {
            continue;
        }
        let Some(left) = parse_budget.checked_sub(b - a) else {
            result.complete = false;
            break;
        };
        parse_budget = left;
        if let Ok(value) = serde_json::from_str::<Value>(&text[a..b]) {
            result.documents.push(JsonDocument {
                range: a..b,
                carries_record_array: carries_records(&value),
            });
            covered = b;
        }
    }
    result
}

/// Explicit opt-in to a whitespace-only subset of v0.46.0's embedded JSON
/// route (recursive_json.py). A record array may be nested in an object.
/// The caller supplies its actual token counter; both each replacement
/// and the final block must save tokens. Unrelated bytes (including CRLF),
/// quoted whitespace, escape spelling, key order and number lexemes stay
/// intact. Unlike Python's generic dispatch, this never deletes a record
/// or borrows a CCR marker from an unrelated span.
///
/// **Not byte-identical inside a changed document.** Keep the original for
/// signed output or any task where formatting matters. This helper is
/// never applied automatically by the gateway or MCP server.
///
/// ```
/// use headroom_core::content::minify_embedded_json;
/// let text = "Result:\n[ { \"id\": 1 }, { \"id\": 2 } ]\nDone.";
/// assert_eq!(minify_embedded_json(text, str::len).as_deref(),
///            Some("Result:\n[{\"id\":1},{\"id\":2}]\nDone."));
/// ```
pub fn minify_embedded_json(text: &str, count_tokens: impl Fn(&str) -> usize) -> Option<String> {
    if crate::ccr::contains_ccr_marker(text)
        || crate::compaction::verify::REMOVAL_MARKERS
            .iter()
            .any(|marker| text.contains(marker))
    {
        return None;
    }
    let scan = scan_json_documents(text);
    if !scan.complete || !scan.documents.iter().any(|doc| doc.carries_record_array) {
        return None;
    }
    let document_len = text.trim().len();
    let mut cursor = 0;
    let mut written = 0;
    let mut out = String::new();
    for doc in scan.documents {
        let (a, b) = (doc.range.start, doc.range.end);
        // Don't splice a valid child of a malformed or truncated shell.
        // The general scan intentionally finds these for *protection*,
        // not as permission to rewrite an ambiguous parent.
        if text[cursor..a].contains(['[', ']', '{', '}']) {
            return None;
        }
        cursor = b;
        if !doc.carries_record_array {
            continue;
        }
        let span = &text[a..b];
        if span.len() == document_len || !crate::compaction::parses_faithfully(span) {
            return None;
        }
        // minify_json strips only the four JSON whitespace bytes outside
        // strings. Parsing and re-serializing could alter numbers or escapes.
        let Some(compact) = crate::transforms::minify_json(span) else {
            continue;
        };
        if count_tokens(&compact) >= count_tokens(span) {
            continue;
        }
        out.push_str(&text[written..a]);
        out.push_str(&compact);
        written = b;
    }
    if written == 0 || text[cursor..].contains(['[', ']', '{', '}']) {
        return None;
    }
    out.push_str(&text[written..]);
    (out.len() < text.len() && count_tokens(&out) < count_tokens(text)).then_some(out)
}
