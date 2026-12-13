//! Direct, explicitly enabled Anthropic Messages endpoint. Only native Claude
//! InvokeModel bodies go through this path, never Converse or a caller's URL.
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::{to_bytes, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::{eventstream, metadata, Signer};

const MAX_BYTES: usize = 25_000_000;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;

fn error(status: StatusCode) -> Response {
    let (kind, text) = match status {
        BAD | StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::UNPROCESSABLE_ENTITY => (
            "invalid_request_error",
            "Invalid or unsupported Claude Invoke request or model.",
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
    body: Bytes,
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
        // Only the Invoke fields survive: no model, stream flag, endpoint,
        // first-party context_management, caller version or beta flags.
        metadata::invoke_fields(fields);
        let body = Bytes::from(serde_json::to_vec(&body).map_err(|_| BAD)?);
        if body.len() > MAX_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        Ok(Self {
            model,
            stream,
            body,
        })
    }
}

async fn send(signer: &Signer, call: Invocation, target: &str) -> Result<Response, StatusCode> {
    let action = if call.stream {
        "invoke-with-response-stream"
    } else {
        "invoke"
    };
    let url = signer.destination(target, action, None)?;
    // Construct all AWS headers locally, never from the incoming SDK request.
    let mut headers = HeaderMap::new();
    let json_type = HeaderValue::from_static("application/json");
    headers.insert("content-type", json_type.clone());
    if call.stream {
        headers.insert("accept", HeaderValue::from_static(eventstream::BINARY));
        headers.insert("x-amzn-bedrock-accept", json_type);
    } else {
        headers.insert("accept", json_type);
    }
    let request = signer
        .signed(Method::POST, url, headers, call.body, SystemTime::now())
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
            Some(MessageStream::new(call.model)),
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
    let call = match Invocation::parse(&bytes) {
        Ok(call) => call,
        Err(status) => return error(status),
    };
    drop(bytes);
    let target = match signer
        .metadata
        .claude_target(&signer, &call.model, metadata::ClaudeOp::Invoke)
        .await
    {
        Ok(id) => id,
        Err(status) => return error(status),
    };
    // Bound time to a complete JSON response or to streaming headers. Once
    // streaming, the signed client's per-read timeout applies to the body.
    let response = tokio::time::timeout(Duration::from_secs(360), send(&signer, call, &target))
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

fn normalize_message(value: &mut Value, model: &str) -> Option<()> {
    if value["type"] != "message"
        || value["role"] != "assistant"
        || value["id"].as_str().is_none_or(str::is_empty)
        || !value["content"].is_array()
    {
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

#[derive(PartialEq)]
enum Phase {
    Start,
    Ready,
    Block(u64),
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
}

impl MessageStream {
    fn new(model: String) -> Self {
        Self {
            model,
            phase: Phase::Start,
            input: [0; 3],
        }
    }

    pub(super) fn complete(&self) -> bool {
        self.phase == Phase::Complete
    }

    pub(super) fn translate(&mut self, mut event: Value) -> Option<Value> {
        match event["type"].as_str()? {
            "ping" => return Some(json!({"type":"ping"})),
            "message_start" if self.phase == Phase::Start => {
                let message = event.get_mut("message")?;
                normalize_message(message, &self.model)?;
                self.input = INPUT_FIELDS.map(|k| message["usage"][k].as_u64().unwrap_or(0));
                self.phase = Phase::Ready;
            }
            "content_block_start" if self.phase == Phase::Ready => {
                event["content_block"]["type"].as_str()?;
                self.phase = Phase::Block(event["index"].as_u64()?);
            }
            "content_block_delta" if self.phase == Phase::Block(event["index"].as_u64()?) => {
                event["delta"]["type"].as_str()?;
            }
            "content_block_stop" if self.phase == Phase::Block(event["index"].as_u64()?) => {
                self.phase = Phase::Ready;
            }
            "message_delta" if self.phase == Phase::Ready => {
                event["delta"]["stop_reason"].as_str()?;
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
