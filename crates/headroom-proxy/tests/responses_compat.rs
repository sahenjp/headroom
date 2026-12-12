//! Wire-shape fixtures based on headroomlabs-ai/headroom v0.46.0
//! (af9f752): test_openai_responses_{compression_units,read_protection,
//! web_search_history}.py. Compression uses the Rust router, not mocked savings.

use std::sync::Arc;

use axum::body::{to_bytes, Body, Bytes};
use axum::http::Request;
use axum::routing::post;
use axum::Router;
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_proxy::compress_request::{CompressOutcome, RequestCompressConfig};
use headroom_proxy::responses::{compress_responses_body, strip_orphaned_web_search_calls};
use headroom_proxy::server::{build_router, ProxyConfig, ProxyState};
use headroom_store::ccr::CompressionStore;
use headroom_store::ledger::SavingsLedger;
use serde_json::{json, Value};
use tower::ServiceExt;

fn config() -> RequestCompressConfig {
    RequestCompressConfig {
        protect_recent: 0,
        protect_all_tool_results: false,
        protect_tool_results: vec!["private_lookup".into()],
        ..Default::default()
    }
}

fn rows() -> String {
    let entries = (0..80)
        .map(|n| json!({"n": n, "description": "identical column names"}))
        .collect::<Vec<_>>();
    serde_json::to_string_pretty(&entries).unwrap()
}

