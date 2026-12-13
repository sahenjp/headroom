//! Explicit, request-scoped continuation for a completed Gemini inline batch.
//! Pinned behavior: headroomlabs-ai/headroom af9f752, handlers/batch.py,
//! ccr/{batch_processor,response_handler}.py. No polling, credential storage,
//! global hash lookup, automatic HTTP calls or retries.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use headroom_core::ccr::{ccr_hash, contains_ccr_marker};
use serde_json::{json, value::RawValue, Value};
use sha2::{Digest, Sha256};

mod wire_046;
pub(crate) use wire_046::Binding as Wire046;

pub(crate) const RETRIEVE: &str = "headroom_retrieve";
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 32;
const MAX_CALLS: usize = 8;
pub(crate) const MAX_ROUNDS: u8 = 3;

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

struct Replay {
    body: Value,
    allowed: HashMap<String, String>,
    native: Option<wire_046::Recovery>,
}

impl Replay {
    fn new(id: &str, original: &Value, sent: &Value, binding: Option<&Wire046>) -> Option<Self> {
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
        if before.len() != after.len() || (binding.is_some() && before.len() != 1) {
            return None;
        }
        let mut contents = Vec::new();
        let mut allowed = HashMap::new();
        let mut native = None;
        for (a, b) in before.iter().zip(after) {
            if a.get("role") != b.get("role") && !binding.is_some_and(|p| p.defaulted_user(a, b)) {
                return None;
            }
            let role = match a.get("role") {
                None => "user",
                Some(role) if role == "user" || role == "model" => role.as_str()?,
                _ => return None,
            };
            let source = text(a)?;
            let wire = text(b)?;
            if let Some(binding) = binding {
                native = Some(binding.recovery(id, &source, &wire)?);
            } else if source != wire {
                let hash = ccr_hash(&source);
                if contains_ccr_marker(&source) || !carries_marker(&wire, &hash) {
                    return None;
                }
                allowed.insert(hash, source.clone());
            }
            contents.push(json!({"role":role,"parts":[{"text":source}]}));
        }

        let mut body = json!({"contents":contents,"tools":tools});
        if let Some(system) = sent.get("systemInstruction") {
            let instruction = text(system)?;
            if !instruction.is_empty() {
                body["systemInstruction"] = json!({"parts":[{"text":instruction}]});
            }
        }
        Some(Self {
            body,
            allowed,
            native,
        })
    }

