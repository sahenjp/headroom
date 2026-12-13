//! Bounded Claude Messages ↔ Bedrock Converse translation for operator pins.
//! No network calls or credential/config lookup belong in this module.
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use super::{Block, Phase};

mod signed;

fn identifier(v: &Value, is_call_id: bool) -> Option<&str> {
    let s = v.as_str()?;
    ((1..=64).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || b == b'-'
                || b == b'_'
                || (is_call_id && matches!(b, b'.' | b':'))
        }))
    .then_some(s)
}

fn cache_point(block: &Value, out: &mut Vec<Value>) -> Option<()> {
    if let Some(control) = block.get("cache_control") {
        if control["type"] != "ephemeral" {
            return None;
        }
        let mut point = json!({"type":"default"});
        match control.get("ttl") {
            None => (),
            Some(ttl) if ttl == "5m" || ttl == "1h" => point["ttl"] = ttl.clone(),
            _ => return None,
        }
        out.push(json!({"cachePoint":point}));
    }
    Some(())
}

pub(super) fn image_source(block: &Value) -> Option<(&'static str, &str)> {
    let source = &block["source"];
    // Do not download user URLs or delegate an S3 fetch to the AWS identity.
    if source["type"] != "base64" {
        return None;
    }
    let format = match source["media_type"].as_str()? {
        "image/png" => "png",
        "image/jpeg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return None,
    };
    let data = source["data"].as_str()?;
    if data.is_empty() || data.len() > 5_000_000 || STANDARD.decode(data).is_err() {
        return None;
    }
    Some((format, data))
}

fn image(block: &Value) -> Option<Value> {
    let (format, data) = image_source(block)?;
    Some(json!({"image":{"format":format,"source":{"bytes":data}}}))
}

fn tool_result(block: &Value, lifted: &mut Vec<Value>) -> Option<Value> {
    let id = identifier(&block["tool_use_id"], true)?;
    let mut text = Vec::new();
    let mut images = Vec::new();
    match &block["content"] {
        Value::String(s) => text.push(s.as_str()),
        Value::Array(items) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    text.push(s);
                } else if item["type"] == "text" {
                    text.push(item["text"].as_str()?);
                } else if item["type"] == "image" {
                    images.push(image(item)?);
                } else {
                    return None;
                }
            }
        }
        _ => return None,
    }
    // Match v0.46's mixed-result shape. The native union can represent
    // image-only results without manufacturing an empty text block.
    let content = if text.is_empty() {
        if images.is_empty() {
            return None;
        }
        images
    } else {
        for image in images {
            lifted.push(json!({"text":format!("[Image from the result of tool call {id}]")}));
            lifted.push(image);
        }
        vec![json!({"text":text.join("\n")})]
    };
    let mut result = json!({"toolUseId":id,"content":content});
    if let Some(e) = block.get("is_error") {
        if e.as_bool()? {
            result["status"] = json!("error");
        }
    }
    Some(json!({"toolResult":result}))
}

// Consecutive user messages can be one parallel tool-result turn. Do not
// strand a later result behind a sibling text/image from the previous message.
fn turn(group: &[Value], signed: bool) -> Option<Value> {
    let role = group.first()?["role"].as_str()?;
    let mut results = Vec::new();
    let mut other = Vec::new();
    for msg in group {
        if let Some(text) = msg["content"].as_str() {
            other.push(json!({"text":text}));
            continue;
        }
        let mut lifted = Vec::new();
        let mut siblings = Vec::new();
        for b in msg["content"].as_array()? {
            let part = match (role, b["type"].as_str()?) {
                (_, "text") => json!({"text":b["text"].as_str()?}),
                ("user", "image") => image(b)?,
                ("user", "tool_result") => {
                    results.push(tool_result(b, &mut lifted)?);
                    cache_point(b, &mut results)?;
                    continue;
                }
                ("assistant", "thinking") if signed && other.is_empty() && siblings.is_empty() => {
                    signed::history(b)?
                }
                ("assistant", "tool_use") => {
                    if signed
                        && other
                            .first()
                            .or_else(|| siblings.first())?
                            .get("reasoningContent")
                            .is_none()
                    {
                        return None;
                    }
                    let id = identifier(&b["id"], true)?;
                    let name = identifier(&b["name"], false)?;
                    let input = b["input"].as_object()?;
                    json!({"toolUse":{"toolUseId":id,"name":name,"input":input}})
                }
                // Never silently discard a signed continuation or a document.
                _ => return None,
            };
            siblings.push(part);
            cache_point(b, &mut siblings)?;
        }
        other.extend(lifted);
        other.extend(siblings);
    }
    results.extend(other);
    (!results.is_empty()).then(|| json!({"role":role,"content":results}))
}

