// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Narrow, local-only table path for the v0.46.0 (af9f752) live-zone wire.
// Not the general SmartCrusher. Never modify prompts, summarize, drop
// rows, attach a marker, look up a model, or retain a request.
use super::Lane;
use headroom_core::compaction::{encode_compacted, parses_faithfully, verify::decodes_to};
use headroom_core::tokens::EstimatingTokenCounter;
use serde_json::Value;

fn keys(v: &Value, allowed: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|obj| obj.keys().all(|k| allowed.contains(&k.as_str())))
}

fn id(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        (1..=128).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    })
}

// Restrict to a single trailing tool slot in a plain, known envelope.
// Unknown state, frozen cache controls or parallel calls are not guessed.
pub(super) fn slot(lane: Lane, v: &mut Value) -> Option<&mut Value> {
    if v["model"] != "gpt-4o"
        && !(lane == Lane::Anthropic && v["model"] == "claude-3-5-sonnet-20241022")
    {
        return None;
    }
    if v.get("prompt_cache_key").is_some_and(|k| !k.is_string()) {
        return None;
    }
    match lane {
        Lane::Chat => {
            if !keys(v, &["model", "messages", "n", "prompt_cache_key"])
                || v.get("n").is_some_and(|n| n.as_u64() != Some(1))
            {
                return None;
            }
            let (last, earlier) = v.get_mut("messages")?.as_array_mut()?.split_last_mut()?;
            if earlier.len() > 32
                || !earlier.iter().all(|s| {
                    keys(s, &["role", "content"])
                        && matches!(s["role"].as_str(), Some("user" | "assistant" | "system"))
                        && s["content"].is_string()
                })
                || !keys(last, &["role", "tool_call_id", "content"])
                || last["role"] != "tool"
                || !id(&last["tool_call_id"])
            {
                return None;
            }
            last.get_mut("content")
        }
        Lane::Responses => {
            if !keys(v, &["model", "input", "prompt_cache_key"]) {
                return None;
            }
            let [one] = v.get_mut("input")?.as_array_mut()?.as_mut_slice() else {
                return None;
            };
            if !keys(one, &["type", "call_id", "output"])
                || one["type"] != "function_call_output"
                || !id(&one["call_id"])
            {
                return None;
            }
            one.get_mut("output")
        }
        Lane::Anthropic => {
            if !keys(v, &["model", "max_tokens", "messages"]) || v["max_tokens"].as_u64()? == 0 {
                return None;
            }
            let [message] = v.get_mut("messages")?.as_array_mut()?.as_mut_slice() else {
                return None;
            };
            if !keys(message, &["role", "content"]) || message["role"] != "user" {
                return None;
            }
            let [one] = message.get_mut("content")?.as_array_mut()?.as_mut_slice() else {
                return None;
            };
            if !keys(one, &["type", "tool_use_id", "content"])
                || one["type"] != "tool_result"
                || !id(&one["tool_use_id"])
            {
                return None;
            }
            one.get_mut("content")
        }
    }
}

