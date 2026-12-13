// Run the identical synthetic inputs against each trusted local rlib.
// Output: one ASCII digit per body, in deterministic traversal order.
use serde_json::{json, Value};
use std::io::{self, Write};

fn main() {
    let choices = [
        Value::Null,
        json!({"content":"plain"}),
        json!({"cache_control":{}, "content":[]}),
        json!({"content":[{"type":"text","text":"plain"}]}),
        json!({"content":[{"cache_control":null}]}),
        json!({"content":[false,{"cache_control":{"ttl":"1h"}}]}),
        json!({"content":[{"input":{"cache_control":{}}}]}),
        json!({"content":[{"cache_control":{}},{"cache_control":{"ttl":"5m"}}]}),
    ];
    let mut floors = Vec::with_capacity(16_384);
    for system in [false, true] {
        for tools in [false, true] {
            for mask in 0usize..4096 {
                let messages: Vec<Value> = (0..4)
                    .map(|i| choices[(mask >> (3 * i)) & 7].clone())
                    .collect();
                let mut body = json!({"messages":messages});
                if system {
                    body["system"] = json!([{"cache_control":{"ttl":"1h"}}]);
                }
                if tools {
                    body["tools"] = json!([{"name":"fixture","cache_control":{}}]);
                }
                let count = headroom_core::compute_frozen_count(&body);
                assert!(count <= 4);
                floors.push(b'0' + count as u8);
            }
        }
    }
    io::stdout().write_all(&floors).unwrap();
}
