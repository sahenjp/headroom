//! Independent fixtures for headroomlabs-ai/headroom af9f752,
//! crates/headroom-core/src/transforms/live_zone.rs:3190–3445.

use headroom_proxy::compress_request::RequestCompressConfig;
use headroom_proxy::responses::compress_native_frame;
use headroom_store::ccr::CompressionStore;
use serde_json::{json, Value};

fn delta() -> RequestCompressConfig {
    RequestCompressConfig {
        protect_recent: 0,
        min_chars_for_block_compression: 0,
        min_tokens_to_compress: 0,
        protect_all_tool_results: false,
        protect_tool_results: vec!["private".into()],
        ..Default::default()
    }
}

fn rows(size: usize) -> String {
    let mut data = json!((0..8)
        .map(|n| json!({"value":"雪","index":n}))
        .collect::<Vec<_>>())
    .to_string();
    data.push_str(&" ".repeat(size - data.len()));
    data
}

#[test]
fn native_exact_wire_and_decoded_byte_threshold_for_input_and_alias() {
    for field in [r#"in\u0070ut"#, "messages"] {
        let eligible = serde_json::to_string(&rows(512))
            .unwrap()
            .replace('雪', r#"\u96ea"#);
        let below = serde_json::to_string(&rows(511))
            .unwrap()
            .replace('雪', r#"\u96ea"#);
        let prefix =
            format!(" \r\n{{\"model\" : \"gpt-4o\", \"sentinel\":{eligible}, \"{field}\":[\n");
        let middle = format!(
            r#"{{"type":"function_call_output","output":{below}}}, {{"type":"local_shell_call_output", "o\u0075tput" : "#
        );
        let suffix = format!(
            r#" , "extra" : 1.000e+00 }}, {{"type":"future_item_v2","output":{eligible}}} ] }}  "#
        );
        let raw = format!("{prefix}{middle}{eligible}{suffix}");
        let (out, summary) = compress_native_frame(raw.as_bytes(), &delta(), None).unwrap();
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        let key = if field == "messages" { field } else { "input" };
        let compacted = &parsed[key][1]["output"];
        assert_ne!(compacted, &json!(rows(512)));
        assert_eq!(parsed[key][0]["output"], rows(511));
        assert_eq!(
            out,
            format!("{prefix}{middle}{compacted}{suffix}").into_bytes()
        );
        assert!(summary.tokens_saved() > 0);
        assert_eq!(summary.strategies.len(), 1);
    }
}

#[test]
fn native_all_sibling_outputs_without_touching_conversation_or_multipart() {
    // Mirrors the 400-line parallel compiler/search fixtures in
    // compresses_multiple_same_frame_outputs, plus opaque and patch controls.
    let foo = (0..400)
        .map(|i| format!("./src/foo_{i}.rs:12: error[E0308]: mismatched types in module foo_{i}\n"))
        .collect::<String>();
    let bar = (0..400)
        .map(|i| format!("./tests/bar_{i}.rs:44: warning: unused variable in test bar_{i}\n"))
        .collect::<String>();
    let frame = json!({"model":"gpt-4o","input":[
        {"type":"function_call_output","call_id":"c1","output":foo},
        {"type":"function_call","call_id":"c2","name":"f","arguments":"{}"},
        {"type":"function_call_output","call_id":"c2","output":bar},
        {"type":"apply_patch_call_output","call_id":"c3","output":rows(1200)},
        {"type":"reasoning","encrypted_content":foo},
        {"type":"message","role":"user","content":[{"type":"input_text","text":bar}]},
        {"type":"message","role":"assistant","content":"answer"},
        {"type":"custom_tool_call_output","call_id":"c4","output":foo},
        {"type":"function_call_output","call_id":"c5","output":[{"type":"output_text","text":bar}]},
        {"type":"local_shell_call_output","call_id":"c6","output":{"value":bar}}
    ]});
    let store = CompressionStore::open_memory().unwrap();
    let raw = serde_json::to_vec(&frame).unwrap();
    let (out, summary) = compress_native_frame(&raw, &delta(), Some(&store)).unwrap();
    let mut got: Value = serde_json::from_slice(&out).unwrap();
    for i in [0, 2, 3] {
        assert_ne!(
            got["input"][i]["output"], frame["input"][i]["output"],
            "slot {i}"
        );
        got["input"][i]["output"] = frame["input"][i]["output"].clone();
    }
    assert_eq!(got, frame);
    assert!(out.len() < raw.len());
    assert!(summary.tokens_saved() > 0);
    assert!(store.all_live(&summary.ccr_hashes));
}

#[test]
fn native_respects_retrievals_user_protections_and_cache_bounds() {
    let mut cfg = delta();
    let text = rows(1400);
    let body = json!({"input":[
        {"type":"function_call_output","call_id":"cached","output":text},
        {"type":"function_call_output","call_id":"x","output":text},
        {"type":"function_call","call_id":"x","name":"server__headroom_retrieve"},
        {"type":"function_call","call_id":"y","name":"mcp__headroom__headroom_retrieve"},
        {"type":"function_call_output","call_id":"y","output":text},
        {"type":"function_call_output","call_id":"private","name":"private","output":text},
        {"type":"function_call_output","call_id":"tail","output":text}
    ]});
    cfg.frozen_message_count = 1;
    cfg.protect_recent = 1;
    assert!(compress_native_frame(body.to_string().as_bytes(), &cfg, None).is_none());
    cfg.protect_recent = 0;
    let (out, _) = compress_native_frame(body.to_string().as_bytes(), &cfg, None).unwrap();
    let got: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        &got["input"].as_array().unwrap()[..6],
        &body["input"].as_array().unwrap()[..6]
    );
    assert_ne!(got["input"][6], body["input"][6]);
    cfg.protect_all_tool_results = true;
    assert!(compress_native_frame(body.to_string().as_bytes(), &cfg, None).is_none());
}

#[test]
fn native_fails_open_for_ambiguous_non_json_and_unsupported_frames() {
    let items = json!([{"type":"function_call_output","call_id":"id","output":rows(1500)}]);
    for body in [
        br#"{"input":[]}"#.to_vec(),
        br#"{"input":[{"type":"function_call_output","output":"tiny"}]}"#.to_vec(),
        b"not json".to_vec(),
        vec![0x1f, 0x8b, 8, 0],
        vec![0xff, 0xfe, b'{', 0, b'}', 0],
        format!(r#"{{"input":[], "in\u0070ut":{items}}}"#).into_bytes(),
        format!(r#"{{"input":{items}, "metadata":{{"a":1,"\u0061":2}}}}"#).into_bytes(),
        format!(
            r#"{{"input":{items}, "metadata":{{"\u0024serde_json::private::RawValue":"[]"}}}}"#
        )
        .into_bytes(),
        json!({"input":null,"messages":items})
            .to_string()
            .into_bytes(),
        json!({"input":"prompt","messages":items})
            .to_string()
            .into_bytes(),
        json!({"type":"response.create","response":{"input":items}})
            .to_string()
            .into_bytes(),
    ] {
        assert!(compress_native_frame(&body, &delta(), None).is_none());
    }
}
