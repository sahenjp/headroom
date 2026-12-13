// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
//! Fixed-profile adaptation of v0.46.0 cache_control.rs and compression/anthropic.rs.
//! At most one warning per region, one debug summary and one empty-list decision.
//! Never log marker values (even unknown TTL strings), IDs, headers or bodies.
use super::super::fixed_observability::event_level;
use serde_json::{json, Value};

const CORE: &str = "headroom_core::cache_control";
const PROXY: &str = "headroom_proxy::compression::anthropic";

#[derive(Clone, Copy)]
pub(super) struct Frozen {
    enabled: bool,
    warn: bool,
    debug: bool,
}

impl Frozen {
    pub(super) fn new(enabled: bool, level: &str) -> Self {
        let fields: &[&str] = if enabled {
            &["message", "cache_control_auto_frozen", "frozen_count"]
        } else {
            &["message", "cache_control_auto_frozen"]
        };
        Self {
            enabled,
            warn: event_level(level, CORE, &["message", "field", "rule"]) >= 2,
            debug: event_level(level, PROXY, fields) >= 4,
        }
    }

    fn resolve(self, body: &Value) -> usize {
        if !self.enabled {
            if self.debug {
                eprintln!(
                    "{}",
                    json!({"level":"DEBUG","target":PROXY,"fields":{
                        "message":"cache_control auto-derivation disabled; floor=0",
                        "cache_control_auto_frozen":"disabled"}})
                );
            }
            return 0;
        }
        let count = headroom_core::compute_frozen_count(body);
        if self.warn {
            for (field, invalid) in ordering(body) {
                if invalid {
                    eprintln!(
                        "{}",
                        json!({"level":"WARN","target":CORE,"fields":{
                            "message":"cache_control TTL ordering violation: 1h marker appears after 5m marker; cache eviction may be suboptimal but request is forwarded",
                            "field":field, "rule":"anthropic_prompt_caching_guide_2_19"}})
                    );
                }
            }
        }
        if self.debug {
            eprintln!(
                "{}",
                json!({"level":"DEBUG","target":PROXY,"fields":{
                    "message":"cache_control auto-derivation result",
                    "cache_control_auto_frozen":"enabled","frozen_count":count}})
            );
        }
        count
    }

    // The two opt-in local profiles can only rewrite the final tool result.
    // Zero disables this extra floor, not their independent shape guards.
    pub(super) fn freezes_tail(self, body: &Value) -> bool {
        let count = self.resolve(body);
        count > 0
            && body["messages"]
                .as_array()
                .is_some_and(|v| count == v.len())
    }
}

/// No-op subset of the upstream live_zone_anthropic decision event.
/// Use the real local mode rather than claiming the entire dispatcher.
#[derive(Clone, Copy)]
pub(super) enum EmptyDecision {
    Off,
    Tables,
    Archived,
}

const DISPATCH: &str = "headroom_proxy::compression::live_zone_anthropic";

impl EmptyDecision {
    pub(super) fn selected(self, filter: &str) -> Option<Self> {
        let common = [
            "message",
            "path",
            "method",
            "compression_mode",
            "decision",
            "reason",
            "body_bytes",
        ];
        let active = [
            "message",
            "path",
            "method",
            "compression_mode",
            "decision",
            "reason",
            "body_bytes",
            "frozen_message_count",
            "messages_total",
            "latest_user_message_index",
            "live_zone_blocks",
            "live_zone_blocks_excluded",
        ];
        let fields: &[&str] = if matches!(self, Self::Off) {
            &common
        } else {
            &active
        };
        (event_level(filter, DISPATCH, fields) >= 3).then_some(self)
    }

    pub(super) fn report(self, body: &Value, bytes: usize) {
        let Some((count, latest)) = empty_lists(body) else {
            return;
        };
        let fields = match self {
            Self::Off => json!({
                "message":"anthropic compression decision", "path":"/v1/messages","method":"POST",
                "compression_mode":"off","decision":"passthrough","reason":"mode_off","body_bytes":bytes
            }),
            Self::Tables | Self::Archived => json!({
                "message":"anthropic live-zone dispatch","path":"/v1/messages","method":"POST",
                "compression_mode":if matches!(self, Self::Tables) { "tables-046" } else { "tool-text-046" },
                "decision":"no_change","reason":"no_block_compressed","body_bytes":bytes,
                "frozen_message_count":0,"messages_total":count,"latest_user_message_index":format!("{latest:?}"),
                "live_zone_blocks":0,"live_zone_blocks_excluded":0
            }),
        };
        eprintln!(
            "{}",
            json!({"level":"INFO","target":DISPATCH,"fields":fields})
        );
    }
}

