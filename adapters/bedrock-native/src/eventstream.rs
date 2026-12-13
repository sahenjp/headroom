//! Bedrock v0.46 native mode: Amazon EventStream on the AWS side;
//! explicit binary Accept preserves bytes, other streaming clients get SSE.
//! Smithy owns frame and CRC validation. Cap lengths before reserving memory.
use std::sync::{Arc, Mutex};

use super::messages::MessageStream;

use aws_smithy_eventstream::frame::read_message_from;
use aws_smithy_types::event_stream::Message;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::{Buf, BytesMut};
use futures_util::{stream, Stream, StreamExt};
use serde_json::{json, Value};

pub const BINARY: &str = "application/vnd.amazon.eventstream";
const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_HEADERS: usize = 128 * 1024;
const MAX_JSON_TELEMETRY: usize = 1024 * 1024;
const MAX_PART: usize = 1_000_000;
const MAX_ENVELOPE: usize = 2 * MAX_PART;
const CRC: &str = "bedrock_eventstream_crc_mismatch";
const MALFORMED: &str = "bedrock_eventstream_parse_failed";

fn binary(s: &str) -> bool {
    s.split(';')
        .next()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(BINARY))
}

pub fn wants_binary(h: &HeaderMap) -> bool {
    h.get_all("accept")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(binary)
}

fn one_is(h: &HeaderMap, name: &str, expected: &str) -> bool {
    let mut values = h.get_all(name).iter();
    values
        .next()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(expected))
        && values.next().is_none()
}

// Inspect the two independent media types before dispatch sets the AWS Accept.
// The application still must authenticate, supply an allowed model and opt in
// to the separate native signer. This choice never changes the signed request.
pub fn requests_json_sse(h: &HeaderMap) -> bool {
    one_is(h, "accept", "text/event-stream")
        && one_is(h, "content-type", "application/json")
        && one_is(h, "x-amzn-bedrock-accept", "application/json")
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Sse,
    InvokeJson,
    Opaque,
    Binary,
    Other,
}

impl Mode {
    pub fn emits_sse(self) -> bool {
        matches!(self, Self::Sse | Self::InvokeJson)
    }

    pub fn json_sse(status: StatusCode, h: &HeaderMap) -> Self {
        // Decide the representation once, before sending any headers. Never
        // use an ambiguous or protected wire image as the source of JSON SSE.
        if status == StatusCode::OK
            && one_is(h, "content-type", BINARY)
            && one_is(h, "x-amzn-bedrock-content-type", "application/json")
            && ![
                "content-encoding",
                "content-range",
                "content-digest",
                "content-md5",
                "digest",
                "repr-digest",
                "etag",
                "trailer",
                "signature",
                "signature-input",
                "cache-control",
            ]
            .iter()
            .any(|key| h.contains_key(*key))
        {
            Self::InvokeJson
        } else {
            Self::Opaque
        }
    }

    pub fn choose(streaming: bool, raw: bool, response: &HeaderMap) -> Self {
        if !streaming
            || response.contains_key("content-encoding")
            || !response
                .get("content-type")
                .and_then(|h| h.to_str().ok())
                .is_some_and(binary)
        {
            Self::Other
        } else if raw {
            Self::Binary
        } else {
            Self::Sse
        }
    }
}

#[derive(Default)]
struct Usage {
    input: u64,
    output: u64,
    created: u64,
    read: u64,
    stop: Option<&'static str>,
    failed: bool,
}

impl Usage {
    fn observe(&mut self, v: &Value) {
        for usage in [
            v.get("usage"),
            v.pointer("/message/usage"),
            v.pointer("/metadata/usage"),
            v.get("amazon-bedrock-invocationMetrics"),
        ]
        .into_iter()
        .flatten()
        {
            let field = |keys: &[&str]| {
                keys.iter()
                    .filter_map(|k| usage.get(k)?.as_u64())
                    .max()
                    .unwrap_or(0)
            };
            self.input = self
                .input
                .max(field(&["input_tokens", "inputTokens", "inputTokenCount"]));
            self.output = self.output.max(field(&[
                "output_tokens",
                "outputTokens",
                "outputTokenCount",
            ]));
            self.created = self.created.max(field(&[
                "cache_creation_input_tokens",
                "cacheWriteInputTokens",
            ]));
            self.read = self
                .read
                .max(field(&["cache_read_input_tokens", "cacheReadInputTokens"]));
        }
        let reason = [
            v.get("stop_reason"),
            v.get("stopReason"),
            v.pointer("/delta/stop_reason"),
            v.pointer("/message/stop_reason"),
        ]
        .into_iter()
        .flatten()
        .find_map(Value::as_str);
        if let Some(reason) = reason {
            // Do not retain arbitrary response text or create unbounded labels.
            self.stop = Some(
                [
                    "end_turn",
                    "max_tokens",
                    "stop_sequence",
                    "tool_use",
                    "pause_turn",
                    "refusal",
                    "guardrail_intervened",
                    "content_filtered",
                    "model_context_window_exceeded",
                ]
                .into_iter()
                .find(|r| *r == reason)
                .unwrap_or("other"),
            );
        }
        self.failed |= v.get("type").is_some_and(|t| t == "error");
    }
}