fn tools(v: &Value, out: &mut Value, history: bool) -> Option<()> {
    let choice = v.get("tool_choice");
    let kind = match choice {
        Some(c)
            if c.get("disable_parallel_tool_use")
                .is_some_and(|flag| flag != false) =>
        {
            return None
        }
        Some(c) => c["type"].as_str()?,
        None => "auto",
    };
    let tools = v
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    // Converse has no toolChoice.none. Never turn "none" into "auto".
    if kind == "none" || tools.is_empty() {
        return (!history && matches!(kind, "auto" | "none")).then_some(());
    }
    let mut specs = Vec::new();
    for t in tools {
        let name = identifier(&t["name"], false)?;
        let schema = t["input_schema"].as_object()?;
        let mut spec = json!({"name":name, "inputSchema":{"json":schema}});
        if let Some(description) = t.get("description") {
            spec["description"] = json!(description.as_str()?);
        }
        if let Some(strict) = t.get("strict") {
            spec["strict"] = Value::Bool(strict.as_bool()?);
        }
        specs.push(json!({"toolSpec":spec}));
        cache_point(t, &mut specs)?;
    }
    let selected = match kind {
        "auto" => json!({"auto":{}}),
        "any" => json!({"any":{}}),
        "tool" => {
            let name = identifier(&choice?["name"], false)?;
            if !tools.iter().any(|t| t["name"] == name) {
                return None;
            }
            json!({"tool":{"name":name}})
        }
        _ => return None,
    };
    out["toolConfig"] = json!({"tools":specs,"toolChoice":selected});
    Some(())
}

pub(super) fn request(v: &Value, target: &str) -> Option<Value> {
    let mut out = json!({});
    let signed = signed::configure(v, target, &mut out)?;
    let messages = v["messages"]
        .as_array()?
        .chunk_by(|a, b| a["role"] == b["role"])
        .map(|group| turn(group, signed))
        .collect::<Option<Vec<_>>>()?;
    let history = messages.iter().any(|m| {
        m["content"].as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b.get("toolUse").is_some() || b.get("toolResult").is_some())
        })
    });
    let mut config = json!({"maxTokens":v["max_tokens"]});
    for (key, name) in [
        ("temperature", "temperature"),
        ("top_p", "topP"),
        ("stop_sequences", "stopSequences"),
    ] {
        if let Some(value) = v.get(key) {
            if key == "stop_sequences" {
                if !value.as_array()?.iter().all(Value::is_string) {
                    return None;
                }
            } else {
                value.as_f64()?;
            }
            config[name] = value.clone();
        }
    }
    out["inferenceConfig"] = config;
    out["messages"] = Value::Array(messages);
    if let Some(k) = v.get("top_k") {
        out["additionalModelRequestFields"] = json!({"top_k":k.as_u64()?});
    }
    if let Some(system) = v.get("system") {
        let mut blocks = Vec::new();
        if let Some(s) = system.as_str() {
            blocks.push(json!({"text":s}));
        } else {
            for block in system.as_array()? {
                if block["type"] != "text" {
                    return None;
                }
                blocks.push(json!({"text":block["text"].as_str()?}));
                cache_point(block, &mut blocks)?;
            }
        }
        out["system"] = Value::Array(blocks);
    }
    tools(v, &mut out, history)?;
    Some(out)
}

