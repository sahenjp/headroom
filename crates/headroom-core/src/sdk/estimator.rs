//! Local default estimator for the SDK call shapes, not the proxy policy.
//! The proxy deliberately rounds up and samples large blobs. These SDK
//! helpers instead use the v0.46.0 text rules, with a 2 MiB request limit.
//! Refuse unsupported blocks rather than silently pricing them as prose.
use super::TokenCounter;
use crate::tokens::{
    is_cjk_char, AUDIO_BLOCK_TOKENS, CHARS_PER_TOKEN, CHARS_PER_TOKEN_CJK, CHARS_PER_TOKEN_CODE,
    CHARS_PER_TOKEN_JSON, CODE_PATTERN, IMAGE_BLOCK_TOKENS, JSON_START_RE, MESSAGE_OVERHEAD,
    REPLY_OVERHEAD, UUID_RE,
};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

// Python's \s also includes the ASCII file/group/record/unit separators.
static SDK_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://[^\s\x1c-\x1f]+").expect("SDK URL pattern"));

const MAX_TEXT: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub struct SdkEstimator;

fn text_cost(text: &str) -> Option<usize> {
    if text.is_empty() {
        return Some(0);
    }
    if text.len() > MAX_TEXT {
        return None;
    }
    let length = text.chars().count();
    // The proxy additionally treats Hangul Jamo as dense; 0.46.0 does not.
    let dense = text
        .chars()
        .filter(|&c| is_cjk_char(c) && c >= '\u{3000}')
        .count();
    let ratio = if JSON_START_RE.is_match(text) && serde_json::from_str::<Value>(text).is_ok() {
        CHARS_PER_TOKEN_JSON
    } else if CODE_PATTERN.find_iter(text).count() as f64 > length as f64 / 500.0 {
        CHARS_PER_TOKEN_CODE
    } else {
        CHARS_PER_TOKEN
    };
    let units = (length - dense) as f64 / ratio + dense as f64 / CHARS_PER_TOKEN_CJK;
    let separators: usize = SDK_URL
        .find_iter(text)
        .map(|m| {
            m.as_str()
                .bytes()
                .filter(|b| matches!(b, b'/' | b'?' | b'&'))
                .count()
        })
        .sum();
    // int(x + 0.5) is deliberately not ceil(x).
    Some(((units + 0.5) as usize + separators + 2 * UUID_RE.find_iter(text).count()).max(1))
}

fn optional(field: Option<&Value>) -> Option<usize> {
    match field {
        None | Some(Value::Null) => Some(0),
        Some(Value::String(value)) => text_cost(value),
        _ => None,
    }
}

fn function(call: &Value) -> Option<usize> {
    let fields = call.as_object()?;
    Some(optional(fields.get("name"))? + optional(fields.get("arguments"))?)
}

// Python's json.dumps defaults to ASCII escaping and includes a space after
// each separator. Use only unambiguous JSON payloads; avoid float-format and
// oversized serialized-blob differences rather than returning a wrong count.
fn append_json(value: &Value, result: &mut String, depth: usize) -> Option<()> {
    use std::fmt::Write;
    if depth > 64 || result.len() > 50_000 {
        return None;
    }
    match value {
        Value::Array(values) => {
            result.push('[');
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    result.push_str(", ");
                }
                append_json(item, result, depth + 1)?;
            }
            result.push(']');
        }
        Value::Object(fields) => {
            result.push('{');
            for (index, (name, item)) in fields.iter().enumerate() {
                if index > 0 {
                    result.push_str(", ");
                }
                append_json(&Value::String(name.clone()), result, depth + 1)?;
                result.push_str(": ");
                append_json(item, result, depth + 1)?;
            }
            result.push('}');
        }
        Value::Number(n) if !n.is_u64() && !n.is_i64() => return None,
        _ => {
            for code in value.to_string().encode_utf16() {
                if code < 127 {
                    result.push(code as u8 as char);
                } else {
                    write!(result, "\\u{code:04x}").ok()?;
                }
                if result.len() > 50_000 {
                    return None;
                }
            }
        }
    }
    (result.len() <= 50_000).then_some(())
}

