//! Reversible subset of the v0.46.0 Vertex live-zone wire. This path is
//! exclusively for explicit, token-protected synthetic loopback fixtures.
//! Never route through PAYG metadata passes or store an original/marker.
use super::super::fixed_compression::reversible_table;
use axum::{body::Bytes, http::HeaderMap};
use headroom_core::compaction::verify::{decode, same_json};
use serde_json::Value;

fn only(v: &Value, allowed: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|map| map.keys().all(|k| allowed.contains(&k.as_str())))
}

fn ident(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        (1..=128).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    })
}

// One result, optionally preceded by its unambiguous call and a plain
// user prompt. Never infer a live floor for cache-marked/signed history.
fn result_slot(body: &mut Value, streaming: bool) -> Option<&mut Value> {
    if !only(
        body,
        &["anthropic_version", "messages", "max_tokens", "stream"],
    ) || body["anthropic_version"] != "vertex-2023-10-16"
        || body["max_tokens"].as_u64()? == 0
        || body
            .get("stream")
            .is_some_and(|s| s.as_bool() != Some(streaming))
    {
        return None;
    }
    let (result, history) = body["messages"].as_array_mut()?.split_last_mut()?;
    if result["role"] != "user" || !only(result, &["role", "content"]) {
        return None;
    }
    let [block] = result["content"].as_array_mut()?.as_mut_slice() else {
        return None;
    };
    if block["type"] != "tool_result" || !only(block, &["type", "tool_use_id", "content"]) {
        return None;
    }
    let id = ident(&block["tool_use_id"])?;
    if let Some((invocation, prefix)) = history.split_last() {
        if !matches!(prefix, [] | [_])
            || prefix.first().is_some_and(|prompt| {
                !only(prompt, &["role", "content"])
                    || prompt["role"] != "user"
                    || !prompt["content"].is_string()
            })
            || !only(invocation, &["role", "content"])
            || invocation["role"] != "assistant"
        {
            return None;
        }
        let [call] = invocation["content"].as_array()?.as_slice() else {
            return None;
        };
        if !only(call, &["type", "id", "name", "input"])
            || call["type"] != "tool_use"
            || call["id"] != id
            || ident(&call["name"])?
                .to_ascii_lowercase()
                .ends_with("headroom_retrieve")
            || !call["input"].as_object()?.is_empty()
        {
            return None;
        }
    }
    block.get_mut("content")
}

pub(super) fn rewrite(
    model: &str,
    verb: &str,
    headers: &HeaderMap,
    original: &[u8],
    mut envelope: Value,
) -> Option<Bytes> {
    if original.len() > 196_608
        || !matches!(
            model,
            "claude-3-5-sonnet@20240620" | "claude-3-5-sonnet@20241022"
        )
        || headers.keys().any(|k| {
            !matches!(
                k.as_str(),
                "host"
                    | "authorization"
                    | "content-type"
                    | "content-length"
                    | "accept"
                    | "accept-encoding"
                    | "user-agent"
                    | "x-request-id"
                    | "x-headroom-session-id"
            )
        })
    {
        return None;
    }
    let slot = result_slot(&mut envelope, verb == "streamRawPredict")?;
    let text = slot.as_str()?;
    let table = reversible_table(text)?;
    // Re-encoding after independent decoding must restore even the exact
    // compact tool string. Decline pretty or noncanonical representations.
    if serde_json::to_string(&decode(&table)?).ok()? != text {
        return None;
    }
    let encoded = serde_json::to_string(text).ok()?;
    let (prefix, suffix) = std::str::from_utf8(original).ok()?.split_once(&encoded)?;
    let replacement = serde_json::to_string(&table).ok()?;
    if suffix.contains(&encoded)
        || replacement.len() >= encoded.len()
        || prefix.contains(&replacement)
        || suffix.contains(&replacement)
    {
        return None;
    }
    // Raw splice preserves the version, history and every other byte.
    // Verify that exactly the selected field changed, even with escapes.
    let wire = [prefix, &replacement, suffix].concat();
    *slot = Value::String(table);
    let result = serde_json::from_str::<Value>(&wire).ok()?;
    same_json(&result, &envelope).then(|| Bytes::from(wire))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MODEL: &str = "claude-3-5-sonnet@20240620";

    fn fixture(label: &str) -> Value {
        let rows: Vec<_> = (0..50).map(|i| json!({"id":i, "tag":label})).collect();
        json!({
            "anthropic_version":"vertex-2023-10-16",
            "max_tokens":128,
            "messages":[
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"one","name":"lookup","input":{}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"one","content":serde_json::to_string(&rows).unwrap()}
                ]}
            ]
        })
    }

    fn apply(body: &Value, headers: &HeaderMap) -> Option<Bytes> {
        let raw = serde_json::to_vec_pretty(body).unwrap();
        rewrite(MODEL, "rawPredict", headers, &raw, body.clone())
    }

    #[test]
    fn distinct_outputs_recover_from_their_own_bytes_with_the_same_call_id() {
        let input = [fixture("first"), fixture("other")];
        let wire = input
            .each_ref()
            .map(|body| apply(body, &HeaderMap::new()).unwrap());
        assert_ne!(wire[0], wire[1]);
        for (source, compact) in input.iter().zip(wire).rev() {
            let mut edited: Value = serde_json::from_slice(&compact).unwrap();
            let field = result_slot(&mut edited, false).unwrap();
            let rows = decode(field.as_str().unwrap()).unwrap();
            *field = Value::String(serde_json::to_string(&rows).unwrap());
            assert!(same_json(&edited, source));
        }
    }

    #[test]
    fn no_unsafe_history_or_ambiguous_retrievals() {
        let base = fixture("value");
        for (pointer, replacement) in [
            ("/messages/0/content/0/name", json!("mcp_headroom_retrieve")),
            ("/messages/0/content/0/id", json!("other")),
            ("/messages/0/content/0/input", json!({"x":1})),
            ("/messages/0/role", json!("user")),
            ("/messages/1/content/0/type", json!("text")),
            ("/messages/1/content/0/tool_use_id", json!("invalid id")),
            ("/anthropic_version", json!("unknown")),
        ] {
            let mut edited = base.clone();
            *edited.pointer_mut(pointer).unwrap() = replacement;
            assert!(apply(&edited, &HeaderMap::new()).is_none(), "{pointer}");
        }
        for pointer in ["", "/messages/0", "/messages/1/content/0"] {
            let mut edited = base.clone();
            edited.pointer_mut(pointer).unwrap()["cache_control"] = json!({"type":"ephemeral"});
            assert!(apply(&edited, &HeaderMap::new()).is_none());
        }
    }

    #[test]
    fn protected_metadata_or_payloads_do_not_enter_the_codec() {
        for name in [
            "signature",
            "content-md5",
            "trailer",
            "cookie",
            "x-headroom-bypass",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(name, axum::http::HeaderValue::from_static("true"));
            assert!(apply(&fixture("row"), &headers).is_none());
        }
        assert!(apply(&fixture("<<ccr:opaque>>"), &HeaderMap::new()).is_none());
        let mut base = fixture("row");
        let field = result_slot(&mut base, false).unwrap();
        let rows: Value = serde_json::from_str(field.as_str().unwrap()).unwrap();
        *field = Value::String(serde_json::to_string_pretty(&rows).unwrap());
        assert!(apply(&base, &HeaderMap::new()).is_none());
    }
}