#[test]
fn change_only_the_two_valid_text_slots_and_bill_them_once() {
    let text = rows();
    let body = json!({"model":"gpt-5", "input":[
        {"type":"reasoning","encrypted_content":text},
        {"type":"function_call_output","call_id":"a","output":[
            {"type":"input_text","text":"metadata"},
            {"type":"input_text","text":text,"metadata":{"n":3}},
            {"type":"input_image","image_url":"data:image/png;base64,AA==","text":text},
            {"type":"output_text","text":text,"annotations":[{"type":"other"}]},
            {"type":"text","text":text},
            {"type":"refusal","text":text},
            {"type":"input_text","text":{"text":text}},
            {"type":"input_file","file_data":text},
            text, null, 123
        ]},
        {"type":"function_call","call_id":"a","name":"inventory","arguments":"{}"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":text}]},
        {"type":"unknown_call_output","output":[{"type":"input_text","text":text}]},
        {"type":"function_call_output","call_id":"b","output":{"text":text}}
    ]});
    let CompressOutcome::Compressed {
        body: mut out,
        summary,
    } = compress_responses_body(&body, &config(), None).unwrap()
    else {
        panic!("valid text slots were not compressed")
    };
    let counter = EstimatingTokenCounter::default();
    let mut after = 0;
    for i in [1, 3] {
        let slot = &mut out["input"][1]["output"][i]["text"];
        let compressed = slot.as_str().unwrap();
        assert!(compressed.len() < text.len());
        let decoded =
            serde_json::from_str::<String>(compressed).unwrap_or_else(|_| compressed.to_owned());
        let original = serde_json::from_str::<Vec<Value>>(&text).unwrap();
        assert_eq!(
            headroom_core::compaction::expand_compacted(&decoded).unwrap(),
            original
        );
        after += counter.count_text(compressed) as i64;
        *slot = Value::String(text.clone());
    }
    assert_eq!(
        out, body,
        "non-text fields, IDs, opaque items or order changed"
    );
    assert_eq!(summary.tokens_before, 2 * counter.count_text(&text) as i64);
    assert_eq!(summary.tokens_after, after);
    assert!(summary.tokens_saved() > 0);
}

#[test]
fn four_supported_output_types_keep_their_envelopes_and_replay_order() {
    let text = rows();
    for kind in [
        "function_call_output",
        "custom_tool_call_output",
        "local_shell_call_output",
        "apply_patch_call_output",
    ] {
        for output in [json!(text), json!([{"type":"output_text","text":text}])] {
            let before = json!({"type":kind,"output":output,"call_id":"same"});
            let body = json!({"input":[before,before,before]});
            let mut cfg = config();
            cfg.frozen_message_count = 1;
            cfg.protect_recent = 1;
            let CompressOutcome::Compressed { body: out, .. } =
                compress_responses_body(&body, &cfg, None).unwrap()
            else {
                panic!("missing live slot for {kind}")
            };
            assert_eq!(out["input"][0], before);
            assert_eq!(out["input"][2], before);
            let changed = &out["input"][1];
            assert_eq!(changed["type"], kind);
            assert_eq!(changed["call_id"], "same");
            assert_eq!(changed["output"].is_array(), output.is_array());
            assert_ne!(changed["output"], output);
        }
    }
}

#[test]
fn guard_results_by_id_even_across_interleaved_and_frozen_producers() {
    let text = rows();
    let mut items = vec![
        json!({"type":"function_call","call_id":"a","name":"mcp__Headroom__headroom_retrieve"}),
        json!({"type":"function_call","call_id":"b","name":"mcp_headroom_headroom_retrieve"}),
        json!({"type":"function_call","call_id":"c","name":"headroom__headroom_retrieve"}),
        json!({"type":"function_call","call_id":"d","name":"tool_call","arguments": r#"{"calls":[{"name":"headroom_retrieve"}]}"#}),
        json!({"type":"local_shell_call","call_id":"e","action":{"command":["nl","-ba","file"]}}),
        json!({"type":"custom_tool_call","call_id":"f","name":"PRIVATE_LOOKUP","input":"x"}),
        json!({"type":"function_call","call_id":"g","name":"bash","arguments": r#"{"cmd":["bash","-lc","cat file"]}"#}),
        json!({"type":"custom_tool_call","call_id":"h","name":"exec","input":r#"tools.exec_command({cmd: "c" + "at file"})"#}),
        json!({"type":"function_call","call_id":"i","name":"mcp__server__read_file"}),
        json!({"type":"custom_tool_call","call_id":"j","name":"exec","input":r#"tools.exec_command({"cmd":"git status"});tools.exec_command({"cmd":"cat file"})"#}),
        json!({"type":"custom_tool_call","call_id":"ok","name":"exec","input":r#"tools.exec_command({"cmd":"python3 -m pytest -q"})"#}),
    ];
    let mut cfg = config();
    cfg.frozen_message_count = items.len();
    for c in ('a'..='j').rev() {
        let kind = match c {
            'f' | 'h' | 'j' => "custom_tool_call_output",
            'e' => "local_shell_call_output",
            _ => "function_call_output",
        };
        items.push(json!({"type":kind,"call_id":c.to_string(),"output":[{"type":"input_text","text":text}]}));
    }
    items.push(json!({"type":"function_call_output","call_id":"later","output":text}));
    items.push(json!({"type":"function_call","call_id":"later","name":"view"}));
    items.push(
        json!({"type":"apply_patch_call_output","call_id":"err","status":"failed","output":text}),
    );
    items.push(json!({"type":"custom_tool_call_output","call_id":"ok","output":[{"type":"input_text","text":text}]}));
    let body = json!({"input":items});
    let CompressOutcome::Compressed { body: out, .. } =
        compress_responses_body(&body, &cfg, None).unwrap()
    else {
        panic!("the non-read control must remain eligible")
    };
    let result = out["input"].as_array().unwrap();
    assert_ne!(result.last(), items.last());
    assert_eq!(result.len(), items.len());
    for i in 0..items.len() - 1 {
        assert_eq!(result[i], items[i], "unexpected mutation at {i}");
    }
    cfg.protect_all_tool_results = true;
    assert!(matches!(
        compress_responses_body(&body, &cfg, None).unwrap(),
        CompressOutcome::Unchanged { .. }
    ));
    cfg.protect_all_tool_results = false;
    cfg.protect_tool_results = vec!["*".into()];
    assert!(matches!(
        compress_responses_body(&body, &cfg, None).unwrap(),
        CompressOutcome::Unchanged { .. }
    ));
}

#[test]
fn lossy_multipart_needs_a_live_original_and_does_not_recompress_a_marker() {
    let log = (0..300)
        .map(|n| format!("warning: unused variable v{n} in module_{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let body = json!({"input":[{"type":"function_call_output","call_id":"x","output":[
        {"type":"input_text","text":"header"},
        {"type":"output_text","text":log}
    ]}]});
    let cfg = config();
    assert!(matches!(
        compress_responses_body(&body, &cfg, None).unwrap(),
        CompressOutcome::Unchanged { .. }
    ));
    let store = CompressionStore::open_memory().unwrap();
    let CompressOutcome::Compressed { body: out, summary } =
        compress_responses_body(&body, &cfg, Some(&store)).unwrap()
    else {
        panic!("expected a retrievable marker")
    };
    let key = headroom_core::ccr::extract_ccr_hash(
        out["input"][0]["output"][1]["text"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(store.retrieve(&key).unwrap().original_content, log);
    assert_eq!(summary.ccr_hashes, vec![key]);
    assert!(matches!(
        compress_responses_body(&out, &cfg, Some(&store)).unwrap(),
        CompressOutcome::Unchanged { .. }
    ));
}

#[test]
fn search_history_distinguishes_hosted_declarations_from_function_names() {
    let body = json!({"tools":[{"type":"function","name":"web_search"}],"input":[
        {"type":"web_search_call","id":"w1"}, {"type":"reasoning","id":"r"},
        {"type":"web_search_call","id":"w2"}, {"type":"message","content":"found"}
    ]});
    let stripped = strip_orphaned_web_search_calls(&body).unwrap();
    assert_eq!(
        stripped["input"],
        json!([body["input"][1], body["input"][3]])
    );
    let mut continued = body.clone();
    continued["previous_response_id"] = json!("resp_123");
    assert!(strip_orphaned_web_search_calls(&continued).is_none());
    let mut declared = body;
    declared["input"].as_array_mut().unwrap().push(
        json!({"type":"additional_tools","tools":[{"type":"web_search_preview_2025_03_11"}]}),
    );
    assert!(strip_orphaned_web_search_calls(&declared).is_none());
}

#[tokio::test]
async fn http_forwards_transformed_slots_and_untouched_continuation_bytes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let echo = Router::new().fallback(post(|body: Bytes| async move { body }));
    let server = tokio::spawn(async move { axum::serve(listener, echo).await.unwrap() });
    let ledger = std::env::temp_dir().join(format!(
        "headroom-responses-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cfg = ProxyConfig {
        stateless: true,
        compression: config(),
        openai_base: url.clone(),
        anthropic_base: url,
        ..Default::default()
    };
    let state = ProxyState::new_with_shared(
        cfg,
        None,
        Some(Arc::new(SavingsLedger::open(ledger.clone()))),
    );
    let app = build_router(Arc::new(state));
    let text = rows();
    let body = json!({"input":[{"type":"function_call_output","call_id":"x","output":[
        {"type":"input_text","text":text},{"type":"input_image","image_url":"data:image/png;base64,AA=="}
    ]}]});
    let continued = r#"{ "input": [ {"type":"web_search_call","id":"w1"} ], "previous_response_id": "resp_1" }"#;
    let post_bytes = |path: &'static str, bytes: String| {
        let app = app.clone();
        async move {
            let request = Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(bytes))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), 200);
            to_bytes(response.into_body(), 1 << 20).await.unwrap()
        }
    };
    let forwarded = post_bytes("/v1/responses", body.to_string()).await;
    let out: Value = serde_json::from_slice(&forwarded).unwrap();
    assert_ne!(out["input"][0]["output"][0]["text"], text);
    assert_eq!(out["input"][0]["output"][1], body["input"][0]["output"][1]);
    assert_eq!(
        &post_bytes("/v1/codex/responses", continued.to_string()).await[..],
        continued.as_bytes()
    );
    server.abort();
    let _ = std::fs::remove_file(ledger);
}
