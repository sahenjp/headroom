//! Narrow, explicitly selected v0.46.0 SmartCrusher wire contract.
//!
//! The short marker is a label, never a storage key. A listener-private
//! pending submission already binds caller, upstream, batch, model and row.
//! Verify both full wire images and the raw user text again before replying.
//! Even in the extended profile each text-array row has exactly one
//! generated marker and at most one native call per turn. Never search
//! across rows, batches or a shared store for a 48-bit alias.

mod sample;

use super::{contains_ccr_marker, key, only_candidate, text, Value, RETRIEVE};
use headroom_core::ccr::{ccr_hash, ccr_hash12, scalar_sentinel};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

// af9f752c headroom/ccr/tool_injection.py, create_ccr_tool_definition("google").
pub(super) const DESCRIPTION: &str = concat!(
    "Retrieve original uncompressed content that was compressed to save tokens. ",
    "Use this when you need more data than what's shown in compressed tool results."
);

pub(crate) struct Binding {
    original: [u8; 32],
    forwarded: [u8; 32],
    sources: HashMap<[u8; 32], Row>,
    extended: bool,
}

struct Row {
    source: [u8; 32],
    alias: Option<String>,
}

pub(super) struct Recovery {
    pub(super) alias: String,
    pub(super) compact: String,
    extended: bool,
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

// The pinned injector recognizes these client-owned retrieval names too
// (ccr/tool_calls.py). Never inject next to one or reinterpret a client call.
fn native_tools(tools: &Value) -> Option<()> {
    let mut kinds = HashSet::new();
    let mut names = HashSet::new();
    for tool in tools.as_array()? {
        let object = tool.as_object()?;
        let (kind, value) = object.iter().next()?;
        if object.len() != 1 || !kinds.insert(kind) {
            return None;
        }
        match kind.as_str() {
            "googleSearch" | "codeExecution" if value.as_object()?.is_empty() => (),
            "functionDeclarations" => {
                let declarations = value.as_array()?;
                if !(1..=64).contains(&declarations.len()) {
                    return None;
                }
                for decl in declarations {
                    let name = decl["name"].as_str()?;
                    if !(1..=64).contains(&name.len())
                        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        || name.as_bytes()[0].is_ascii_digit()
                        || name.to_ascii_lowercase().ends_with(RETRIEVE)
                        || !names.insert(name.to_ascii_lowercase())
                        || !decl
                            .as_object()?
                            .keys()
                            .all(|k| matches!(k.as_str(), "name" | "description" | "parameters"))
                        || decl.get("description").is_some_and(|v| !v.is_string())
                        || decl.get("parameters").is_some_and(|v| {
                            !matches!(v["type"].as_str(), Some("OBJECT" | "object"))
                        })
                    {
                        return None;
                    }
                }
            }
            _ => return None,
        }
    }
    Some(())
}

impl Binding {
    pub(crate) const TOOL_DESCRIPTION: &'static str = DESCRIPTION;

    // af9f752c handlers/batch.py forwards the row metadata, but only its
    // key enters the continuation context. The full original and sent
    // envelopes live in memory until resolution; do not admit arbitrary
    // strings, credentials, routing fields or nested data here. This is
    // a shape check only: key(), never an annotation, identifies a row.
    pub(crate) fn valid_annotations(metadata: &Value) -> bool {
        let Some(fields) = metadata.as_object() else {
            return false;
        };
        if fields.contains_key("label") && fields.contains_key("test_label") {
            return false;
        }
        fields.iter().all(|(name, value)| match name.as_str() {
            "key" => true, // validated separately for every submitted and returned row
            "label" | "test_label" => matches!(
                value.as_str(),
                Some("example" | "control" | "treatment" | "positive" | "neutral" | "negative")
            ),
            "split" => matches!(value.as_str(), Some("train" | "validation" | "test")),
            "fold" => matches!(value.as_u64(), Some(0..=9)),
            "synthetic" => value.is_boolean(),
            _ => false,
        })
    }

    fn user_text(request: &Value) -> Option<String> {
        if !request
            .as_object()?
            .keys()
            .all(|k| matches!(k.as_str(), "contents" | "tools" | "systemInstruction"))
        {
            return None;
        }
        if let Some(tools) = request.get("tools") {
            native_tools(tools)?;
        }
        let [turn] = request["contents"].as_array()?.as_slice() else {
            return None;
        };
        if turn.get("role").is_some_and(|v| v != "user")
            || !turn
                .as_object()?
                .keys()
                .all(|k| matches!(k.as_str(), "role" | "parts"))
            || turn["parts"].as_array()?.len() > 512
        {
            return None;
        }
        let source = text(turn)?;
        if source.trim().is_empty() || source.len() > 128 * 1024 || contains_ccr_marker(&source) {
            return None;
        }
        Some(source)
    }

