// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors
// Adapted from tests/test_recursive_json.py at v0.46.0; see NOTICE.
// Local changes: the Rust API only minifies, never elides records.

use headroom_core::content::minify_embedded_json;
use serde_json::{json, Value};

fn estimate(s: &str) -> usize {
    (s.chars().count() / 4).max(1)
}

#[test]
fn embedded_and_later_record_arrays_preserve_surroundings() {
    let rows: Vec<_> = (0..6).map(|id| json!({"id":id,"ok":true})).collect();
    let pretty = serde_json::to_string_pretty(&rows).unwrap();
    let compact = serde_json::to_string(&rows).unwrap();
    let text = format!("Fetched rows from API:\n{pretty}\nDone (200 OK).");
    assert_eq!(
        minify_embedded_json(&text, estimate).unwrap(),
        format!("Fetched rows from API:\n{compact}\nDone (200 OK).")
    );
    let second: Vec<_> = (20..26)
        .map(|id| json!({"id":id,"message":format!("entry-{id}")}))
        .collect();
    let padded = serde_json::to_string_pretty(&second).unwrap();
    let dense = serde_json::to_string(&second).unwrap();
    let text = format!("Début 🚀\r\nfirst: {compact}\r\nsecond: {padded}\r\nFin.");
    assert_eq!(
        minify_embedded_json(&text, estimate).unwrap(),
        format!("Début 🚀\r\nfirst: {compact}\r\nsecond: {dense}\r\nFin.")
    );
}

#[test]
fn preserves_numeric_string_and_escape_spelling_in_nested_records() {
    let doc =
        r#"{ "rows": [ {"id": 1.20e+03, "name": " A \u00a0 B "}, {"id": -0, "name":"[\"x\"]"} ] }"#;
    let expected = r#"{"rows":[{"id":1.20e+03,"name":" A \u00a0 B "},{"id":-0,"name":"[\"x\"]"}]}"#;
    let text = format!("出力: {doc} 完了");
    let result = minify_embedded_json(&text, str::len).unwrap();
    assert_eq!(result, format!("出力: {expected} 完了"));
    assert_eq!(
        serde_json::from_str::<Value>(doc).unwrap(),
        serde_json::from_str::<Value>(expected).unwrap()
    );
}

#[test]
fn rejects_unverifiable_or_unprofitable_splices() {
    let rows = r#"[ {"row": 1}, {"row": 2} ]"#;
    for text in [
        format!(" \t{rows}\n"),
        format!("partial {{missing: {rows}}} done"),
        format!("unclosed [{rows}"),
        format!("first: {rows}; second: <<ccr:deadbeef,json,900>>"),
        r#"prefix [{"a":1, "a":2}, {"a":3}] suffix"#.into(),
        r#"prefix [{"a":1, "\u0061":2}, {"a":3}] suffix"#.into(),
        "nums: [1, 2, 3, 4, 5, 6, 7, 8] done".into(),
        "just prose, nothing structured here".into(),
    ] {
        assert!(minify_embedded_json(&text, str::len).is_none(), "{text}");
    }
    let text = format!("rows: {rows} done");
    assert!(minify_embedded_json(&text, |_| 1).is_none());
    // The span alone wins, but the enclosing block's token count ties.
    assert!(minify_embedded_json(&text, |s| if s.starts_with("rows:") {
        100
    } else {
        s.len()
    })
    .is_none());
}