fn tool_use(part: &Value) -> Option<usize> {
    let fields = part.as_object()?;
    let mut input = String::new();
    if let Some(value) = fields.get("input") {
        append_json(value, &mut input, 0)?;
    } else {
        input.push_str("{}");
    }
    Some(optional(fields.get("name"))? + text_cost(&input)?)
}

fn body(part: &Value, depth: usize) -> Option<usize> {
    if depth > 64 {
        return None;
    }
    match part {
        Value::String(text) => text_cost(text),
        Value::Array(parts) => parts.iter().try_fold(0usize, |total, entry| {
            if entry.is_array() {
                return None;
            }
            total.checked_add(body(entry, depth + 1)?)
        }),
        Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
            Some("text") => optional(fields.get("text")),
            Some("image" | "image_url" | "input_image") => Some(IMAGE_BLOCK_TOKENS),
            Some("audio" | "input_audio") => Some(AUDIO_BLOCK_TOKENS),
            Some("tool_use") => tool_use(part),
            Some("tool_result") => result_content(fields.get("content"), depth),
            None if !fields.contains_key("type") => {
                if let Some(text) = fields.get("text") {
                    optional(Some(text))
                } else if let Some(tool) = fields.get("toolUse") {
                    tool_use(tool)
                } else {
                    let result = fields.get("toolResult")?.as_object()?;
                    result_content(result.get("content"), depth)
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn result_content(content: Option<&Value>, depth: usize) -> Option<usize> {
    match content {
        None => Some(0),
        Some(item @ (Value::Array(_) | Value::String(_))) => body(item, depth + 1),
        _ => None,
    }
}

impl TokenCounter for SdkEstimator {
    fn count_text(&self, text: &str) -> Option<usize> {
        text_cost(text)
    }

    fn count_message(&self, message: &Value) -> Option<usize> {
        let fields = message.as_object()?;
        let mut total = MESSAGE_OVERHEAD + optional(fields.get("role"))?;
        if let Some(content) = fields.get("content").filter(|v| !v.is_null()) {
            total += body(content, 0)?;
        }
        if let Some(calls) = fields.get("tool_calls").filter(|v| !v.is_null()) {
            for entry in calls.as_array()? {
                let call = entry.as_object()?;
                total += 4 + optional(call.get("id"))?;
                if let Some(func) = call.get("function").filter(|v| !v.is_null()) {
                    total += function(func)?;
                }
            }
        }
        if let Some(legacy) = fields.get("function_call").filter(|v| !v.is_null()) {
            if !legacy.as_object()?.is_empty() {
                total += 4 + function(legacy)?;
            }
        }
        let name = optional(fields.get("name"))?;
        Some(total + name + usize::from(name != 0))
    }

    fn count_messages(&self, messages: &[Value]) -> Option<usize> {
        messages.iter().try_fold(REPLY_OVERHEAD, |total, message| {
            total.checked_add(self.count_message(message)?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sdk_rounding_is_independent_of_proxy_defaults() {
        assert_eq!(SdkEstimator.count_text("abcde"), Some(1));
        assert_eq!(
            crate::tokens::EstimatingTokenCounter::new().count_text("abcde"),
            2
        );
        assert_eq!(SdkEstimator.count_text("こんにちは"), Some(3));
        assert_eq!(SdkEstimator.count_text("https://a.b/a/b?c&d"), Some(11));
        assert_eq!(SdkEstimator.count_text("https://a.b/a\x1d//"), Some(7));
        assert_eq!(SdkEstimator.count_text(""), Some(0));
    }

    #[test]
    fn named_tools_nested_images_and_unknown_shapes() {
        let message = json!({"role":"user","name":"x","content":[
            {"type":"tool_result","content":[{"type":"image"},{"type":"text","text":"abcde"}]}
        ]});
        assert_eq!(SdkEstimator.count_message(&message), Some(1608));
        assert_eq!(SdkEstimator.count_messages(&[message]), Some(1611));
        assert_eq!(
            SdkEstimator.count_message(&json!({"content":{"type":"document"}})),
            None
        );
        assert_eq!(
            SdkEstimator.count_message(&json!({"tool_calls":[{"function":{"arguments":{}}}]})),
            None
        );
    }
}