// Restrict decisions to a verified no-op shape. A missing or ill-typed
// array is not an empty array, nor is a list containing an unknown block.
// Do not report a byte count before a model-suffix rewrite.
fn empty_lists(body: &Value) -> Option<(usize, Option<usize>)> {
    let model = body.get("model")?.as_str()?;
    if model.trim().is_empty()
        || model.ends_with("[1m]")
        || body.get("max_tokens")?.as_u64()? == 0
        || !body
            .as_object()?
            .iter()
            .all(|(name, value)| match name.as_str() {
                "model" | "max_tokens" | "messages" => true,
                "system" | "tools" => value.as_array().is_some_and(Vec::is_empty),
                "stream" => value.is_boolean(),
                _ => false,
            })
    {
        return None;
    }
    let messages = body.get("messages")?.as_array()?;
    let mut latest = None;
    for (i, message) in messages.iter().enumerate() {
        if message.as_object()?.len() != 2 || !message.get("content")?.as_array()?.is_empty() {
            return None;
        }
        match message.get("role")?.as_str()? {
            "user" => latest = Some(i),
            "assistant" => (),
            _ => return None,
        }
    }
    Some((messages.len(), latest))
}

fn blocks(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn violates<'a>(items: impl Iterator<Item = &'a Value>) -> bool {
    let mut short = false;
    for marker in items.filter_map(|block| block.get("cache_control")) {
        match marker.get("ttl").and_then(Value::as_str) {
            None | Some("5m") => short = true,
            Some("1h") if short => return true,
            _ => {}
        }
    }
    false
}

fn ordering(body: &Value) -> [(&'static str, bool); 3] {
    let messages = blocks(&body["messages"]).flat_map(|m| blocks(&m["content"]));
    [
        ("messages", violates(messages)),
        ("system", violates(blocks(&body["system"]))),
        ("tools", violates(blocks(&body["tools"]))),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_follow_the_actual_policy_and_decision_fields() {
        assert!(Frozen::new(true, "[{frozen_count}]=debug").debug);
        assert!(!Frozen::new(false, "[{frozen_count}]=debug").debug);
        assert!(Frozen::new(false, "[{cache_control_auto_frozen}]=debug").debug);
        assert!(Frozen::new(true, "[{rule}]=warn").warn);
        assert!(!Frozen::new(true, "[{rule}]=warn").debug);
        let policy = "[{messages_total}]=info";
        assert!(EmptyDecision::Off.selected(policy).is_none());
        assert!(EmptyDecision::Tables.selected(policy).is_some());
        assert!(EmptyDecision::Archived.selected(policy).is_some());
    }

    #[test]
    fn only_valid_empty_arrays_qualify_for_a_no_op_decision() {
        let base = json!({"model":"fixture","max_tokens":1,"messages":[]});
        assert_eq!(empty_lists(&base), Some((0, None)));
        let mut body = base.clone();
        body["messages"] = json!([{"role":"user","content":[]},{"role":"assistant","content":[]}]);
        assert_eq!(empty_lists(&body), Some((2, Some(0))));
        for value in [json!(null), json!(""), json!([]), json!({})] {
            assert_eq!(empty_lists(&value), None);
        }
        for (name, value) in [
            ("model", json!("fixture[1m]")),
            ("max_tokens", json!(0)),
            ("stream", json!("false")),
            ("tools", json!([{}])),
            ("system", json!(null)),
            ("extra", json!([])),
            (
                "messages",
                json!([{"role":"user","content":"","id":"not-empty"}]),
            ),
            ("messages", json!([{"role":"assistant","content":[null]}])),
            ("messages", json!([{"role":"other","content":[]}])),
            ("messages", json!([{"role":"user","content":[],"extra":0}])),
        ] {
            let mut invalid = base.clone();
            invalid[name] = value;
            assert_eq!(empty_lists(&invalid), None);
        }
    }

    #[test]
    fn distinct_regions_and_default_ttls() {
        let body = json!({
            "system": [{"cache_control":{"ttl":"unknown"}},{"cache_control":{"ttl":"1h"}}],
            "tools": [{"cache_control":{"ttl":false}},{"cache_control":{"ttl":"1h"}}],
            "messages": [
                {"content":[{"cache_control":null}]},
                {"content":"plain"},
                {"content":[{"cache_control":{"ttl":"1h"}},{"cache_control":{"ttl":"1h"}}]}
            ]
        });
        assert_eq!(
            ordering(&body),
            [("messages", true), ("system", false), ("tools", true)]
        );
        let ordered = json!({
            "messages":[{"content":[{"cache_control":{"ttl":"5m"}}]}],
            "system":[{"cache_control":{"ttl":"1h"}}],
            "tools":[{"cache_control":{"ttl":"1h"}},{"cache_control":{}}]
        });
        assert!(ordering(&ordered).iter().all(|(_, violated)| !violated));
    }

    #[test]
    fn floor_is_exclusive_and_gate_does_not_change_the_request() {
        let active = Frozen::new(true, "off");
        let disabled = Frozen::new(false, "off");
        let mut body =
            json!({"messages":[{"content":"prefix"},{"content":[{"cache_control":false}]}]});
        assert!(active.freezes_tail(&body));
        assert!(!disabled.freezes_tail(&body));
        body["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"content":"live"}));
        assert_eq!(active.resolve(&body), 2);
        assert_eq!(disabled.resolve(&body), 0);
        assert!(!active.freezes_tail(&body));
        assert!(!active.freezes_tail(&json!({"messages":[]})));
    }
}
