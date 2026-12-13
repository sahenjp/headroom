//! Narrow, explicitly selected v0.46.0 SmartCrusher wire contract.
//!
//! The short marker is a label, never a storage key. A listener-private
//! pending submission already binds caller, upstream, batch, model and row.
//! Verify both full wire images and the raw user text again before replying.
//! One string-array row, one generated marker and one native call per turn:
//! never search other turns, rows or a shared store for a 48-bit alias.

use super::{contains_ccr_marker, Value, RETRIEVE};
use headroom_core::ccr::{ccr_hash12, scalar_sentinel};
use sha2::{Digest, Sha256};

// af9f752c headroom/ccr/tool_injection.py, create_ccr_tool_definition("google").
pub(super) const DESCRIPTION: &str = concat!(
    "Retrieve original uncompressed content that was compressed to save tokens. ",
    "Use this when you need more data than what's shown in compressed tool results."
);

pub(crate) struct Binding {
    original: [u8; 32],
    forwarded: [u8; 32],
    source: [u8; 32],
}

pub(super) struct Recovery {
    pub(super) alias: String,
    pub(super) compact: String,
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

impl Binding {
    pub(crate) const TOOL_DESCRIPTION: &'static str = DESCRIPTION;

    pub(crate) fn capture(input: &Value, original: &[u8], forwarded: &[u8]) -> Option<Self> {
        let batch = input.get("batch")?;
        let [row] = batch["input_config"]["requests"]["requests"]
            .as_array()?
            .as_slice()
        else {
            return None;
        };
        let request = row.get("request")?;
        if input.as_object()?.len() != 1
            || batch.as_object()?.len() != 1
            || row.as_object()?.len() != 2
            || row["metadata"].as_object()?.len() != 1
            || !request
                .as_object()?
                .keys()
                .all(|k| matches!(k.as_str(), "contents" | "tools"))
            || request
                .get("tools")
                .is_some_and(|t| !t.as_array().is_some_and(Vec::is_empty))
        {
            return None;
        }
        let [turn] = request["contents"].as_array()?.as_slice() else {
            return None;
        };
        let [part] = turn["parts"].as_array()?.as_slice() else {
            return None;
        };
        if turn["role"] != "user" || turn.as_object()?.len() != 2 || part.as_object()?.len() != 1 {
            return None;
        }
        Some(Self {
            original: sha(original),
            forwarded: sha(forwarded),
            source: sha(part["text"].as_str()?.as_bytes()),
        })
    }

    pub(super) fn bound(&self, original: &[u8], forwarded: &[u8]) -> bool {
        self.original == sha(original) && self.forwarded == sha(forwarded)
    }

    pub(super) fn recovery(&self, source: &str, wire: &str) -> Option<Recovery> {
        if self.source != sha(source.as_bytes()) || contains_ccr_marker(source) {
            return None;
        }
        let values: Vec<String> = serde_json::from_str(source).ok()?;
        let compact = serde_json::to_string(&values).ok()?;
        let alias = ccr_hash12(&compact);
        let sent: Vec<String> = serde_json::from_str(wire).ok()?;
        let (marker, prefix) = sent.split_last()?;
        let dropped = values.len().checked_sub(prefix.len())?;
        if dropped == 0
            || *marker != scalar_sentinel(dropped, &alias, dropped)
            || wire.matches(&alias).count() != 1
            || prefix.iter().any(|s| contains_ccr_marker(s))
        {
            return None;
        }
        Some(Recovery { alias, compact })
    }
}

impl Recovery {
    pub(super) fn accepts(&self, parts: &[Value]) -> bool {
        let [part] = parts else { return false };
        let call = &part["functionCall"];
        part.as_object().is_some_and(|m| m.len() == 1)
            && call.as_object().is_some_and(|m| m.len() == 2)
            && call["name"] == RETRIEVE
            && call["args"].as_object().is_some_and(|m| m.len() == 1)
            && call["args"]["hash"].as_str() == Some(self.alias.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn full_digest_and_exactly_one_marker_are_required_even_for_the_same_compact_input() {
        let source = r#"[ "alpha", "beta", "gamma" ]"#;
        let compact = r#"["alpha","beta","gamma"]"#;
        let alias = ccr_hash12(compact);
        let sentinel = scalar_sentinel(2, &alias, 2);
        let raw = json!({"batch":{"input_config":{"requests":{"requests":[{
            "metadata":{"key":"target"},
            "request":{"contents":[{"role":"user","parts":[{"text":source}]}]}
        }]}}}});
        let input = serde_json::to_vec(&raw).unwrap();
        let wire = json!(["alpha", sentinel]).to_string();
        let proof = Binding::capture(&raw, &input, wire.as_bytes()).unwrap();
        assert_eq!(proof.source, sha(source.as_bytes()));
        assert!(proof.bound(&input, wire.as_bytes()));
        assert!(!proof.bound(&input, compact.as_bytes()));
        assert!(!proof.bound(compact.as_bytes(), wire.as_bytes()));
        let valid = proof.recovery(source, &wire).unwrap();
        assert_eq!(valid.alias, alias);
        assert_eq!(valid.compact, compact);
        // Exact alias collision by design: removing whitespace preserves the
        // compact string and short key, but must not authorize another source.
        assert!(proof.recovery(compact, &wire).is_none());
        for bad in [
            json!([sentinel, sentinel]),
            json!([alias, sentinel]),
            json!([sentinel, "alpha"]),
            json!(["alpha", scalar_sentinel(2, &alias, 1)]),
            json!(["alpha", scalar_sentinel(2, &format!("{alias}0"), 2)]),
        ] {
            assert!(proof.recovery(source, &bad.to_string()).is_none());
        }
        let call = json!({"functionCall":{"name":RETRIEVE,"args":{"hash":alias}}});
        assert!(valid.accepts(std::slice::from_ref(&call)));
        assert!(!valid.accepts(&[call.clone(), call]));
        assert!(!valid.accepts(&[json!({"functionCall":{"name":RETRIEVE,
            "args":{"hash":alias,"extra":"wrong"}}})]));
    }
}