    fn normalize_system(request: &mut Value) -> Option<()> {
        if let Some(system) = request.get_mut("systemInstruction") {
            let joined = text(system)?;
            if system.get("role").is_some_and(|v| v != "system")
                || !system
                    .as_object()?
                    .keys()
                    .all(|k| matches!(k.as_str(), "role" | "parts"))
                || joined.trim().is_empty()
                || joined.len() > 16 * 1024
                || contains_ccr_marker(&joined)
            {
                return None;
            }
            *system = json!({"parts":[{"text":joined}]});
        }
        Some(())
    }

    // The format profile never compresses, stores or authorizes retrieval.
    // Keep this separate from the eligibility checks on the array profiles.
    pub(crate) fn format_text(request: &Value) -> Option<Value> {
        let source = Self::user_text(request)?;
        if let Some(system) = request.get("systemInstruction") {
            if system["parts"].as_array()?.len() > 512 {
                return None;
            }
        }
        let mut normalized = request.clone();
        Self::normalize_system(&mut normalized)?;
        normalized["contents"] = json!([{"role":"user","parts":[{"text":source}]}]);
        Some(normalized)
    }

    // Mirrors the release's _gemini_contents_to_messages and inverse for
    // plain text only. Non-text parts (including signatures) never get
    // dropped. A short plain sibling may receive the default role only,
    // and is never authorized for retrieval.
    pub(crate) fn normalize(request: &mut Value) -> Option<bool> {
        let source = Self::user_text(request)?;
        if !source.trim_start().starts_with('[') {
            if source.len() > 256
                || request["contents"][0]["parts"].as_array()?.len() != 1
                || request.get("systemInstruction").is_some()
            {
                return None;
            }
            request["contents"][0]["role"] = json!("user");
            return Some(false);
        }
        Self::normalize_system(request)?;
        // The release's batch example omits role, which defaults to user.
        request["contents"][0]["role"] = json!("user");
        request["contents"][0]["parts"] = json!([{"text":source}]);
        Some(true)
    }

    pub(crate) fn single_user(request: &Value) -> bool {
        matches!(request["contents"].as_array().map(Vec::as_slice),
            Some([turn]) if turn.get("role").is_none_or(|r| r == "user"))
    }

    // Convert only a fully admitted legacy proposal, before any send. Never
    // recompress or synthesize a new retrieval target here: each array must
    // already carry the *full* marker for its own unmodified original. The
    // release joins text parts, but joining a multipart user input would
    // make new work eligible and requires the explicit extended profile.
    pub(crate) fn promote(input: &Value, proposal: &mut Value) -> Option<()> {
        let before = input["batch"]["input_config"]["requests"]["requests"].as_array()?;
        let after = proposal["batch"]["input_config"]["requests"]["requests"].as_array_mut()?;
        if before.len() != after.len() {
            return None;
        }
        for (original, row) in before.iter().zip(after) {
            if original["metadata"] != row["metadata"] {
                return None;
            }
            let request = original.get("request")?;
            let target = row.get_mut("request")?;
            let mut normalized = request.clone();
            if !Self::normalize(&mut normalized)? {
                if target != request {
                    return None;
                }
                *target = normalized;
                continue;
            }
            let [part] = request["contents"][0]["parts"].as_array()?.as_slice() else {
                return None;
            };
            let source = part["text"].as_str()?;
            let full = ccr_hash(source);
            let values: Vec<String> = serde_json::from_str(source).ok()?;
            let label = ccr_hash12(&serde_json::to_string(&values).ok()?);
            let prior = text(&target["contents"][0])?;
            let mut reduced: Vec<String> = serde_json::from_str(&prior).ok()?;
            let (marker, kept) = reduced.split_last_mut()?;
            let dropped = values.len().checked_sub(kept.len())?;
            if dropped == 0 || *marker != scalar_sentinel(dropped, &full, dropped) {
                return None;
            }
            *marker = scalar_sentinel(dropped, &label, dropped);
            normalized["contents"][0]["parts"][0]["text"] =
                json!(serde_json::to_string(&reduced).ok()?);
            // normalize() rejected any client-owned alias on the input.
            // Keep all effective sibling declarations and provider tools.
            let mut tools = target.get_mut("tools")?.take();
            let mut generated = tools
                .as_array_mut()?
                .iter_mut()
                .filter_map(|t| t.get_mut("functionDeclarations")?.as_array_mut())
                .flatten()
                .filter(|decl| decl["name"] == RETRIEVE);
            let retrieval = generated.next()?;
            if generated.next().is_some() {
                return None;
            }
            retrieval["description"] = json!(DESCRIPTION);
            normalized["tools"] = tools;
            *target = normalized;
        }
        Some(())
    }

