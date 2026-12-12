//! Fixture pairs for headroomlabs-ai/headroom af9f752,
//! tests/test_responses_ws_pyo3_compression.py and live_zone.rs:2830-3007.

use headroom_proxy::compress_request::RequestCompressConfig;
use headroom_proxy::responses::{compress_native_frame, compress_native_ws_frame};
use serde_json::{json, Value};

fn config() -> RequestCompressConfig {
    RequestCompressConfig {
        protect_recent: 0,
        protect_all_tool_results: false,
        protect_tool_results: vec!["private".to_owned()],
        ..Default::default()
    }
}

fn output() -> String {
    let data = (0..100).map(|id| json!({"id":id,"name":format!("Item {id}"),"description":"large repeated payload 雪"})).collect::<Vec<_>>();
    serde_json::to_string_pretty(&data).unwrap()
}

#[test]
fn ws_native_wraps_and_unwraps_without_normalizing_opaque_bytes() {
    for key in ["input", "messages"] {
        let payload = serde_json::to_string(&output())
            .unwrap()
            .replace('雪', r#"\u96ea"#);
        let inner = format!(
            r#"{{ "model": "gpt-5", "previous_response_id":"prev", "{key}" : [
  {{"type":"function_call","name":"lookup","call_id":"c1","arguments":"{{}}"}},
  {{"type":"function_call_output", "call_id":"c1","output" : {payload} }},
  {{"type":"message","role":"user","content":"unchanged \u2603"}} ] }}"#
        );
        let (bare, bare_savings) =
            compress_native_frame(inner.as_bytes(), &config(), None).unwrap();
        assert!(bare.len() < inner.len());
        let compact = std::str::from_utf8(&bare).unwrap();
        for (prefix, suffix) in [
            (String::new(),String::new()),
            (format!("  {{ \"type\" : \"response.create\", \"trace\":1.00e+00, \"echo\":{payload}, \"res\\u0070onse\":\r\n "), " , \"id\":\"evt_1\" }\n".to_owned()),
        ] {
            let raw=format!("{prefix}{inner}{suffix}");
            let (out,summary)=compress_native_ws_frame(raw.as_bytes(),&config(),None).unwrap();
            assert_eq!(out,format!("{prefix}{compact}{suffix}").as_bytes());
            assert_eq!(summary.tokens_saved(),bare_savings.tokens_saved());
        }
        let flat = format!(r#"{{"type":"response.create",{}"#, &inner[1..]);
        let (out, _) = compress_native_ws_frame(flat.as_bytes(), &config(), None).unwrap();
        assert_eq!(
            out,
            format!(r#"{{"type":"response.create",{}"#, &compact[1..]).as_bytes()
        );
    }
}

#[test]
fn ws_native_no_change_means_passthrough_even_with_a_large_live_looking_value() {
    let eligible = json!({"type":"function_call_output","call_id":"c1","output":output()});
    let payload = json!({"input":[eligible]});
    for raw in [
        String::from("not json"),
        json!([payload]).to_string(),
        json!({"type":"response.create","response":{"model":"gpt-5"}}).to_string(),
        json!({"type":"response.create","response":{"input":"not an array"}}).to_string(),
        json!({"type":"response.create","response":{"input":[{"type":"message","role":"user","content":"hi"}]}}).to_string(),
        json!({"type":"response.completed","response":payload}).to_string(),
        json!({"type":"response.append","input":[eligible]}).to_string(),
        json!({"response":payload}).to_string(),
        json!({"type":"response.create","response":null,"input":[eligible]}).to_string(),
        json!({"type":"response.create","response":payload,"messages":[eligible]}).to_string(),
        json!({"type":"response.create","response":{"response":payload,"input":[eligible]}}).to_string(),
        format!(r#"{{"type":"response.create","response":{{}},"res\u0070onse":{payload}}}"#),
        json!({"type":"response.create","response":{"input":[eligible,{"type":"function_call","call_id":"c1","name":"server__headroom_retrieve"}]}}).to_string(),
    ] {
        assert!(compress_native_ws_frame(raw.as_bytes(),&config(),None).is_none());
    }
    let wrapped = json!({"type":"response.create","response":payload}).to_string();
    assert!(compress_native_frame(wrapped.as_bytes(), &config(), None).is_none());
    for cfg in [
        RequestCompressConfig {
            protect_recent: 4,
            ..config()
        },
        RequestCompressConfig {
            frozen_message_count: 1,
            ..config()
        },
        RequestCompressConfig {
            protect_all_tool_results: true,
            ..config()
        },
    ] {
        assert!(compress_native_ws_frame(wrapped.as_bytes(), &cfg, None).is_none());
    }
}

#[test]
fn ws_native_preserves_structured_and_opaque_siblings() {
    let text = output();
    let raw = json!({"type":"response.create","response":{"input":[
        {"type":"function_call_output","call_id":"a","output":[{"type":"output_text","text":text},{"type":"input_image","image_url":"mock"}]},
        {"type":"custom_tool_call_output","call_id":"b","output":text},
        {"type":"local_shell_call_output","call_id":"c","output":text}
    ]}});
    let (out, _) = compress_native_ws_frame(raw.to_string().as_bytes(), &config(), None).unwrap();
    let mut parsed: Value = serde_json::from_slice(&out).unwrap();
    assert_ne!(parsed["response"]["input"][2]["output"], text);
    parsed["response"]["input"][2]["output"] = json!(text);
    assert_eq!(parsed, raw);
}
