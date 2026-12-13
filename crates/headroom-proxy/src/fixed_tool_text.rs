// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Fixed-origin, local tool output only. The native v0.46.0 (af9f752)
// live-zone log wire does not carry a key. Never publish that lossy
// representation without making an owner-restorable copy first.
#[cfg(any(target_os = "linux", test))]
#[path = "fixed_tool_text/rules.rs"]
mod rules;
#[cfg(any(target_os = "linux", test))]
#[path = "fixed_tool_text/slots.rs"]
mod slots;
#[cfg(target_os = "linux")]
#[path = "fixed_tool_text/archive.rs"]
mod storage;

#[cfg(any(target_os = "linux", test))]
use super::fixed_tables::slot;
use super::Lane;
use axum::body::Bytes;
#[cfg(any(target_os = "linux", test))]
use serde_json::Value;
use std::{io, path::PathBuf};

type Result<T> = io::Result<T>;

#[derive(Clone)]
pub(in crate::server::fixed_origin) struct Archive {
    #[cfg(target_os = "linux")]
    store: std::sync::Arc<tokio::sync::Mutex<storage::Store>>,
    #[cfg(target_os = "linux")]
    arms: rules::Arms,
}

impl Archive {
    pub(in crate::server::fixed_origin) fn create(path: PathBuf) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let disabled = std::env::var_os("HEADROOM_LIVE_ZONE_DISABLE_ARMS");
            let arms = rules::Arms::parse(
                &disabled
                    .map(|v| v.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            Ok(Self {
                store: std::sync::Arc::new(tokio::sync::Mutex::new(
                    storage::Store::create(path).map_err(|_| io::Error::other(
                        "cannot create private tool archive; use a fresh absolute directory under an owner-only directory",
                    ))?,
                )),
                arms,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "tool-text-046 requires Linux procfs",
            ))
        }
    }

    /// Call only after the ordinary metadata admission checks accepted a
    /// known model. Do not block a runtime thread or queue unbounded copies
    /// of large requests if the disk is slow. On contention, skip this edit.
    pub(in crate::server::fixed_origin) async fn apply(&self, lane: Lane, body: Bytes) -> Bytes {
        #[cfg(target_os = "linux")]
        if body.len() <= 196_608 {
            let Ok(mut store) = self.store.clone().try_lock_owned() else {
                return body;
            };
            let arms = self.arms;
            let source = body.clone();
            let attempt = tokio::task::spawn_blocking(move || {
                let change = plan(lane, &source, arms)?;
                store.save(&change.original, &change.preview).ok()?;
                Some(change.wire)
            });
            if let Ok(Some(wire)) = attempt.await {
                return wire;
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = lane;
        body
    }
}

#[cfg(any(target_os = "linux", test))]
struct Change {
    original: String,
    preview: String,
    wire: Bytes,
}

#[cfg(any(target_os = "linux", test))]
fn plan(lane: Lane, raw: &[u8], arms: rules::Arms) -> Option<Change> {
    // parse_provider_body rejects duplicate and serde-reserved keys.
    let mut body = super::super::super::parse_provider_body(raw)?;
    let field = slots::tool(lane, &mut body)?;
    let original = field.as_str()?;
    let preview = rules::preview(original, arms)?;
    // Edit the single JSON string, not the whole document. Verify the
    // resulting parse against the *intended slot* and require one literal
    // occurrence, so a duplicate in a prompt cannot be mistaken for it.
    let encoded = serde_json::to_string(original).ok()?;
    let (before, after) = std::str::from_utf8(raw).ok()?.split_once(&encoded)?;
    if after.contains(&encoded) {
        return None;
    }
    let replacement = serde_json::to_string(&preview).ok()?;
    if replacement.len() >= encoded.len() {
        return None;
    }
    let new_body = [before, &replacement, after].concat();
    let original = original.to_owned();
    *field = Value::String(preview.clone());
    if serde_json::from_str::<Value>(&new_body).ok()? != body {
        return None;
    }
    Some(Change {
        original,
        preview,
        wire: Bytes::from(new_body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_one_literal_tool_slot_changes_and_outer_bytes_are_preserved() {
        let text = "INFO repeated synthetic output\n".repeat(250);
        let encoded = serde_json::to_string(&text).unwrap();
        let raw = format!(
            r#"{{ "messages" : [{{"role":"tool","tool_call_id":"tool","content":{encoded}}}], "model":"gpt-4o" }}"#
        );
        let change = plan(Lane::Chat, raw.as_bytes(), rules::Arms::parse("")).unwrap();
        assert_eq!(change.original, text);
        assert_eq!(change.preview, "[251 lines omitted: 250 INFO]");
        assert_eq!(
            change.wire.as_ref(),
            raw.replace(&encoded, r#""[251 lines omitted: 250 INFO]""#)
                .as_bytes()
        );
        let duplicate = json!({"model":"gpt-4o","messages":[
            {"role":"user","content":text},{"role":"tool","tool_call_id":"t","content":text}
        ]});
        for invalid in [
            raw.replace("\"model\":", "\"model\":\"bad\",\"model\":"),
            raw.replace("INFO", r"\u0049NFO"),
            duplicate.to_string(),
        ] {
            assert!(plan(Lane::Chat, invalid.as_bytes(), rules::Arms::parse("")).is_none());
        }
    }
}
