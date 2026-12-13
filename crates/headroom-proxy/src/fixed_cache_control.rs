// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
//! Fixed-profile adaptation of v0.46.0 cache_control.rs and compression/anthropic.rs.
//! Emit at most one warning per field list, plus a single debug summary.
//! Never log marker values (even unknown TTL strings), IDs, headers or bodies.
use super::super::fixed_observability::level_for;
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
        Self {
            enabled,
            warn: level_for(level, CORE) >= 2,
            debug: level_for(level, PROXY) >= 4,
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
