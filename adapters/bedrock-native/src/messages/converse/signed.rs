//! The signed, leading Claude subset tested in v0.46.0
//! tests/test_litellm_thinking_fidelity.py. Wire shapes and model constraints
//! come from uv.lock's LiteLLM 1.101.3 (Bedrock Converse transform + factory).
//! All data here is supplied by a caller or provider; never log a buffer.
use serde_json::{json, Value};

// Local bounds for each opaque block, including across many EventStream frames.
const MAX_TEXT: usize = 1 << 20;
const MAX_SIGNATURE: usize = 64 << 10;

// Select by the exact resolved operator pin, never the caller's alias. The
// pinned catalog advertises unchanged explicit budgets for these IDs, and
// unchanged adaptive mode on 4.6 only. Don't silently cap/convert budgets,
// infer support from an opaque application ARN, or route to another model.
fn support(id: &str) -> Option<(u64, bool)> {
    let (region, model) = if id.starts_with("anthropic.") {
        ("", id)
    } else {
        id.split_once('.')?
    };
    match (region, model) {
        ("" | "global" | "us" | "eu" | "au" | "jp", "anthropic.claude-sonnet-4-6") => {
            Some((64_000, true))
        }
        ("" | "global" | "us" | "eu" | "au", "anthropic.claude-opus-4-6-v1") => {
            Some((128_000, true))
        }
        (
            "" | "global" | "us" | "eu" | "au" | "jp" | "us-gov",
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
        )
        | ("" | "global" | "us" | "eu", "anthropic.claude-opus-4-5-20251101-v1:0")
        | (
            "" | "global" | "us" | "eu" | "au" | "jp" | "apac",
            "anthropic.claude-haiku-4-5-20251001-v1:0",
        ) => Some((64_000, false)),
        _ => None,
    }
}

pub(super) fn configure(v: &Value, target: &str, out: &mut Value) -> Option<bool> {
    let Some(t) = v.get("thinking") else {
        return Some(false);
    };
    let fields = t.as_object()?.len();
    if t["type"] == "disabled" && fields == 1 {
        return Some(false);
    }
    let (limit, adaptive) = support(target)?;
    let max = v["max_tokens"].as_u64()?;
    if !(1..=limit).contains(&max)
        || ["temperature", "top_p", "top_k", "output_config"]
            .iter()
            .any(|k| v.get(k).is_some())
        || v.get("tool_choice")
            .is_some_and(|c| c != &json!({"type":"auto"}))
    {
        return None;
    }
    match t["type"].as_str()? {
        "enabled" if fields == 2 && (1024..max).contains(&t["budget_tokens"].as_u64()?) => (),
        "adaptive" if adaptive && fields == 1 => (),
        _ => return None,
    }
    out["additionalModelRequestFields"] = json!({"thinking":t});
    out["additionalModelResponseFieldPaths"] = json!(["/usage/output_tokens_details"]);
    Some(true)
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| s.len() <= MAX_TEXT)
}

fn signature(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        (1..=MAX_SIGNATURE).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
    })
}

// Preserve the exact string bytes. Cryptographic validation is the provider's
// responsibility; never synthesize a signature or promote bare text into one.
pub(super) fn history(b: &Value) -> Option<Value> {
    if b.as_object()?.len() != 3 {
        return None;
    }
    Some(json!({"reasoningContent":{"reasoningText":{
        "text":text(&b["thinking"])?,"signature":signature(&b["signature"])?
    }}}))
}

pub(super) fn append(v: &Value, content: &mut Vec<Value>) -> Option<()> {
    let r = &v["reasoningText"];
    if v.as_object()?.len() != 1
        || !r
            .as_object()?
            .keys()
            .all(|s| matches!(s.as_str(), "text" | "signature"))
    {
        return None;
    }
    let data = text(&r["text"])?;
    // Same unsigned output guard as _extract_thinking_content_blocks.
    if let Some(sig) = r.get("signature").filter(|s| *s != "") {
        content.push(json!({"type":"thinking","thinking":data,"signature":signature(sig)?}));
    }
    Some(())
}

#[derive(Default)]
struct Buffer {
    data: String,
    signature: Option<String>,
}

// Retain at most ONE leading block. Nothing leaves the buffer until the
// provider closes it and supplies a nonempty signature. An unsigned prefix
// is dropped, and later AWS block indices shift down by one on the SSE wire.
pub(super) struct Prefix {
    enabled: bool,
    buffer: Option<Buffer>,
    skipped: u64,
}

impl Prefix {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            buffer: None,
            skipped: 0,
        }
    }
    pub(super) fn index(&self, wire: u64) -> Option<u64> {
        wire.checked_sub(self.skipped)
    }

    pub(super) fn push(&mut self, start: bool, piece: &Value) -> Option<()> {
        if !self.enabled || (start && self.buffer.is_some()) || piece.as_object()?.len() != 1 {
            return None;
        }
        let buf = self.buffer.get_or_insert_with(Buffer::default);
        if buf.signature.is_some() {
            return None;
        }
        if let Some(part) = piece.get("text") {
            let part = text(part)?;
            if part.len() > MAX_TEXT - buf.data.len() {
                return None;
            }
            buf.data.push_str(part);
        } else {
            buf.signature = Some(signature(&piece["signature"])?.to_owned());
        }
        Some(())
    }

    pub(super) fn pending(&self) -> bool {
        self.buffer.is_some()
    }

    pub(super) fn finish(&mut self) -> Option<Vec<Value>> {
        let buf = self.buffer.take()?;
        self.enabled = false;
        let Some(sig) = buf.signature else {
            self.skipped = 1;
            return Some(Vec::new());
        };
        let mut out = vec![json!({"type":"content_block_start","index":0,
            "content_block":{"type":"thinking","thinking":""}})];
        if !buf.data.is_empty() {
            out.push(json!({"type":"content_block_delta","index":0,
                "delta":{"type":"thinking_delta","thinking":buf.data}}));
        }
        out.push(json!({"type":"content_block_delta","index":0,
            "delta":{"type":"signature_delta","signature":sig}}));
        out.push(json!({"type":"content_block_stop","index":0}));
        Some(out)
    }
}