#[derive(Default)]
struct Totals {
    completed: u64,
    failed: u64,
    usage: Usage,
}

#[derive(Default)]
pub struct Stats(Mutex<Totals>);

impl Stats {
    fn record(&self, item: &Usage) {
        let mut t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        t.completed = t.completed.saturating_add(1);
        if item.failed {
            t.failed = t.failed.saturating_add(1);
            return;
        }
        t.usage.input = t.usage.input.saturating_add(item.input);
        t.usage.output = t.usage.output.saturating_add(item.output);
        t.usage.created = t.usage.created.saturating_add(item.created);
        t.usage.read = t.usage.read.saturating_add(item.read);
        t.usage.stop = item.stop;
    }

    pub(super) fn record_json(&self, message: Option<&Value>) {
        let mut usage = Usage::default();
        if let Some(value) = message {
            usage.observe(value);
        } else {
            usage.failed = true;
        }
        self.record(&usage);
    }

    pub fn snapshot(&self) -> Value {
        let t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        json!({"completed":t.completed,"failed":t.failed, "input_tokens":t.usage.input,
            "output_tokens":t.usage.output,"cache_creation_input_tokens":t.usage.created,
            "cache_read_input_tokens":t.usage.read,"last_stop_reason":t.usage.stop})
    }
}

#[derive(Default)]
struct Decoder {
    partial: BytesMut,
    length: usize,
    strict: bool,
}

impl Decoder {
    // Consume at most a single frame, leaving the rest of this network chunk
    // available before the next socket poll. Stranded unknown events must not
    // hide subsequent content or message_stop.
    fn next(&mut self, data: &mut Bytes) -> Result<Option<Message>, &'static str> {
        if self.length == 0 {
            let n = (12 - self.partial.len()).min(data.len());
            self.partial.extend_from_slice(&data.split_to(n));
            if self.partial.len() < 12 {
                return Ok(None);
            }
            let mut prelude = &self.partial[..];
            let total = prelude.get_u32() as usize;
            let headers = prelude.get_u32() as usize;
            if !(16..=MAX_FRAME).contains(&total) || headers > MAX_HEADERS || headers > total - 16 {
                return Err(MALFORMED);
            }
            if self.strict && total - 16 - headers > MAX_ENVELOPE {
                return Err(MALFORMED);
            }
            if crc32fast::hash(&self.partial[..8]) != prelude.get_u32() {
                return Err(CRC);
            }
            self.length = total;
        }
        let n = (self.length - self.partial.len()).min(data.len());
        self.partial.extend_from_slice(&data.split_to(n));
        if self.partial.len() < self.length {
            return Ok(None);
        }
        let end = self.length - 4;
        self.length = 0;
        let frame = self.partial.split().freeze();
        read_message_from(frame.clone()).map(Some).map_err(|_| {
            if crc32fast::hash(&frame[..end]) != (&frame[end..]).get_u32() {
                CRC
            } else {
                MALFORMED
            }
        })
    }
}

fn string_header<'a>(msg: &'a Message, key: &str) -> Option<&'a str> {
    let mut matches = msg.headers().iter().filter(|h| h.name().as_str() == key);
    let value = matches.next()?.value().as_string().ok()?.as_str();
    matches.next().is_none().then_some(value)
}

// InvokeModelWithResponseStream JSON PayloadPart, not the Messages bridge
// or a Converse payload. Named fields reject duplicate keys after unescaping.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadPart {
    bytes: String,
}