    fn next_turn(&mut self, result: &Value) -> Option<Vec<u8>> {
        // One model turn may contain several parallel retrievals. Do not
        // intercept a mixed client-tool turn, or read anything from another row.
        let parts = only_candidate(result)?;
        if parts.len() > 64 || self.native.as_ref().is_some_and(|n| !n.accepts(parts)) {
            return None;
        }
        let mut answers = Vec::new();
        let mut ids = HashSet::new();
        for part in parts {
            // Preserve the entire Google model turn, including text interleaved
            // with calls and opaque signatures. Never split client-tool siblings.
            if part["text"].is_string()
                && part
                    .as_object()?
                    .keys()
                    .all(|k| matches!(k.as_str(), "text" | "thought" | "thoughtSignature"))
                && part.get("thought").is_none_or(Value::is_boolean)
                && part.get("thoughtSignature").is_none_or(Value::is_string)
            {
                continue;
            }
            if answers.len() == MAX_CALLS {
                return None;
            }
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
            let (original, count) = if let Some(native) = &self.native {
                // Only accepts() authorizes this one bound function call. The
                // v0.46 SmartCrusher mirror leaves original_item_count unset
                // (store default 0); do not change actual item accounting.
                (&native.compact, 0)
            } else {
                let value = self.allowed.get(hash)?;
                let count = serde_json::from_str::<Vec<Value>>(value).map_or(0, |v| v.len());
                (value, count)
            };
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
        if answers.is_empty() {
            return None;
        }
        let contents = self.body.get_mut("contents")?.as_array_mut()?;
        contents.push(json!({"role":"model","parts":parts}));
        contents.push(json!({"role":"user","parts":answers}));
        let bytes = serde_json::to_vec(&self.body).ok()?;
        (bytes.len() <= MAX_BYTES).then_some(bytes)
    }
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

// Cache only validated final answers, not whole poll envelopes, credentials,
// or intermediate transcripts. A fresh GET may reorder rows, change whitespace
// or update status metadata. Never reuse an answer for a changed native result.
pub(crate) struct Completed {
    rows: HashMap<String, CachedAnswer>,
}

struct CachedAnswer {
    source: [u8; 32],
    body: Box<[u8]>,
}

fn digest(value: &Value) -> Option<[u8; 32]> {
    let mut canonical = value.clone();
    canonical.sort_all_objects();
    Some(Sha256::digest(serde_json::to_vec(&canonical).ok()?).into())
}

impl Completed {
    pub(crate) fn bytes(&self) -> usize {
        self.rows
            .iter()
            .map(|(k, v)| k.len() + v.source.len() + v.body.len())
            .sum()
    }

    pub(crate) fn render(&self, status: &Value, poll: &[u8]) -> Option<Vec<u8>> {
        // Splice only the matching result payloads. Preserve row order,
        // metadata, unaffected error rows and every other source byte.
        type Fields<'a> = HashMap<String, &'a RawValue>;
        let rows = status["response"]["responses"].as_array()?;
        let fields: Fields<'_> = serde_json::from_slice(poll).ok()?;
        let envelope: Fields<'_> = serde_json::from_str(fields.get("response")?.get()).ok()?;
        let raw_rows: Vec<&RawValue> =
            serde_json::from_str(envelope.get("responses")?.get()).ok()?;
        if rows.len() != raw_rows.len() || poll.len() > MAX_BYTES {
            return None;
        }
        let mut cursor = 0;
        let mut size = poll.len();
        let mut out = Vec::new();
        for (row, raw) in rows.iter().zip(raw_rows) {
            let Some(cached) = key(row).and_then(|id| self.rows.get(id)) else {
                continue;
            };
            if row.get("error").is_some() || digest(&row["response"])? != cached.source {
                continue;
            }
            let answer = &cached.body;
            let fields: Fields<'_> = serde_json::from_str(raw.get()).ok()?;
            let token = fields.get("response")?.get().as_bytes();
            let start = (token.as_ptr() as usize).checked_sub(poll.as_ptr() as usize)?;
            let end = start.checked_add(token.len())?;
            if start < cursor || poll.get(start..end)? != token {
                return None;
            }
            let next = size.checked_sub(token.len())?.checked_add(answer.len())?;
            if next > MAX_BYTES {
                continue;
            }
            size = next;
            out.extend_from_slice(&poll[cursor..start]);
            out.extend_from_slice(answer);
            cursor = end;
        }
        if cursor == 0 {
            return None;
        }
        out.extend_from_slice(&poll[cursor..]);
        Some(out)
    }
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
    send: F,
) -> Option<Vec<u8>>
where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: Future<Output = Option<Vec<u8>>>,
{
    let status = parse(poll)?;
    resolve(
        trusted_model,
        batch_name,
        (original, forwarded),
        &status,
        1,
        None,
        send,
    )
    .await?
    .render(&status, poll)
}

// The public one-round callback contract stays unchanged. A proxy operator
// must separately enable more rounds, up to v0.46.0's ceiling of three.
pub(crate) async fn resolve<F, Fut>(
    trusted_model: &str,
    batch_name: &str,
    (original, forwarded): (&[u8], &[u8]),
    status: &Value,
    max_rounds: u8,
    binding: Option<&Wire046>,
    mut send: F,
) -> Option<Completed>
where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: Future<Output = Option<Vec<u8>>>,
{
    if !(1..=MAX_ROUNDS).contains(&max_rounds) {
        return None;
    }
    if !valid_model(trusted_model) || !valid_batch(batch_name) {
        return None;
    }
    let path = format!("/v1beta/models/{trusted_model}:generateContent");
    if status["name"] != batch_name
        || status["metadata"]["state"] != "SUCCEEDED"
        || status.get("done").is_some_and(|v| v != true)
        || !model_matches(status, trusted_model)
        || !model_matches(&status["metadata"], trusted_model)
        || !model_matches(&status["response"], trusted_model)
        || status["response"].get("error").is_some()
        || status.get("error").is_some()
    {
        return None;
    }
    let rows = status["response"]["responses"].as_array()?;
    if binding.is_some_and(|b| !b.bound(original, forwarded) || !b.permits(rows)) {
        return None;
    }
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

    let mut completed = Completed {
        rows: HashMap::new(),
    };
    let mut remaining = MAX_BYTES;
    for row in rows {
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
        let Some(mut replay) = Replay::new(id, source, effective, binding) else {
            continue;
        };
        let mut current = &row["response"];
        let mut next;
        // Count API turns per row (not parallel calls, not the whole batch).
        // On a failed round, mixed turn, or cap with unresolved CCR, keep this
        // row's original response, never publish a synthetic partial turn.
        for _ in 0..max_rounds {
            let Some(request) = replay.next_turn(current) else {
                break;
            };
            let Some(answer) = send(path.clone(), request).await else {
                break;
            };
            let Some(parsed) = parse(&answer) else { break };
            if !model_matches(&parsed, trusted_model) {
                break;
            }
            if text_answer(&parsed, trusted_model) {
                if answer.len() <= remaining {
                    remaining -= answer.len();
                    completed.rows.insert(
                        id.into(),
                        CachedAnswer {
                            source: digest(&row["response"])?,
                            body: answer.into_boxed_slice(),
                        },
                    );
                }
                break;
            }
            next = parsed;
            current = &next;
        }
    }
    (!completed.rows.is_empty()).then_some(completed)
}
