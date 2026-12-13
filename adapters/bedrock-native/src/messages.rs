//! Explicitly enabled Claude Messages endpoint. Only operator-selected
//! profiles can use the separate Converse translator. Never a caller's URL.
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::{to_bytes, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::metadata::Wire;
use super::{eventstream, metadata, Signer};

mod converse;

const MAX_BYTES: usize = 25_000_000;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;

fn error(status: StatusCode) -> Response {
    let (kind, text) = match status {
        BAD | StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::UNPROCESSABLE_ENTITY => (
            "invalid_request_error",
            "Invalid or unsupported Claude Messages request or model.",
        ),
        StatusCode::PAYLOAD_TOO_LARGE => (
            "request_too_large",
            "Message exceeds the Bedrock size limit.",
        ),
        StatusCode::NOT_FOUND => (
            "not_found_error",
            "Bedrock Messages route or model is unavailable.",
        ),
        StatusCode::UNAUTHORIZED => ("authentication_error", "Bedrock authentication failed."),
        StatusCode::FORBIDDEN => ("permission_error", "Bedrock denied this operation."),
        StatusCode::TOO_MANY_REQUESTS => ("rate_limit_error", "Bedrock throttled this operation."),
        _ => ("api_error", "Bedrock message request failed."),
    };
    (
        status,
        Json(json!({"type":"error","error":{"type":kind,"message":text}})),
    )
        .into_response()
}

struct Invocation {
    model: String,
    stream: bool,
    body: Value,
}

impl Invocation {
    fn parse(bytes: &[u8]) -> Result<Self, StatusCode> {
        let mut body: Value = serde_json::from_slice(bytes).map_err(|_| BAD)?;
        let fields = body.as_object_mut().ok_or(BAD)?;
        let model = fields
            .get("model")
            .and_then(Value::as_str)
            .ok_or(BAD)?
            .trim()
            .trim_end_matches("[1m]")
            .to_owned();
        let stream = match fields.get("stream") {
            Some(Value::Bool(b)) => *b,
            None => false,
            _ => return Err(BAD),
        };
        let messages = fields
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(BAD)?;
        if messages.is_empty()
            || messages.iter().any(|item| {
                !matches!(item["role"].as_str(), Some("user" | "assistant"))
                    || !(item["content"].is_string() || item["content"].is_array())
            })
            || fields
                .get("max_tokens")
                .and_then(Value::as_u64)
                .is_none_or(|n| n == 0)
        {
            return Err(BAD);
        }
        if let Some(tools) = fields.get_mut("tools") {
            let tools = tools.as_array_mut().ok_or(BAD)?;
            if tools
                .iter()
                .any(|t| t["name"].as_str().is_none_or(str::is_empty))
            {
                return Err(BAD);
            }
            // Match v0.46.0's Bedrock filter for oversized MCP connector names.
            tools.retain(|t| t["name"].as_str().is_some_and(|n| n.chars().count() <= 64));
        }
        Ok(Self {
            model,
            stream,
            body,
        })
    }
}

async fn send(
    signer: &Signer,
    call: Invocation,
    target: metadata::ClaudeTarget,
) -> Result<Response, StatusCode> {
    let action = match (target.wire, call.stream) {
        (Wire::Invoke, false) => "invoke",
        (Wire::Invoke, true) => "invoke-with-response-stream",
        (Wire::Converse, false) => "converse",
        (Wire::Converse, true) => "converse-stream",
    };
    let url = signer.destination(&target.id, action, None)?;
    // Only the generated Converse payload can opt in to signed content.
    let signed = target.wire == Wire::Converse
        && call
            .body
            .pointer("/additionalModelRequestFields/thinking")
            .is_some();
    let body = Bytes::from(serde_json::to_vec(&call.body).map_err(|_| BAD)?);
    if body.len() > MAX_BYTES {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    drop(call.body);
    // Construct all AWS headers locally, never from the incoming SDK request.
    let mut headers = HeaderMap::new();
    let json_type = HeaderValue::from_static("application/json");
    headers.insert("content-type", json_type.clone());
    if call.stream {
        headers.insert("accept", HeaderValue::from_static(eventstream::BINARY));
        if target.wire == Wire::Invoke {
            headers.insert("x-amzn-bedrock-accept", json_type);
        }
    } else {
        headers.insert("accept", json_type);
    }
    let request = signer
        .signed(Method::POST, url, headers, body, SystemTime::now())
        .await
        .map_err(|_| UPSTREAM)?;
    let mut response = signer.http.execute(request).await.map_err(|_| UPSTREAM)?;
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        return Err(status);
    }
    // No forwarding of Location, error bodies, diagnostic headers, or encodings.
    if status != StatusCode::OK || response.headers().contains_key("content-encoding") {
        return Err(UPSTREAM);
    }
    if call.stream {
        let mode = eventstream::Mode::choose(true, false, response.headers());
        if mode != eventstream::Mode::Sse {
            return Err(UPSTREAM);
        }
        let body = eventstream::body(
            response.bytes_stream(),
            mode,
            false,
            signer.stats.clone(),
            Some(MessageStream::new(call.model, target.wire, signed)),
        );
        return Ok((
            [
                ("content-type", "text/event-stream"),
                ("cache-control", "no-store"),
            ],
            body,
        )
            .into_response());
    }
    if !json_content_type(response.headers()) {
        return Err(UPSTREAM);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return Err(UPSTREAM);
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut message: Value = serde_json::from_slice(&bytes).map_err(|_| UPSTREAM)?;
    if target.wire == Wire::Converse {
        message = converse::response(&message, signed).ok_or(UPSTREAM)?;
    }
    normalize_message(&mut message, &call.model).ok_or(UPSTREAM)?;
    signer.stats.record_json(Some(&message));
    Ok(Json(message).into_response())
}

fn json_content_type(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("content-type").iter();
    values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        && values.next().is_none()
}

pub(super) async fn invoke(State(signer): State<Arc<Signer>>, request: Request) -> Response {
    if let Some(r) = metadata::gate(&signer, request.headers()) {
        return r;
    }
    if !signer.metadata.messages {
        return error(StatusCode::NOT_FOUND);
    }
    if request.headers().contains_key("content-encoding") || !json_content_type(request.headers()) {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let Ok(bytes) = to_bytes(request.into_body(), MAX_BYTES).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let mut call = match Invocation::parse(&bytes) {
        Ok(call) => call,
        Err(status) => return error(status),
    };
    drop(bytes);
    let target = match signer
        .metadata
        .claude_target(&signer, &call.model, metadata::ClaudeOp::Messages)
        .await
    {
        Ok(id) => id,
        Err(status) => return error(status),
    };
    if target.wire == Wire::Converse {
        let Some(body) = converse::request(&call.body, &target.id) else {
            return error(BAD);
        };
        call.body = body;
    } else {
        // The native field filter removes display, whereas Converse must
        // see the original config to reject unsupported combinations.
        let Some(fields) = call.body.as_object_mut() else {
            return error(BAD);
        };
        metadata::invoke_fields(fields);
        if native_history(&mut call.body).is_none() {
            return error(BAD);
        }
    }
    // Bound time to a complete JSON response or to streaming headers. Once
    // streaming, the signed client's per-read timeout applies to the body.
    let response = tokio::time::timeout(Duration::from_secs(360), send(&signer, call, target))
        .await
        .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
    response.unwrap_or_else(|status| {
        signer.stats.record_json(None);
        error(status)
    })
}

const INPUT_FIELDS: [&str; 3] = [
    "input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

// Native Invoke supports typed content blocks directly. Preserve their order,
// signatures, cache marks, and arbitrary tool JSON; only wrap bare result text.
fn native_history(body: &mut Value) -> Option<()> {
    for msg in body.get_mut("messages")?.as_array_mut()? {
        let assistant = msg["role"] == "assistant";
        let Some(blocks) = msg.get_mut("content")?.as_array_mut() else {
            continue;
        };
        for block in blocks {
            match block["type"].as_str()? {
                "tool_use" if assistant => valid_tool(block)?,
                "tool_result" if !assistant => {
                    if block["tool_use_id"].as_str()?.is_empty() {
                        return None;
                    }
                    match block.get_mut("content") {
                        None | Some(Value::String(_)) => (),
                        Some(Value::Array(parts)) => {
                            for part in parts {
                                if part.is_string() {
                                    *part = json!({"type":"text","text":part.take()});
                                } else if part["type"] == "image" {
                                    converse::image_source(part)?;
                                } else {
                                    part["type"].as_str()?;
                                }
                            }
                        }
                        _ => return None,
                    }
                }
                "image" if !assistant => {
                    converse::image_source(block)?;
                }
                "tool_use" | "tool_result" | "image" => return None,
                _ => (),
            }
        }
    }
    Some(())
}

fn normalize_message(value: &mut Value, model: &str) -> Option<()> {
    if value["type"] != "message"
        || value["role"] != "assistant"
        || value["id"].as_str().is_none_or(str::is_empty)
        || !value["content"].is_array()
    {
        return None;
    }
    let mut saw_tool = false;
    for block in value.get("content")?.as_array()? {
        if block["type"].as_str()? == "tool_use" {
            valid_tool(block)?;
            saw_tool = true;
        }
    }
    if value["stop_reason"] == "tool_use" && !saw_tool {
        return None;
    }
    let usage = &value["usage"];
    usage["input_tokens"].as_u64()?;
    usage["output_tokens"].as_u64()?;
    for key in &INPUT_FIELDS[1..] {
        if let Some(n) = usage.get(key) {
            n.as_u64()?;
        }
    }
    value.as_object_mut()?.retain(|k, _| {
        matches!(
            k.as_str(),
            "id" | "type"
                | "role"
                | "model"
                | "content"
                | "stop_reason"
                | "stop_sequence"
                | "usage"
        )
    });
    value["model"] = Value::String(model.to_owned());
    Some(())
}

fn valid_tool(block: &Value) -> Option<()> {
    if block["id"].as_str()?.is_empty() || block["name"].as_str()?.is_empty() {
        return None;
    }
    block["input"].as_object()?;
    Some(())
}

#[derive(PartialEq)]
enum Block {
    Text,
    Tool(String),
    Other,
}

#[derive(PartialEq)]
enum Phase {
    Start,
    Ready,
    Block(u64, Block),
    Stopping,
    Complete,
}

// Claude Invoke already reports uncached input tokens separately. Do NOT
// subtract cache counts again, unlike the inclusive LiteLLM prompt_tokens.
// Keep the opening usage for clients that read it there, and also emit the
// terminal summary without creating a second message_start.
pub(super) struct MessageStream {
    model: String,
    phase: Phase,
    input: [u64; 3],
    next_index: u64,
    saw_tool: bool,
    converse: Option<converse::Stream>,
}

impl MessageStream {
    fn new(model: String, wire: Wire, signed: bool) -> Self {
        Self {
            model,
            phase: Phase::Start,
            input: [0; 3],
            next_index: 0,
            saw_tool: false,
            converse: (wire == Wire::Converse).then(|| converse::Stream::new(signed)),
        }
    }

    pub(super) fn complete(&self) -> bool {
        self.phase == Phase::Complete
    }

    pub(super) fn translate(&mut self, kind: &str, event: Value) -> Option<Vec<Value>> {
        let events = match &mut self.converse {
            Some(state) => state.events(kind, &event, &self.phase, self.next_index)?,
            None if kind == "chunk" => vec![event],
            None => return None,
        };
        events
            .into_iter()
            .map(|event| self.normalize(event))
            .collect()
    }

    fn normalize(&mut self, mut event: Value) -> Option<Value> {
        match event["type"].as_str()? {
            "ping" => return Some(json!({"type":"ping"})),
            "message_start" if self.phase == Phase::Start => {
                let message = event.get_mut("message")?;
                normalize_message(message, &self.model)?;
                self.input = INPUT_FIELDS.map(|k| message["usage"][k].as_u64().unwrap_or(0));
                self.phase = Phase::Ready;
            }
            "content_block_start" if self.phase == Phase::Ready => {
                let index = event["index"].as_u64()?;
                if index != self.next_index {
                    return None;
                }
                let block = &event["content_block"];
                let active = match block["type"].as_str()? {
                    "text" => {
                        block["text"].as_str()?;
                        Block::Text
                    }
                    "tool_use" => {
                        valid_tool(block)?;
                        if !block["input"].as_object()?.is_empty() {
                            return None;
                        }
                        Block::Tool(String::new())
                    }
                    _ => Block::Other,
                };
                self.phase = Phase::Block(index, active);
            }
            "content_block_delta" => {
                let Phase::Block(index, active) = &mut self.phase else {
                    return None;
                };
                if event["index"].as_u64()? != *index {
                    return None;
                }
                let delta = &event["delta"];
                match (active, delta["type"].as_str()?) {
                    (Block::Tool(fragments), "input_json_delta") => {
                        let next = delta["partial_json"].as_str()?;
                        if next.len() > MAX_BYTES - fragments.len() {
                            return None;
                        }
                        fragments.push_str(next);
                    }
                    (Block::Tool(_), _) | (_, "input_json_delta") => return None,
                    (Block::Text, "text_delta") => {
                        delta["text"].as_str()?;
                    }
                    // Other native Claude delta types are kept intact.
                    _ => (),
                }
            }
            "content_block_stop" => {
                let Phase::Block(index, active) = &self.phase else {
                    return None;
                };
                if event["index"].as_u64()? != *index {
                    return None;
                }
                if let Block::Tool(fragments) = active {
                    if !fragments.is_empty() {
                        // The wire fragments stay byte-for-byte intact. A
                        // partial/malformed object cannot end a successful turn.
                        serde_json::from_str::<serde_json::Map<String, Value>>(fragments).ok()?;
                    }
                    self.saw_tool = true;
                }
                self.next_index = index.checked_add(1)?;
                self.phase = Phase::Ready;
            }
            "message_delta" if self.phase == Phase::Ready => {
                if event["delta"]["stop_reason"].as_str()? == "tool_use" && !self.saw_tool {
                    return None;
                }
                let usage = event.get_mut("usage")?.as_object_mut()?;
                usage.get("output_tokens")?.as_u64()?;
                for (key, first) in INPUT_FIELDS.into_iter().zip(self.input) {
                    let count = match usage.get(key) {
                        Some(n) => n.as_u64()?.max(first),
                        None => first,
                    };
                    if count > 0 || key == "input_tokens" {
                        usage.insert(key.to_owned(), Value::from(count));
                    } else {
                        usage.remove(key);
                    }
                }
                self.phase = Phase::Stopping;
            }
            "message_stop" if self.phase == Phase::Stopping => {
                self.phase = Phase::Complete;
                return Some(json!({"type":"message_stop"}));
            }
            // Includes error events, duplicate starts, missing deltas, and any
            // malformed or unexpected event type. Never echo provider text.
            _ => return None,
        }
        // Restrict each envelope, not arbitrary text or tool use content.
        // In particular, never leak diagnostics or let invocationMetrics
        // (which can include cached tokens) overwrite the native usage.
        let fields: &[&str] = match event["type"].as_str()? {
            "message_start" => &["message"],
            "content_block_start" => &["index", "content_block"],
            "content_block_delta" => &["index", "delta"],
            "content_block_stop" => &["index"],
            "message_delta" => &["delta", "usage"],
            _ => return None,
        };
        event
            .as_object_mut()?
            .retain(|k, _| k == "type" || fields.contains(&k.as_str()));
        Some(event)
    }
}

#[cfg(test)]
mod tests;
