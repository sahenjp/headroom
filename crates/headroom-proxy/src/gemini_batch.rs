//! Explicit, request-scoped continuation for a completed Gemini inline batch.
//! Pinned behavior: headroomlabs-ai/headroom af9f752, handlers/batch.py,
//! ccr/{batch_processor,response_handler}.py. No polling, credential storage,
//! global hash lookup, automatic HTTP calls or retries.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use headroom_core::ccr::{ccr_hash, contains_ccr_marker};
use serde_json::{json, value::RawValue, Value};

pub(crate) const RETRIEVE: &str = "headroom_retrieve";
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 32;
const MAX_CALLS: usize = 8;

fn parse(bytes: &[u8]) -> Option<Value> {
    if bytes.len() > MAX_BYTES
        || !headroom_core::compaction::parses_faithfully(std::str::from_utf8(bytes).ok()?)
    {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

pub(crate) fn key(row: &Value) -> Option<&str> {
    row["metadata"]["key"].as_str().filter(|k| !k.is_empty())
}

// File inputs, ambiguous aliases and missing or repeated metadata keys
// cannot establish a unique request-to-result binding.
pub(crate) fn requests(batch: &Value) -> Option<HashMap<&str, &Value>> {
    let batch = batch.get("batch")?;
    let input = match (batch.get("input_config"), batch.get("inputConfig")) {
        (Some(value), None) | (None, Some(value)) => value,
        _ => return None,
    };
    let entries = input["requests"]["requests"].as_array()?;
    if input.as_object()?.len() != 1
        || input["requests"].as_object()?.len() != 1
        || entries.is_empty()
        || entries.len() > MAX_ROWS
    {
        return None;
    }
    let mut rows = HashMap::new();
    for entry in entries {
        if rows.insert(key(entry)?, entry.get("request")?).is_some() {
            return None;
        }
    }
    Some(rows)
}

pub(crate) fn text(turn: &Value) -> Option<String> {
    let parts = turn.get("parts")?.as_array()?;
    if parts.is_empty() {
        return None;
    }
    let texts: Option<Vec<_>> = parts
        .iter()
        .map(|part| {
            if part.as_object()?.len() != 1 {
                return None;
            }
            part["text"].as_str()
        })
        .collect();
    Some(texts?.join("\n"))
}

fn only_candidate(response: &Value) -> Option<&[Value]> {
    if response.get("error").is_some() {
        return None;
    }
    let [candidate] = response["candidates"].as_array()?.as_slice() else {
        return None;
    };
    let content = &candidate["content"];
    if content.get("role").is_some_and(|role| role != "model")
        || candidate
            .get("finishReason")
            .is_some_and(|reason| reason != "STOP")
    {
        return None;
    }
    let parts = content["parts"].as_array()?;
    (!parts.is_empty()).then_some(parts.as_slice())
}

// A generic "hash=..." or a matching prefix of a different digest does
// not authorize a retrieval. Require an actual generated marker.
pub(crate) fn carries_marker(wire: &str, hash: &str) -> bool {
    ["<<ccr:", "Retrieve more: hash=", "Retrieve original: hash="]
        .iter()
        .any(|prefix| {
            wire.split(prefix).skip(1).any(|tail| {
                let Some(suffix) = tail.strip_prefix(hash) else {
                    return false;
                };
                if *prefix == "<<ccr:" {
                    suffix.starts_with(">>")
                        || ((suffix.starts_with(' ') || suffix.starts_with(','))
                            && suffix.contains(">>"))
                } else {
                    suffix
                        .chars()
                        .next()
                        .is_none_or(|c| c.is_whitespace() || "].,)".contains(c))
                }
            })
        })
}

fn continuation(original: &Value, sent: &Value, result: &Value) -> Option<Value> {
    // Use the effective declarations (including siblings) that reached
    // Google, not tool names or a destination supplied in the result.
    let tools = sent["tools"].as_array()?;
    let declared = tools
        .iter()
        .filter_map(|tool| tool["functionDeclarations"].as_array())
        .flatten()
        .filter(|decl| decl["name"] == RETRIEVE)
        .count();
    if declared != 1 {
        return None;
    }
    let before = original["contents"].as_array()?;
    let after = sent["contents"].as_array()?;
    if before.len() != after.len() {
        return None;
    }
    let mut contents = Vec::new();
    let mut allowed = HashMap::new();
    for (a, b) in before.iter().zip(after) {
        if a.get("role") != b.get("role") {
            return None;
        }
        let role = match a.get("role") {
            None => "user",
            Some(role) if role == "user" || role == "model" => role.as_str()?,
            _ => return None,
        };
        let source = text(a)?;
        let wire = text(b)?;
        if source != wire {
            let hash = ccr_hash(&source);
            if contains_ccr_marker(&source) || !carries_marker(&wire, &hash) {
                return None;
            }
            allowed.insert(hash, source.clone());
        }
        contents.push(json!({"role":role,"parts":[{"text":source}]}));
    }

    // One model turn may contain several parallel retrievals. Do not
    // intercept a mixed client-tool turn, or read anything from another row.
    let parts = only_candidate(result)?;
    if parts.len() > MAX_CALLS {
        return None;
    }
    let mut answers = Vec::new();
    let mut ids = HashSet::new();
    let mut hashes = HashSet::new();
    for part in parts {
        let call = part.get("functionCall")?;
        if !call
            .as_object()?
            .keys()
            .all(|k| matches!(k.as_str(), "name" | "args" | "id"))
            || part.get("thoughtSignature").is_some_and(|s| !s.is_string())
            || call["name"] != RETRIEVE
            || call["args"].as_object()?.len() != 1
            || !part
                .as_object()?
                .keys()
                .all(|k| matches!(k.as_str(), "functionCall" | "thoughtSignature"))
        {
            return None;
        }
        let hash = call["args"]["hash"].as_str()?;
        let original = allowed.get(hash)?;
        if !hashes.insert(hash) {
            return None;
        }
        let count = serde_json::from_str::<Vec<Value>>(original)
            .ok()
            .map(|v| v.len());
        let mut answer = json!({"name":RETRIEVE,"response":{
            "hash":hash,"original_content":original,"original_item_count":count
        }});
        if let Some(id) = call.get("id") {
            let id = id.as_str()?;
            if id.trim().is_empty()
                || id.len() > 256
                || id.chars().any(char::is_control)
                || !ids.insert(id)
            {
                return None;
            }
            if id != RETRIEVE {
                answer["id"] = json!(id);
            }
        }
        answers.push(json!({"functionResponse":answer}));
    }
    contents.push(json!({"role":"model","parts":parts}));
    contents.push(json!({"role":"user","parts":answers}));
    let mut body = json!({"contents":contents,"tools":tools});
    if let Some(system) = sent.get("systemInstruction") {
        let instruction = text(system)?;
        if !instruction.is_empty() {
            body["systemInstruction"] = json!({"parts":[{"text":instruction}]});
        }
    }
    Some(body)
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && s != "."
        && s != ".."
}

pub(crate) fn valid_model(name: &str) -> bool {
    name.strip_prefix("gemini-").is_some_and(valid_segment)
}

pub(crate) fn valid_batch(name: &str) -> bool {
    name.strip_prefix("batches/").is_some_and(valid_segment)
}

// If the provider supplies a model identity, do not substitute another one.
// The endpoint itself always comes from the authorized submission, not JSON.
pub(crate) fn model_matches(value: &Value, expected: &str) -> bool {
    ["model", "modelVersion", "model_version"]
        .iter()
        .all(|field| {
            value.get(*field).is_none_or(|m| {
                m.as_str()
                    .is_some_and(|m| m.strip_prefix("models/").unwrap_or(m) == expected)
            })
        })
}

// Never replace a caller-visible result with an empty, non-text, blocked
// or thought-only candidate, even on HTTP 200.
pub(crate) fn text_answer(response: &Value, model: &str) -> bool {
    model_matches(response, model)
        && only_candidate(response).is_some_and(|parts| {
            parts.iter().all(|p| {
                p["text"].is_string()
                    && p.get("thought").is_none_or(Value::is_boolean)
                    && p.get("thoughtSignature").is_none_or(Value::is_string)
                    && p.as_object().is_some_and(|obj| {
                        obj.keys()
                            .all(|k| matches!(k.as_str(), "text" | "thought" | "thoughtSignature"))
                    })
            }) && parts.iter().any(|p| {
                p["thought"] != true && p["text"].as_str().is_some_and(|s| !s.trim().is_empty())
            })
        })
}

/// Process a single authorized poll. Returns None for exact passthrough.
///
/// Supply the operator-approved bare model, full create-result name
/// (`batches/<id>`), original and actually forwarded batch-create bodies, and
/// a successful poll response, all from the same authenticated submission.
/// The callback receives only a relative generateContent path and JSON bytes;
/// the caller must pin the same trusted origin, credentials, timeout and
/// quota as the original submission. Return None on transport/status failure.
/// Invoke at most once per completed batch; do not call on a bypass.
/// This limited profile accepts plain text turns and full 24-hex markers
/// verified against this row's submitted text. It never reads a shared store.
/// Limits: 32 rows, 8 parallel retrievals per row and 16 MiB per payload.
pub async fn continue_once<F, Fut>(
    trusted_model: &str,
    batch_name: &str,
    original: &[u8],
    forwarded: &[u8],
    poll: &[u8],
    mut send: F,
) -> Option<Vec<u8>>
where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: Future<Output = Option<Vec<u8>>>,
{
    if !valid_model(trusted_model) || !valid_batch(batch_name) {
        return None;
    }
    let path = format!("/v1beta/models/{trusted_model}:generateContent");
    let status = parse(poll)?;
    if status["name"] != batch_name
        || status["metadata"]["state"] != "SUCCEEDED"
        || status.get("done").is_some_and(|v| v != true)
        || !model_matches(&status, trusted_model)
        || !model_matches(&status["metadata"], trusted_model)
        || !model_matches(&status["response"], trusted_model)
        || status["response"].get("error").is_some()
        || status.get("error").is_some()
    {
        return None;
    }
    let rows = status["response"]["responses"].as_array()?;
    if rows.is_empty() || rows.len() > MAX_ROWS {
        return None;
    }
    let mut keys = HashSet::new();
    if !rows.iter().filter_map(key).all(|k| keys.insert(k)) {
        return None;
    }
    let (original, forwarded) = (parse(original)?, parse(forwarded)?);
    let (original, sent) = (requests(&original)?, requests(&forwarded)?);
    if original.len() != sent.len() || !original.keys().all(|k| sent.contains_key(k)) {
        return None;
    }

    // Replace only each accepted row's response. Unprocessed rows, keys,
    // ordering, unrelated metadata and surrounding wire bytes remain intact.
    type Fields<'a> = HashMap<String, &'a RawValue>;
    let fields: Fields<'_> = serde_json::from_slice(poll).ok()?;
    let envelope: Fields<'_> = serde_json::from_str(fields.get("response")?.get()).ok()?;
    let raw_rows: Vec<&RawValue> = serde_json::from_str(envelope.get("responses")?.get()).ok()?;
    let mut cursor = 0;
    let mut out = Vec::new();
    let mut output_size = poll.len();
    for (row, raw) in rows.iter().zip(raw_rows) {
        let Some(id) = key(row) else { continue };
        let (Some(source), Some(effective)) = (original.get(id), sent.get(id)) else {
            continue;
        };
        if row.get("error").is_some()
            || [source, effective, row, &row["metadata"], &row["response"]]
                .iter()
                .any(|v| !model_matches(v, trusted_model))
        {
            continue;
        }
        let Some(body) = continuation(source, effective, &row["response"]) else {
            continue;
        };
        let request = serde_json::to_vec(&body).ok()?;
        if request.len() > MAX_BYTES {
            continue;
        }
        let fields: Fields<'_> = serde_json::from_str(raw.get()).ok()?;
        let token = fields.get("response")?.get().as_bytes();
        let start = (token.as_ptr() as usize).checked_sub(poll.as_ptr() as usize)?;
        let end = start.checked_add(token.len())?;
        if start < cursor || poll.get(start..end)? != token {
            return None;
        }
        let Some(answer) = send(path.clone(), request).await else {
            continue;
        };
        if answer.len() > MAX_BYTES {
            continue;
        }
        let next_size = output_size
            .checked_sub(token.len())?
            .checked_add(answer.len())?;
        if next_size > MAX_BYTES {
            continue;
        }
        let Some(completed) = parse(&answer) else {
            continue;
        };
        if !text_answer(&completed, trusted_model) {
            continue;
        }
        output_size = next_size;
        out.extend_from_slice(&poll[cursor..start]);
        out.extend_from_slice(&answer);
        cursor = end;
    }
    if cursor == 0 {
        return None;
    }
    out.extend_from_slice(&poll[cursor..]);
    Some(out)
}
