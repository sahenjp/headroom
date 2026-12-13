//! Accept matched tool invocation/result pairs as well as the single
//! outputs used by tables-046. Do not change the table profile or assume
//! unmatched names, parallel IDs, retrievals or cache boundaries.
use super::{slot, Lane, Value};

fn only(v: &Value, fields: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|obj| obj.keys().all(|k| fields.contains(&k.as_str())))
}

fn named(call: &Value) -> bool {
    call["name"].as_str().is_some_and(|name| {
        (1..=128).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            && !name.to_ascii_lowercase().ends_with("headroom_retrieve")
    })
}

fn function(call: &Value) -> bool {
    named(call)
        && call["arguments"].as_str().is_some_and(|raw| {
            raw.len() <= 8192
                && super::super::super::super::parse_provider_body(raw.as_bytes())
                    .is_some_and(|value| value.is_object())
        })
}

fn chat(messages: &mut Vec<Value>) -> Option<()> {
    let (output, earlier) = messages.split_last()?;
    let Some(invocation) = earlier.last().filter(|v| v.get("tool_calls").is_some()) else {
        return Some(());
    };
    let [call] = invocation["tool_calls"].as_array()?.as_slice() else {
        return None;
    };
    if !only(invocation, &["role", "content", "tool_calls"])
        || invocation["role"] != "assistant"
        || !invocation["content"].is_null()
        || !only(call, &["id", "type", "function"])
        || call["type"] != "function"
        || call["id"] != output["tool_call_id"]
        || !only(&call["function"], &["name", "arguments"])
        || !function(&call["function"])
    {
        return None;
    }
    messages.remove(messages.len() - 2);
    Some(())
}

fn anthropic(messages: &mut Vec<Value>) -> Option<()> {
    let (output, earlier) = messages.split_last()?;
    if earlier.is_empty() {
        return Some(());
    }
    let (invocation, prefix) = earlier.split_last()?;
    if !prefix.is_empty()
        && !(prefix.len() == 1
            && only(&prefix[0], &["role", "content"])
            && prefix[0]["role"] == "user"
            && prefix[0]["content"].is_string())
    {
        return None;
    }
    let [call] = invocation["content"].as_array()?.as_slice() else {
        return None;
    };
    if !only(invocation, &["role", "content"])
        || invocation["role"] != "assistant"
        || !only(call, &["id", "type", "name", "input"])
        || call["type"] != "tool_use"
        || call["id"] != output["content"][0]["tool_use_id"]
        || !call["input"].is_object()
        || !named(call)
    {
        return None;
    }
    messages.drain(..messages.len() - 1);
    Some(())
}

fn responses(items: &mut Vec<Value>) -> Option<()> {
    let (output, earlier) = items.split_last()?;
    match earlier {
        [] if matches!(
            output["type"].as_str(),
            Some("local_shell_call_output" | "apply_patch_call_output")
        ) =>
        {
            items[0]["type"] = Value::String("function_call_output".to_owned());
        }
        [] => {}
        [call]
            if only(call, &["type", "call_id", "name", "arguments"])
                && call["type"] == "function_call"
                && output["type"] == "function_call_output"
                && call["call_id"] == output["call_id"]
                && function(call) =>
        {
            items.remove(0);
        }
        _ => return None,
    }
    Some(())
}

pub(super) fn tool<'a>(lane: Lane, body: &'a mut Value) -> Option<&'a mut Value> {
    // Normalize only a private validation copy; the actual invocation is
    // never re-serialized or archived. Require the same single literal
    // output and all envelope/id/model checks as the basic table shape.
    let mut probe = body.clone();
    let field = match lane {
        Lane::Chat => {
            chat(probe.get_mut("messages")?.as_array_mut()?)?;
            body.get_mut("messages")?
                .as_array_mut()?
                .last_mut()?
                .get_mut("content")?
        }
        Lane::Anthropic => {
            anthropic(probe.get_mut("messages")?.as_array_mut()?)?;
            body.get_mut("messages")?
                .as_array_mut()?
                .last_mut()?
                .get_mut("content")?
                .as_array_mut()?
                .first_mut()?
                .get_mut("content")?
        }
        Lane::Responses => {
            responses(probe.get_mut("input")?.as_array_mut()?)?;
            body.get_mut("input")?
                .as_array_mut()?
                .last_mut()?
                .get_mut("output")?
        }
    };
    let expected = slot(lane, &mut probe)?.as_str()?;
    (field.as_str()? == expected).then_some(field)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_for_validation_only_never_mutates_an_invocation() {
        for (lane, mut body, pointer) in [
            (
                Lane::Chat,
                json!({"model":"gpt-4o","messages":[
                    {"role":"assistant","tool_calls":[{"id":"a","type":"function",
                        "function":{"name":"run","arguments":"{}"}}]},
                    {"role":"tool","tool_call_id":"a","content":"original"}
                ]}),
                "/messages/1/content",
            ),
            (
                Lane::Anthropic,
                json!({"model":"claude-3-5-sonnet-20241022","max_tokens":2,"messages":[
                    {"role":"assistant","content":[{"type":"tool_use","id":"a","name":"run","input":{}}]},
                    {"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"original"}]}
                ]}),
                "/messages/1/content/0/content",
            ),
            (
                Lane::Responses,
                json!({"model":"gpt-4o","input":[
                    {"type":"function_call","call_id":"a","name":"run","arguments":"{}"},
                    {"type":"function_call_output","call_id":"a","output":"original"}
                ]}),
                "/input/1/output",
            ),
        ] {
            let mut expected = body.clone();
            *expected.pointer_mut(pointer).unwrap() = json!("preview");
            let field = tool(lane, &mut body).unwrap();
            assert_eq!(*field, "original");
            *field = json!("preview");
            assert_eq!(body, expected);
        }
    }

    #[test]
    fn unknown_or_unpaired_response_slots_remain_pristine() {
        for kind in ["apply_patch_call_output", "local_shell_call_output"] {
            let body = json!({"model":"gpt-4o","input":[
                {"type":kind,"call_id":"id","output":"original"}
            ]});
            let mut valid = body.clone();
            assert_eq!(
                tool(Lane::Responses, &mut valid).unwrap().as_str(),
                Some("original")
            );
            assert_eq!(valid, body);
            for (name, value) in [
                ("status", json!("completed")),
                ("call_id", json!("")),
                ("output", json!(["not text"])),
                ("type", json!("unknown_call_output")),
            ] {
                let mut invalid = body.clone();
                invalid["input"][0][name] = value;
                let expected = invalid.clone();
                assert!(tool(Lane::Responses, &mut invalid).is_none());
                assert_eq!(invalid, expected);
            }
        }
    }
}