pub(in crate::server::fixed_origin) fn table(text: &str) -> Option<String> {
    if !(512..=131_072).contains(&text.len()) || !text.starts_with('[') || !parses_faithfully(text)
    {
        return None;
    }
    let rows: Vec<Value> = serde_json::from_str(text).ok()?;
    if !(2..=2048).contains(&rows.len()) {
        return None;
    }
    let first = rows.first()?.as_object()?;
    if !(1..=16).contains(&first.len())
        || first.keys().any(|k| {
            k.is_empty()
                || k.len() > 64
                || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return None;
    }
    for row in &rows {
        let map = row.as_object()?;
        if !map.keys().eq(first.keys())
            || !map.values().all(|v| {
                v.is_i64()
                    || v.as_str()
                        .is_some_and(|s| s.len() <= 4096 && !s.chars().any(char::is_control))
            })
        {
            return None;
        }
    }
    // Never collapse malformed/shadowed keys, numeric spellings or escapes.
    // Either normal form carries the same ordered records. Formatting itself
    // is not promised to survive in the table.
    if serde_json::to_string(&rows).ok()? != text
        && serde_json::to_string_pretty(&rows).ok()? != text
    {
        return None;
    }
    let render = encode_compacted(&rows)?;
    // The native interceptor *quotes* this table inside the tool string.
    let wire = serde_json::to_string(&render).ok()?;
    let tokens = EstimatingTokenCounter::new();
    (wire.len() < text.len()
        && decodes_to(&wire, &rows)
        && tokens.count_text(&wire) < tokens.count_text(text))
    .then_some(wire)
}

pub(super) fn apply(lane: Lane, body: &mut Value) -> bool {
    let Some(field) = slot(lane, body) else {
        return false;
    };
    let Some(out) = field.as_str().and_then(table) else {
        return false;
    };
    *field = Value::String(out);
    true
}

/// Handle an unmarked Anthropic tool pair after ordinary text turns.
/// Keep this separate from slot(): other profiles use that validator too.
/// The caller has already admitted the original, duplicate-free JSON body.
pub(super) fn paired_table(raw: &[u8], body: &Value) -> Option<Vec<u8>> {
    let messages = body.get("messages")?.as_array()?;
    let [prefix @ .., invocation, output] = messages.as_slice() else {
        return None;
    };
    if prefix.len() > 31
        || (!prefix.is_empty() && prefix.len().is_multiple_of(2))
        || !prefix.iter().enumerate().all(|(index, message)| {
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            keys(message, &["role", "content"])
                && message["role"] == role
                && message["content"].is_string()
        })
        || !keys(invocation, &["role", "content"])
        || invocation["role"] != "assistant"
    {
        return None;
    }
    let [call] = invocation.get("content")?.as_array()?.as_slice() else {
        return None;
    };
    if !keys(call, &["type", "id", "name", "input"])
        || call["type"] != "tool_use"
        || !id(&call["name"])
        || call["name"]
            .as_str()?
            .to_ascii_lowercase()
            .ends_with("headroom_retrieve")
        || !call["input"].is_object()
        || call["id"] != output["content"][0]["tool_use_id"]
    {
        return None;
    }

    // Validate the single result with the same envelope, id and marker
    // checks as the single-message path. Never normalize the original.
    let mut probe = body.clone();
    let last = messages.len() - 1;
    probe["messages"].as_array_mut()?.drain(..last);
    let text = slot(Lane::Anthropic, &mut probe)?.as_str()?;
    let encoded = serde_json::to_string(text).ok()?;
    let (start, end) = std::str::from_utf8(raw).ok()?.split_once(&encoded)?;
    if end.contains(&encoded) {
        return None;
    }
    let preview = table(text)?;
    let replacement = serde_json::to_string(&preview).ok()?;
    if replacement.len() >= encoded.len() {
        return None;
    }
    let wire = [start, &replacement, end].concat();
    // A literal elsewhere in the request must never be mistaken for the
    // result, including when the result uses alternate JSON escapes.
    let mut check: Value = serde_json::from_str(&wire).ok()?;
    let field = check.pointer_mut(&format!("/messages/{last}/content/0/content"))?;
    if field.as_str()? != preview.as_str() {
        return None;
    }
    *field = Value::String(text.to_owned());
    (check == *body).then(|| wire.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| json!({"id":i,"kind":"row","value":format!("repeat-{}",i%5),"status":"ok"}))
            .collect()
    }
    #[test]
    fn three_exact_slots_reverse_without_a_store() {
        let expected = rows(10);
        let text = serde_json::to_string(&expected).unwrap();
        assert!((512..2048).contains(&text.len()));
        let render = format!(
            "[10]{{id:int,kind:string,value:string,status:string}}\n{}",
            (0..10)
                .map(|i| format!("{i},row,repeat-{},ok\n", i % 5))
                .collect::<String>()
        );
        let wire = serde_json::to_string(&render).unwrap();
        assert!(decodes_to(&wire, &expected));
        for (lane, mut body) in [
            (
                Lane::Chat,
                json!({"model":"gpt-4o","n":1,"messages":[{"role":"user","content":text},{"role":"tool","tool_call_id":"id1","content":text}]}),
            ),
            (
                Lane::Responses,
                json!({"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"id1","output":text}]}),
            ),
            (
                Lane::Anthropic,
                json!({"model":"claude-3-5-sonnet-20241022","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"id1","content":text}]}],"max_tokens":256}),
            ),
        ] {
            let mut want = body.clone();
            *slot(lane, &mut want).unwrap() = Value::String(wire.clone());
            assert!(apply(lane, &mut body));
            assert_eq!(body, want);
            assert!(!apply(lane, &mut body));
            assert_eq!(body, want);
        }
    }
    #[test]
    fn invalid_nested_or_ambiguous_records_never_change() {
        let text = serde_json::to_string(&rows(100)).unwrap();
        let valid = serde_json::to_string_pretty(&rows(100)).unwrap();
        assert_eq!(table(&valid), table(&text));
        assert!(table(&valid).is_some());
        for input in [
            serde_json::to_string(&rows(2)).unwrap(),
            text.replace("\"id\":0", "\"id\":0,\"id\":5"),
            text.replace("\"id\":0", "\"id\":{}"),
            text.replace("\"id\":1,", "\"id\":1.0,"),
            text.replace("\"id\":0", "\"id\":true"),
            text.replace("\"id\":0", "\"id\":null"),
            text.replace("repeat-1", "<<ccr:missing,json,2048>>"),
            text.replace("repeat-1", "$serde_json::private::Number"),
            text.replace("repeat-1", "unsupported\\nescape"),
            text.replace("\"id\":1,", "\"other\":1,"),
            text.replace("repeat-1", "repe\\u0061t-1"),
            serde_json::to_string(&rows(2049)).unwrap(),
            format!("notes\n{text}"),
            format!("{text}{text}"),
        ] {
            assert!(table(&input).is_none());
        }
    }
    #[test]
    fn prompts_parallel_frozen_and_unrecognized_state_are_not_edited() {
        let text = serde_json::to_string(&rows(100)).unwrap();
        for (lane, mut body) in [
            (
                Lane::Chat,
                json!({"model":"gpt-4o","messages":[{"role":"user","content":text}]}),
            ),
            (
                Lane::Chat,
                json!({"model":"gpt-4o","n":2,"messages":[{"role":"tool","tool_call_id":"abc","content":text}]}),
            ),
            (
                Lane::Chat,
                json!({"model":"gpt-4o","tools":[],"messages":[{"role":"tool","tool_call_id":"abc","content":text}]}),
            ),
            (
                Lane::Chat,
                json!({"model":"unknown","messages":[{"role":"tool","tool_call_id":"abc","content":text}]}),
            ),
            (
                Lane::Chat,
                json!({"model":"gpt-4o","messages":[{"role":"tool","tool_call_id":"a","content":text},{"role":"tool","tool_call_id":"b","content":text}]}),
            ),
            (
                Lane::Responses,
                json!({"model":"gpt-4o","input":[{"type":"message","call_id":"abc","output":text}]}),
            ),
            (
                Lane::Responses,
                json!({"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"abc","output":text}],"previous_response_id":"abc"}),
            ),
            (
                Lane::Anthropic,
                json!({"model":"gpt-4o","max_tokens":512,"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"abc","content":text,"cache_control":{"type":"ephemeral"}}]}]}),
            ),
        ] {
            let original = body.clone();
            assert!(!apply(lane, &mut body));
            assert_eq!(body, original);
        }
    }
}
