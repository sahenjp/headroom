//! Preserve uneditable siblings on the legacy multipart wire. The native
//! profile already splices only whole string outputs and never edits arrays.
use serde_json::{value::RawValue, Value};
use std::collections::HashMap;

type Fields<'a> = HashMap<String, &'a RawValue>;

fn text_slot(part: &Value) -> bool {
    matches!(part["type"].as_str(), Some("input_text" | "output_text")) && part["text"].is_string()
}

pub(crate) fn has_opaque_parts(payload: &Value) -> bool {
    payload["input"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["output"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|v| !text_slot(v)))
        })
    })
}

/// Called only after the normal frame, producer, status and slot checks.
/// A Value round trip would change escapes, exponents, spacing and object
/// order in opaque parts. For mixed results splice the approved strings at
/// their borrowed token positions and verify the entire parsed result.
pub(crate) fn encode_legacy(raw: &[u8], expected: &Value, wrapped: bool) -> Option<String> {
    let payload = if wrapped {
        &expected["response"]
    } else {
        expected
    };
    if !has_opaque_parts(payload) {
        return serde_json::to_string(expected).ok();
    }
    let source = std::str::from_utf8(raw).ok()?;
    let mut fields: Fields<'_> = serde_json::from_str(source).ok()?;
    if wrapped {
        fields = serde_json::from_str(fields.get("response")?.get()).ok()?;
    }
    let before: Vec<&RawValue> = serde_json::from_str(fields.get("input")?.get()).ok()?;
    let after = payload.get("input")?.as_array()?;
    if before.len() != after.len() {
        return None;
    }
    let mut cursor = 0;
    let mut result = String::new();
    let mut splice = |token: &RawValue, replacement: &str| -> Option<()> {
        let old = token.get();
        if serde_json::from_str::<String>(old).ok()? != replacement {
            let start = (old.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
            result.push_str(source.get(cursor..start)?);
            result.push_str(&serde_json::to_string(replacement).ok()?);
            cursor = start.checked_add(old.len())?;
        }
        Some(())
    };
    for (item, updated) in before.into_iter().zip(after) {
        if !matches!(
            updated["type"].as_str(),
            Some(
                "function_call_output"
                    | "custom_tool_call_output"
                    | "local_shell_call_output"
                    | "apply_patch_call_output"
            )
        ) {
            continue;
        }
        let Some(value) = updated.get("output") else {
            continue;
        };
        let fields: Fields<'_> = serde_json::from_str(item.get()).ok()?;
        let output = *fields.get("output")?;
        match value {
            Value::String(s) => splice(output, s)?,
            Value::Array(parts) => {
                let original: Vec<&RawValue> = serde_json::from_str(output.get()).ok()?;
                if original.len() != parts.len() {
                    return None;
                }
                for (part, new) in original.into_iter().zip(parts) {
                    if text_slot(new) {
                        let fields: Fields<'_> = serde_json::from_str(part.get()).ok()?;
                        splice(fields.get("text")?, new["text"].as_str()?)?;
                    }
                }
            }
            _ => {}
        }
    }
    if cursor == 0 {
        return None;
    }
    result.push_str(source.get(cursor..)?);
    (result.len() < source.len() && serde_json::from_str::<Value>(&result).ok()? == *expected)
        .then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mixed_splices_only_the_borrowed_text_slot() {
        let raw = br#"{ "type":"response.create","response": {
          "instructions":"identical original",
          "input":[ {"type":"function_call_output","output":[
            "identical original", null, 3.010e+2, true, "\u0061",
            {"type":"refusal","text":"identical original"},
            {"type":"input_text", "text" : "identical original", "untouched": "\u3042"}
          ]} ] }}"#;
        let mut next: Value = serde_json::from_slice(raw).unwrap();
        next["response"]["input"][0]["output"][6]["text"] = json!("short");
        assert_eq!(
            encode_legacy(raw, &next, true).unwrap(),
            std::str::from_utf8(raw)
                .unwrap()
                .replace(r#""text" : "identical original""#, r#""text" : "short""#)
        );
        // An unrelated edit cannot hitch a ride alongside the approved one.
        next["response"]["input"][0]["output"][0] = json!("short");
        assert!(encode_legacy(raw, &next, true).is_none());
    }
}