    // Only modify which records an already approved target displays.
    // Recheck the old row proof before replacing the sample. Neither a
    // smaller sample nor a shorter marker may confer retrieval permission.
    pub(crate) fn resample(
        &self,
        input: &Value,
        proposal: &mut Value,
        mut check_envelope: impl FnMut(&Value) -> Option<()>,
    ) -> Option<()> {
        let before = input["batch"]["input_config"]["requests"]["requests"].as_array()?;
        let after = proposal["batch"]["input_config"]["requests"]["requests"].as_array_mut()?;
        if before.len() != after.len() {
            return None;
        }
        let counter = headroom_core::tokens::EstimatingTokenCounter::default();
        let mut changes = Vec::new();
        for (index, (original, row)) in before.iter().zip(after).enumerate() {
            let id = key(original)?;
            if key(row)? != id {
                return None;
            }
            if self.sources.get(&sha(id.as_bytes()))?.alias.is_none() {
                continue; // Untouched short sibling.
            }
            let source = text(&original["request"]["contents"][0])?;
            let Value::String(wire) = row.pointer_mut("/request/contents/0/parts/0/text")? else {
                return None;
            };
            let approved = self.recovery(id, &source, wire)?;
            // The reference may turn runs of identical lines into non-JSON
            // text without a retrieval tool. Preserve the submitted bytes
            // instead of advertising an unnecessary continuation.
            if headroom_core::pipeline::compact_lossless(&source, "text", false).is_some() {
                return None;
            }
            let items: Vec<String> = serde_json::from_str(&approved.compact).ok()?;
            let render = |kept: &[&str]| {
                let dropped = items.len().checked_sub(kept.len())?;
                let marker = scalar_sentinel(dropped, &approved.alias, dropped);
                let mut view = kept.to_vec();
                view.push(&marker);
                let candidate = serde_json::to_string(&view).ok()?;
                (candidate.len() < source.len()
                    && counter.count_text(&candidate) < counter.count_text(&source))
                .then_some(candidate)
            };
            let sample = sample::plan(&items)?;
            *wire = render(&sample.prior)?;
            if let Some(replacement) = sample.alternative.as_deref().and_then(render) {
                changes.push((index, replacement));
            }
        }

        if !changes.is_empty() {
            // A smaller release sample must never turn a rejected *batch*
            // into a retrieval-capable one. Preserve the admitted view when
            // the replacement would consume its savings or fail rebinding.
            check_envelope(proposal)?;
            let mut swap = |batch: &mut Value| {
                let rows = batch["batch"]["input_config"]["requests"]["requests"].as_array_mut()?;
                for (i, replacement) in &mut changes {
                    let Value::String(wire) = rows
                        .get_mut(*i)?
                        .pointer_mut("/request/contents/0/parts/0/text")?
                    else {
                        return None;
                    };
                    std::mem::swap(wire, replacement);
                }
                Some(())
            };
            swap(proposal)?;
            if check_envelope(proposal).is_none() {
                swap(proposal)?;
            }
        }
        Some(())
    }