fn decode_json_part(payload: &[u8]) -> Result<Bytes, &'static str> {
    // AWS PayloadPart.bytes is at most 1,000,000 decoded bytes. Also bound
    // allocation for the JSON envelope before deserializing its string.
    if payload.len() > MAX_ENVELOPE || !payload.trim_ascii_start().starts_with(b"{") {
        return Err(MALFORMED);
    }
    let part: PayloadPart = serde_json::from_slice(payload).map_err(|_| MALFORMED)?;
    if part.bytes.len() > MAX_PART.div_ceil(3) * 4 {
        return Err(MALFORMED);
    }
    let bytes = STANDARD.decode(part.bytes).map_err(|_| MALFORMED)?;
    if bytes.len() > MAX_PART {
        return Err(MALFORMED);
    }
    Ok(Bytes::from(bytes))
}

fn frame(
    msg: &Message,
    usage: &mut Usage,
    mode: Mode,
    messages: Option<&mut MessageStream>,
) -> Result<Option<Bytes>, &'static str> {
    if matches!(
        string_header(msg, ":message-type"),
        Some("exception" | "error")
    ) {
        return Err("bedrock_upstream_exception");
    }
    let kind = string_header(msg, ":event-type").ok_or("bedrock_eventstream_missing_event_type")?;
    let strict = mode == Mode::InvokeJson;
    if strict
        && (kind != "chunk"
            || string_header(msg, ":message-type") != Some("event")
            || string_header(msg, ":content-type") != Some("application/json")
            || msg.headers().len() != 3)
    {
        return Err(MALFORMED);
    }
    if !matches!(
        kind,
        "chunk"
            | "messageStart"
            | "contentBlockStart"
            | "contentBlockDelta"
            | "contentBlockStop"
            | "messageStop"
            | "metadata"
    ) {
        return Ok(None);
    }
    if messages.is_some() && string_header(msg, ":message-type") != Some("event") {
        return Err(MALFORMED);
    }
    let mut payload = if strict {
        decode_json_part(msg.payload())?
    } else {
        msg.payload().clone()
    };
    let mut json = serde_json::from_slice::<Value>(&payload).ok();
    if strict && json.is_none() {
        return Err(MALFORMED);
    }
    // The pinned Rust fixtures carry plain JSON; AWS InvokeModel also has
    // the Smithy PayloadPart {"bytes":"<base64>"} wrapper.
    if kind == "chunk" && !strict {
        if let Some(encoded) = json
            .as_ref()
            .and_then(|v| v.get("bytes"))
            .and_then(Value::as_str)
        {
            payload = Bytes::from(STANDARD.decode(encoded).map_err(|_| MALFORMED)?);
            json = serde_json::from_slice(&payload).ok();
        }
    }
    if let Some(stream) = messages {
        use std::fmt::Write;
        let events = stream
            .translate(kind, json.ok_or(MALFORMED)?)
            .ok_or(MALFORMED)?;
        let mut frames = String::new();
        for event in events {
            usage.observe(&event);
            let name = event["type"].as_str().ok_or(MALFORMED)?;
            write!(&mut frames, "event: {name}\ndata: {event}\n\n").map_err(|_| MALFORMED)?;
        }
        return Ok((!frames.is_empty()).then(|| Bytes::from(frames)));
    }
    if let Some(v) = json.as_ref() {
        usage.observe(v);
    }
    if !mode.emits_sse() {
        return Ok(None);
    }
    let mut s = String::new();
    if let Some(event) = json
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        })
    {
        s.push_str("event: ");
        s.push_str(event);
        s.push('\n');
    }
    // Never let an embedded newline introduce a second SSE field.
    let text = std::str::from_utf8(&payload).map_err(|_| MALFORMED)?;
    let mut rest = text;
    loop {
        let (line, tail) = rest.split_at(rest.find(['\r', '\n']).unwrap_or(rest.len()));
        if s.len() + line.len() + 8 > 2 * MAX_FRAME {
            return Err(MALFORMED);
        }
        s.push_str("data: ");
        s.push_str(line);
        s.push('\n');
        if tail.is_empty() {
            break;
        }
        rest = tail.strip_prefix("\r\n").unwrap_or(&tail[1..]);
    }
    s.push('\n');
    Ok(Some(Bytes::from(s)))
}

fn error_frame(code: &str) -> Bytes {
    let body = json!({"type":"error","error":{"type":code,"message":"Bedrock stream terminated."}});
    Bytes::from(format!("event: error\ndata: {body}\n\n"))
}

#[derive(Default)]
struct State {
    decoder: Decoder,
    remaining: Bytes,
    usage: Usage,
    sample: BytesMut,
    done: bool,
    messages: Option<MessageStream>,
}