// Public, non-secret correlation ID, independent of AWS account/request IDs.
fn message_id() -> Option<String> {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some(format!(
        "msg_{stamp:016x}{:08x}",
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

fn stop(v: &Value) -> Option<&'static str> {
    match v["stopReason"].as_str()? {
        "end_turn" | "guardrail_intervened" | "content_filtered" => Some("end_turn"),
        "max_tokens" => Some("max_tokens"),
        "tool_use" => Some("tool_use"),
        "stop_sequence" => Some("stop_sequence"),
        "model_context_window_exceeded" => Some("model_context_window_exceeded"),
        _ => None,
    }
}

fn usage(v: &Value) -> Option<Value> {
    // Raw Converse inputTokens already excludes the two cache buckets.
    let u = &v["usage"];
    let mut result = json!({"input_tokens":u["inputTokens"].as_u64()?,
        "output_tokens":u["outputTokens"].as_u64()?});
    for (key, name) in [
        ("cacheReadInputTokens", "cache_read_input_tokens"),
        ("cacheWriteInputTokens", "cache_creation_input_tokens"),
    ] {
        if let Some(count) = u.get(key) {
            result[name] = Value::from(count.as_u64()?);
        }
    }
    Some(result)
}

fn tool_use(v: &Value, initial: bool) -> Option<Value> {
    let id = identifier(&v["toolUseId"], true)?;
    let name = identifier(&v["name"], false)?;
    let input = if initial {
        json!({})
    } else {
        Value::Object(v["input"].as_object()?.clone())
    };
    Some(json!({"type":"tool_use","id":id,"name":name,"input":input}))
}

pub(super) fn response(v: &Value, signed: bool) -> Option<Value> {
    let msg = &v["output"]["message"];
    if msg["role"] != "assistant" {
        return None;
    }
    let mut content = Vec::new();
    for (index, block) in msg["content"].as_array()?.iter().enumerate() {
        if block.as_object()?.len() != 1 {
            return None;
        }
        if let Some(r) = block.get("reasoningContent") {
            if !signed || index != 0 {
                return None;
            }
            signed::append(r, &mut content)?;
            continue;
        }
        content.push(if let Some(text) = block.get("text") {
            json!({"type":"text","text":text.as_str()?})
        } else {
            tool_use(&block["toolUse"], false)?
        });
    }
    Some(
        json!({"type":"message","id":message_id()?,"role":"assistant","content":content,
        "stop_reason":stop(v)?,"stop_sequence":null,"usage":usage(v)?}),
    )
}

pub(super) struct Stream {
    pending_stop: Option<&'static str>,
    prefix: signed::Prefix,
}

impl Stream {
    pub(super) fn new(signed: bool) -> Self {
        Self {
            pending_stop: None,
            prefix: signed::Prefix::new(signed),
        }
    }

    // A closed signed prefix emits up to four events in one batch. The
    // shared Messages state machine then validates indices and tool input.
    pub(super) fn events(
        &mut self,
        kind: &str,
        v: &Value,
        phase: &Phase,
        next: u64,
    ) -> Option<Vec<Value>> {
        if let Some(reason) = self.pending_stop.take() {
            if kind != "metadata" {
                return None;
            }
            return Some(vec![
                json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":usage(v)?}),
                json!({"type":"message_stop"}),
            ]);
        }
        let part = match kind {
            "contentBlockStart" => v.get("start"),
            "contentBlockDelta" => v.get("delta"),
            _ => None,
        };
        if let Some(p) = part.filter(|p| p.get("reasoningContent").is_some()) {
            if *phase != Phase::Ready
                || next != 0
                || v["contentBlockIndex"].as_u64()? != 0
                || p.as_object()?.len() != 1
            {
                return None;
            }
            self.prefix
                .push(kind == "contentBlockStart", &p["reasoningContent"])?;
            return Some(Vec::new());
        }
        if self.prefix.pending() {
            if kind != "contentBlockStop" || v["contentBlockIndex"].as_u64()? != 0 {
                return None;
            }
            return self.prefix.finish();
        }
        let index = || self.prefix.index(v["contentBlockIndex"].as_u64()?);
        let mut events = Vec::new();
        match kind {
            "messageStart" if v["role"] == "assistant" => {
                events.push(json!({"type":"message_start","message":{"type":"message",
                    "id":message_id()?,"role":"assistant","content":[],"stop_reason":null,
                    "stop_sequence":null,"usage":{"input_tokens":0,"output_tokens":0}}}));
            }
            "contentBlockStart" => {
                let start = &v["start"];
                if start.as_object()?.len() != 1 {
                    return None;
                }
                events.push(json!({"type":"content_block_start","index":index()?,
                    "content_block":tool_use(&start["toolUse"],true)?}));
            }
            "contentBlockDelta" => {
                let delta = &v["delta"];
                if delta.as_object()?.len() != 1 {
                    return None;
                }
                let piece = if let Some(text) = delta.get("text") {
                    if *phase == Phase::Ready {
                        // AWS emits a start frame only for tool blocks.
                        events.push(json!({"type":"content_block_start","index":index()?,
                            "content_block":{"type":"text","text":""}}));
                    }
                    json!({"type":"text_delta","text":text.as_str()?})
                } else {
                    json!({"type":"input_json_delta","partial_json":delta["toolUse"]["input"].as_str()?})
                };
                events.push(json!({"type":"content_block_delta","index":index()?,"delta":piece}));
            }
            "contentBlockStop" => {
                events.push(json!({"type":"content_block_stop","index":index()?}))
            }
            "messageStop" => {
                // Upstream integration_stats.rs also exercises an abbreviated
                // stream that omits the final text block stop. Never infer a
                // completed tool call from a missing tool stop.
                match phase {
                    Phase::Ready => (),
                    Phase::Block(i, Block::Text) => {
                        events.push(json!({"type":"content_block_stop","index":i}))
                    }
                    _ => return None,
                }
                self.pending_stop = Some(stop(v)?);
            }
            _ => return None,
        }
        Some(events)
    }
}