    pub(crate) fn capture(
        input: &Value,
        original: &[u8],
        forwarded: &[u8],
        extended: bool,
    ) -> Option<Self> {
        let batch = input.get("batch")?;
        let rows = batch["input_config"]["requests"]["requests"].as_array()?;
        if input.as_object()?.len() != 1
            || !batch.as_object()?.keys().all(|k| {
                k == "input_config"
                    || (extended
                        && k == "display_name"
                        && batch[k].as_str().is_some_and(|s| {
                            !s.trim().is_empty()
                                && s.len() <= 256
                                && !s.chars().any(char::is_control)
                        }))
            })
            || (!extended && rows.len() != 1)
        {
            return None;
        }
        let mut sources = HashMap::new();
        let mut aliases = HashSet::new();
        let mut decoded = Vec::new();
        for row in rows {
            let request = row.get("request")?;
            if row.as_object()?.len() != 2
                || (!extended && row["metadata"].as_object()?.len() != 1)
                || (extended && !Self::valid_annotations(&row["metadata"]))
            {
                return None;
            }
            let [turn] = request["contents"].as_array()?.as_slice() else {
                return None;
            };
            if !extended
                && (!request
                    .as_object()?
                    .keys()
                    .all(|k| matches!(k.as_str(), "contents" | "tools"))
                    || request
                        .get("tools")
                        .is_some_and(|t| !t.as_array().is_some_and(Vec::is_empty))
                    || turn["parts"].as_array()?.len() != 1
                    || turn["role"] != "user"
                    || turn.as_object()?.len() != 2)
            {
                return None;
            }
            let source = text(turn)?;
            let alias = if extended && !source.trim_start().starts_with('[') {
                None
            } else {
                let values: Vec<String> = serde_json::from_str(&source).ok()?;
                let compact = serde_json::to_string(&values).ok()?;
                let label = ccr_hash12(&compact);
                if !aliases.insert(label.clone()) {
                    return None;
                }
                decoded.push(compact);
                Some(label)
            };
            let id = key(row)?;
            if extended && (id.trim() != id || id.chars().any(char::is_control)) {
                return None;
            }
            let row_digest = sha(id.as_bytes());
            if sources
                .insert(
                    row_digest,
                    Row {
                        source: sha(source.as_bytes()),
                        alias,
                    },
                )
                .is_some()
            {
                return None;
            }
        }
        // Check both JSON layers: a dropped item can hide a marker or
        // another row's short alias behind a unicode escape in the array.
        let submitted = serde_json::to_string(input).ok()?;
        let sent = std::str::from_utf8(forwarded).ok()?;
        if aliases.is_empty()
            || contains_ccr_marker(&submitted)
            || decoded.iter().any(|s| contains_ccr_marker(s))
            || aliases.iter().any(|label| {
                submitted.contains(label)
                    || decoded.iter().any(|s| s.contains(label))
                    || sent.matches(label).count() != 1
            })
        {
            return None;
        }
        Some(Self {
            original: sha(original),
            forwarded: sha(forwarded),
            sources,
            extended,
        })
    }

    pub(super) fn defaulted_user(&self, original: &Value, sent: &Value) -> bool {
        self.extended && original.get("role").is_none() && sent["role"] == "user"
    }

    pub(super) fn bound(&self, original: &[u8], forwarded: &[u8]) -> bool {
        self.original == sha(original) && self.forwarded == sha(forwarded)
    }

    // A crossed alias cannot authorize even a different valid row in this
    // poll. Complete structural and identity checks precede any paid turn.
    pub(super) fn permits(&self, rows: &[Value]) -> bool {
        rows.len() == self.sources.len()
            && rows.iter().all(|row| {
                let Some(source) = key(row).and_then(|k| self.sources.get(&sha(k.as_bytes())))
                else {
                    return false;
                };
                let Some(parts) = only_candidate(&row["response"]) else {
                    // A separate provider error is terminal for that row. A
                    // malformed or multi-candidate result is ambiguous.
                    return row.get("error").is_some() && row.get("response").is_none();
                };
                if !parts.iter().any(|p| p["functionCall"]["name"] == RETRIEVE) {
                    return true;
                }
                source
                    .alias
                    .as_ref()
                    .is_some_and(|label| accepts(parts, label, self.extended))
            })
    }

