//! Replay the pinned v0.46.0 cross-language corpus. No network I/O here;
//! supply the upstream fixture as an argument (see README).
use headroom_core::compaction::{expand_compacted, verify::decodes_to};
use serde_json::Value;
use sha2::{Digest, Sha256};

fn main() {
    let path = std::env::args_os().nth(1).expect("path to cases.json");
    let bytes = std::fs::read(path).expect("read corpus");
    assert_eq!(
        hex::encode(Sha256::digest(&bytes)),
        "0605811eeb3e36438feb816002300158c1adbb4a723d6d9c7163d25230fc0ba7",
        "expected the unmodified v0.46.0 fixture"
    );
    let cases: Vec<Value> = serde_json::from_slice(&bytes).expect("decode corpus");
    assert_eq!(cases.len(), 193, "expected the pinned v0.46.0 corpus");
    let mut exact = 0;
    for case in &cases {
        let label = case["name"].as_str().unwrap();
        let wire = case["render"].as_str().unwrap();
        let actual = expand_compacted(wire).map(|v| Value::Array(v).to_string());
        assert_eq!(actual.as_deref(), case["expected"].as_str(), "{label}");
        if let Some(source) = case["input"].as_str() {
            let parsed: Value = serde_json::from_str(source).unwrap();
            if let Some(items) = parsed.as_array() {
                if case["lossless"].as_bool() == Some(true) {
                    assert!(decodes_to(wire, items), "lossless mismatch: {label}");
                    exact += 1;
                }
                if label.starts_with("legacy/") {
                    if let Some(decoded) = expand_compacted(wire) {
                        assert_eq!(decoded, *items, "legacy mismatch: {label}");
                    }
                }
            }
        }
    }
    println!(
        "Matched {} decoder cases ({exact} exact reversals)",
        cases.len()
    );
}
