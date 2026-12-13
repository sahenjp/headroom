// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. Adapted from
// headroomlabs-ai/headroom af9f752, crates/headroom-core/src/cache_control.rs.
//! Provider-marked frozen-prefix boundaries. Never infer pending cache writes
//! from tools or system fields, or inspect text or nested tool arguments.
use serde_json::Value;

/// The first message that lies outside the explicit Anthropic cache prefix.
/// This is an index, not a count of markers. Even a malformed marker freezes
/// its block. Top-level system and tools are separate cache regions.
pub fn compute_frozen_count(parsed: &Value) -> usize {
    parsed
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().rposition(|message| {
                message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| blocks.iter().any(|b| b.get("cache_control").is_some()))
            })
        })
        .map_or(0, |last| last + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_marker_including_ill_formed_ones_freezes_the_whole_prefix() {
        let body = json!({"messages":[
            {"content":[{"cache_control":{"type":"ephemeral"}}]},
            {"content":"plain"},
            {"content":[null,{"cache_control":null}]},
            {"content":[{"input":{"cache_control":{}}}]},
        ]});
        assert_eq!(compute_frozen_count(&body), 3);
    }

    #[test]
    fn only_direct_message_blocks_advance_the_floor() {
        let body = json!({
            "cache_control":{},
            "tools":[{"name":"fixture","cache_control":{}}],
            "system":[{"text":"fixture","cache_control":{}}],
            "messages":[
                {"cache_control":{}, "content":"text"},
                {"content":{"cache_control":{}}},
                {"content":[{"content":[{"cache_control":{}}]}]},
            ],
        });
        assert_eq!(compute_frozen_count(&body), 0);
        assert_eq!(compute_frozen_count(&Value::Null), 0);
    }
}