    pub(super) fn recovery(&self, id: &str, source: &str, wire: &str) -> Option<Recovery> {
        let row = self.sources.get(&sha(id.as_bytes()))?;
        if row.source != sha(source.as_bytes()) || contains_ccr_marker(source) {
            return None;
        }
        let values: Vec<String> = serde_json::from_str(source).ok()?;
        let compact = serde_json::to_string(&values).ok()?;
        let alias = ccr_hash12(&compact);
        let sent: Vec<String> = serde_json::from_str(wire).ok()?;
        let (marker, prefix) = sent.split_last()?;
        let dropped = values.len().checked_sub(prefix.len())?;
        if row.alias.as_ref()? != &alias
            || dropped == 0
            || *marker != scalar_sentinel(dropped, &alias, dropped)
            || wire.matches(&alias).count() != 1
            || prefix.iter().any(|s| contains_ccr_marker(s))
        {
            return None;
        }
        Some(Recovery {
            alias,
            compact,
            extended: self.extended,
        })
    }
}

fn accepts(parts: &[Value], label: &str, extended: bool) -> bool {
    let [part] = parts else { return false };
    let call = &part["functionCall"];
    part.as_object().is_some_and(|m| {
        m.keys().all(|k| {
            k == "functionCall"
                || (extended
                    && k == "thoughtSignature"
                    && part[k].as_str().is_some_and(|s| !s.is_empty()))
        })
    }) && call.as_object().is_some_and(|m| {
        m.keys().all(|k| {
            matches!(k.as_str(), "name" | "args")
                || (extended
                    && k == "id"
                    && call[k].as_str().is_some_and(|s| {
                        !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
                    }))
        })
    }) && call["name"] == RETRIEVE
        && call["args"].as_object().is_some_and(|m| m.len() == 1)
        && call["args"]["hash"].as_str() == Some(label)
}

impl Recovery {
    pub(super) fn accepts(&self, parts: &[Value]) -> bool {
        accepts(parts, &self.alias, self.extended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_shorter_sample_cannot_admit_a_rejected_batch_or_replace_an_invalid_one() {
        let rows: Vec<_> = (0..27)
            .map(|i| {
                format!(
                    "Every row {} repeats the same template and has a metric.",
                    i % 7
                )
            })
            .collect();
        let source = serde_json::to_string(&rows).unwrap();
        let label = ccr_hash12(&source);
        let envelope = |text: &str| {
            json!({"batch":{"input_config":{"requests":{"requests":[{
                "metadata":{"key":"target"},
                "request":{"contents":[{"role":"user","parts":[{"text":text}]}]}
            }]}}}})
        };
        let raw = envelope(&source);
        let render = |indices: &[usize]| {
            let dropped = rows.len() - indices.len();
            let mut chosen: Vec<_> = indices.iter().map(|&i| rows[i].clone()).collect();
            chosen.push(scalar_sentinel(dropped, &label, dropped));
            envelope(&serde_json::to_string(&chosen).unwrap())
        };
        let prior = render(&[0, 1, 4, 9, 13, 17, 19]);
        let release = render(&[0, 1, 3, 6, 11, 12]);
        let binding = Binding::capture(
            &raw,
            raw.to_string().as_bytes(),
            prior.to_string().as_bytes(),
            false,
        )
        .unwrap();
        let mut view = prior.clone();
        let mut calls = 0;
        let result = binding.resample(&raw, &mut view, |v| {
            calls += 1;
            (v == &release).then_some(())
        });
        assert!(result.is_none());
        assert_eq!(calls, 1);
        assert_eq!(view, prior);
        binding
            .resample(&raw, &mut view, |v| (v == &prior).then_some(()))
            .unwrap();
        assert_eq!(view, prior);
        binding.resample(&raw, &mut view, |_| Some(())).unwrap();
        assert_eq!(view, release);
    }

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
        let proof = Binding::capture(&raw, &input, wire.as_bytes(), false).unwrap();
        assert_eq!(
            proof.sources[&sha(b"target")].source,
            sha(source.as_bytes())
        );
        assert!(proof.recovery("other", source, &wire).is_none());
        assert!(proof.bound(&input, wire.as_bytes()));
        assert!(!proof.bound(&input, compact.as_bytes()));
        assert!(!proof.bound(compact.as_bytes(), wire.as_bytes()));
        let valid = proof.recovery("target", source, &wire).unwrap();
        assert_eq!(valid.alias, alias);
        assert_eq!(valid.compact, compact);
        // Exact alias collision by design: removing whitespace preserves the
        // compact string and short key, but must not authorize another source.
        assert!(proof.recovery("target", compact, &wire).is_none());
        for bad in [
            json!([sentinel, sentinel]),
            json!([alias, sentinel]),
            json!([sentinel, "alpha"]),
            json!(["alpha", scalar_sentinel(2, &alias, 1)]),
            json!(["alpha", scalar_sentinel(2, &format!("{alias}0"), 2)]),
        ] {
            assert!(proof.recovery("target", source, &bad.to_string()).is_none());
        }
        let call = json!({"functionCall":{"name":RETRIEVE,"args":{"hash":alias}}});
        assert!(valid.accepts(std::slice::from_ref(&call)));
        assert!(!valid.accepts(&[call.clone(), call]));
        assert!(!valid.accepts(&[json!({"functionCall":{"name":RETRIEVE,
            "args":{"hash":alias,"extra":"wrong"}}})]));
    }
}