pub fn body<S>(
    input: S,
    mode: Mode,
    failed: bool,
    stats: Arc<Stats>,
    messages: Option<MessageStream>,
) -> Body
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin + Send + 'static,
{
    let init = State {
        decoder: Decoder {
            strict: mode == Mode::InvokeJson,
            ..Default::default()
        },
        messages,
        usage: Usage {
            failed,
            ..Default::default()
        },
        ..Default::default()
    };
    Body::from_stream(stream::unfold(
        (input, init, stats),
        move |(mut input, mut state, stats)| async move {
            if state.done {
                return None;
            }
            let output = loop {
                if mode.emits_sse() && !state.remaining.is_empty() {
                    match state
                        .decoder
                        .next(&mut state.remaining)
                        .and_then(|msg| match msg {
                            Some(msg) => {
                                frame(&msg, &mut state.usage, mode, state.messages.as_mut())
                            }
                            None => Ok(None),
                        }) {
                        Ok(Some(bytes)) => {
                            if state.messages.as_ref().is_some_and(MessageStream::complete) {
                                // Anthropic message_stop is terminal. Do not append
                                // diagnostics or wait indefinitely for a socket close.
                                state.done = true;
                                stats.record(&state.usage);
                            }
                            break Ok(bytes);
                        }
                        Ok(None) => continue,
                        Err(code) => {
                            state.usage.failed = true;
                            state.done = true;
                            stats.record(&state.usage);
                            break Ok(error_frame(if state.messages.is_some() {
                                "api_error"
                            } else {
                                code
                            }));
                        }
                    }
                }
                match input.next().await {
                    Some(Ok(chunk)) if mode.emits_sse() => state.remaining = chunk,
                    Some(Ok(chunk)) => {
                        if mode == Mode::Binary && !state.usage.failed {
                            let mut data = chunk.clone();
                            while !data.is_empty() {
                                match state.decoder.next(&mut data) {
                                    Ok(Some(msg))
                                        if frame(&msg, &mut state.usage, mode, None).is_err() =>
                                    {
                                        state.usage.failed = true;
                                        break;
                                    }
                                    Ok(_) => (),
                                    Err(_) => {
                                        state.usage.failed = true;
                                        break;
                                    }
                                }
                            }
                        } else if mode == Mode::Other && state.sample.len() <= MAX_JSON_TELEMETRY {
                            let count =
                                chunk.len().min(MAX_JSON_TELEMETRY + 1 - state.sample.len());
                            state.sample.extend_from_slice(&chunk[..count]);
                        }
                        break Ok(chunk);
                    }
                    Some(Err(e)) => {
                        state.usage.failed = true;
                        stats.record(&state.usage);
                        state.done = true;
                        if state.messages.is_some() {
                            break Ok(error_frame("api_error"));
                        }
                        if mode == Mode::InvokeJson {
                            break Ok(error_frame("bedrock_eventstream_upstream_io_error"));
                        }
                        break Err(std::io::Error::other(e.without_url()));
                    }
                    None => {
                        if mode == Mode::Other && state.sample.len() <= MAX_JSON_TELEMETRY {
                            if let Ok(v) = serde_json::from_slice::<Value>(&state.sample) {
                                state.usage.observe(&v);
                            }
                        }
                        // The Messages adapter requires message_stop even if the
                        // connection ended exactly on a valid frame boundary.
                        let truncated =
                            !state.decoder.partial.is_empty() || state.messages.is_some();
                        state.usage.failed |= truncated;
                        stats.record(&state.usage);
                        if truncated && mode.emits_sse() {
                            state.done = true;
                            break Ok(error_frame(if state.messages.is_some() {
                                "api_error"
                            } else {
                                "bedrock_eventstream_truncated"
                            }));
                        }
                        return None;
                    }
                }
            };
            Some((output, (input, state, stats)))
        },
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use aws_smithy_eventstream::frame::write_message_to;
    use aws_smithy_types::event_stream::{Header, HeaderValue};
    use axum::body::to_bytes;

    pub fn encode(kind: &str, payload: &[u8]) -> Vec<u8> {
        let mut headers = vec![Header::new(
            ":message-type",
            HeaderValue::String(
                if kind == "exception" {
                    "exception"
                } else {
                    "event"
                }
                .into(),
            ),
        )];
        if !kind.is_empty() {
            headers.push(Header::new(
                ":event-type",
                HeaderValue::String(kind.to_string().into()),
            ));
        }
        let mut out = Vec::new();
        write_message_to(
            &Message::new_from_parts(headers, Bytes::copy_from_slice(payload)),
            &mut out,
        )
        .unwrap();
        out
    }

    async fn collect(wire: &[u8], mode: Mode, n: usize) -> (Bytes, Value) {
        let stats = Arc::new(Stats::default());
        let chunks = wire
            .chunks(n)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect::<Vec<_>>();
        let stream = body(stream::iter(chunks), mode, false, stats.clone(), None);
        let bytes = to_bytes(stream, 64 * 1024).await.unwrap();
        (bytes, stats.snapshot())
    }

    #[tokio::test]
    async fn pinned_six_frame_usage_survives_splits_and_unknown_events() {
        // Same sequence, text, usage and termination as af9f752
        // tests/integration_bedrock_streaming.rs::synthesize_bedrock_stream.
        let events = [
            json!({"type":"message_start","message":{"id":"msg_01ABCDEF","type":"message","role":"assistant",
                "model":"claude-3-haiku-20240307","content":[],"stop_reason":null,"stop_sequence":null,
                "usage":{"input_tokens":7,"output_tokens":1}}}),
            json!({"type":"content_block_start","content_block":{"type":"text","text":""},"index":0}),
            json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"OK"},"index":0}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        let mut wire = Vec::new();
        let mut expected = String::new();
        for e in events {
            wire.extend(encode("future", b"{}"));
            wire.extend(encode("chunk", e.to_string().as_bytes()));
            expected.push_str(&format!(
                "event: {}\ndata: {e}\n\n",
                e["type"].as_str().unwrap()
            ));
        }
        for n in [1, 12, 100, wire.len()] {
            let (out, stats) = collect(&wire, Mode::Sse, n).await;
            assert_eq!(out, expected);
            assert_eq!(stats["input_tokens"], 7);
            assert_eq!(stats["output_tokens"], 2);
            assert_eq!(stats["last_stop_reason"], "end_turn");
            assert_eq!(stats["failed"], 0);
        }
        let (raw, stats) = collect(&wire, Mode::Binary, 11).await;
        assert_eq!(raw, wire);
        assert_eq!(stats["output_tokens"], 2);
    }

    #[tokio::test]
    async fn converse_usage_wrapped_blob_and_invalid_frames() {
        let mut wire = encode("messageStop", br#"{"stopReason":"tool_use"}"#);
        wire.extend(encode(
            "metadata",
            br#"{"usage":{"inputTokens":17,"outputTokens":5,"cacheReadInputTokens":3}}"#,
        ));
        let (out, stats) = collect(&wire, Mode::Sse, 8).await;
        assert!(out.starts_with(b"data: {\"stopReason\""));
        assert_eq!(stats["input_tokens"], 17);
        assert_eq!(stats["cache_read_input_tokens"], 3);
        assert_eq!(stats["last_stop_reason"], "tool_use");
        let wrapped = json!({"bytes":STANDARD.encode(br#"{"type":"message_stop"}"#)});
        let mut wire = encode("chunk", wrapped.to_string().as_bytes());
        let (out, _) = collect(&wire, Mode::Sse, 13).await;
        assert_eq!(
            out,
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let incomplete = wire[..wire.len() - 1].to_vec();
        let mut bad_prelude = wire.clone();
        bad_prelude[8] ^= 1;
        let last = wire.len() - 1;
        wire[last] ^= 1;
        for (bytes, kind) in [
            (wire, CRC),
            (bad_prelude, CRC),
            (incomplete, "bedrock_eventstream_truncated"),
            (vec![0xff; 12], MALFORMED),
            (
                encode("exception", b"private diagnostic"),
                "bedrock_upstream_exception",
            ),
            (encode("", b"{}"), "bedrock_eventstream_missing_event_type"),
        ] {
            let (out, stats) = collect(&bytes, Mode::Sse, 5).await;
            let text = std::str::from_utf8(&out).unwrap();
            assert!(text.starts_with("event: error\n"));
            assert!(text.contains(kind));
            assert!(!text.contains("private diagnostic"));
            assert_eq!(stats["failed"], 1);
        }
    }

    #[tokio::test]
    async fn payload_does_not_forge_sse_fields() {
        let wire = encode(
            "chunk",
            b"{\"type\":\"hi\\nevent: forged\",\r\n\"text\":\"x\"}",
        );
        let (out, _) = collect(&wire, Mode::Sse, 1024).await;
        let text = std::str::from_utf8(&out).unwrap();
        assert_eq!(text.lines().filter(|l| l.starts_with("event:")).count(), 0);
        assert_eq!(text.lines().filter(|l| l.starts_with("data:")).count(), 2);
    }
}
