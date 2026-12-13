//! Pinned Headroom v0.46.0 (af9f752): test_backend_bugs.py,
//! test_bedrock_region.py, test_bedrock_tool_result_cache_and_streaming_stats.py,
//! and crates/headroom-proxy/tests/integration_stats.rs.
use super::*;

mod signed;

fn frame(kind: &str, data: Value) -> Vec<u8> {
    encode(kind, data.to_string().as_bytes())
}

fn events(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter(|s| !s.is_empty())
        .map(|s| {
            let (name, data) = s.split_once("\ndata: ").unwrap();
            let value: Value = serde_json::from_str(data).unwrap();
            assert_eq!(name, format!("event: {}", value["type"].as_str().unwrap()));
            value
        })
        .collect()
}

fn simple() -> Value {
    json!({"model":"converse-only","max_tokens":128,"messages":[{"role":"user","content":"hello"}]})
}

fn plain_reply() -> Response {
    // bedrock_converse_sync_records_camelcase_usage
    Json(
        json!({"output":{"message":{"role":"assistant","content":[{"text":"hello"}]}},
        "stopReason":"end_turn","usage":{"inputTokens":9,"outputTokens":4,
            "cacheReadInputTokens":2,"cacheWriteInputTokens":1}}),
    )
    .into_response()
}

#[tokio::test]
async fn pinned_converse_sync_and_abbreviated_stream_usage() {
    // bedrock_converse_stream_sse_records_camel_metadata_usage, including
    // the omitted text start/stop. The usage comes *after* messageStop.
    let stream = [
        frame("messageStart", json!({"role":"assistant"})),
        frame(
            "contentBlockDelta",
            json!({"contentBlockIndex":0,"delta":{"text":"ok"}}),
        ),
        frame("messageStop", json!({"stopReason":"end_turn"})),
        frame(
            "metadata",
            json!({"usage":{"inputTokens":15,"outputTokens":6,"cacheWriteInputTokens":11},
            "metrics":{"latencyMs":250}}),
        ),
    ]
    .concat();
    let mut t = Test::setup(true, true, vec![plain_reply(), streaming(stream)]).await;
    let mut input = simple();
    input["messages"][0]["content"] = json!([
        {"type":"text","text":"Stable prefix.","cache_control":{"type":"ephemeral"}},
        {"type":"text","text":"Question?"}]);
    let r = t.post(input.clone()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let reply: Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(reply["model"], "converse-only");
    assert_eq!(
        reply["usage"],
        json!({"input_tokens":9,"output_tokens":4,
        "cache_read_input_tokens":2,"cache_creation_input_tokens":1})
    );
    let wire = t.signed_request(&format!("/model/{SONNET}/converse"), false);
    assert_eq!(
        wire["messages"][0]["content"],
        json!([
        {"text":"Stable prefix."},{"cachePoint":{"type":"default"}},{"text":"Question?"}])
    );
    input["stream"] = json!(true);
    let text = t.post(input).send().await.unwrap().text().await.unwrap();
    let data = events(&text);
    assert_eq!(data.len(), 6);
    assert_eq!(data[2]["delta"]["text"], "ok");
    assert_eq!(data[3]["type"], "content_block_stop");
    assert_eq!(
        data[4]["usage"],
        json!({"input_tokens":15,"output_tokens":6,"cache_creation_input_tokens":11})
    );
    assert_eq!(data[5]["type"], "message_stop");
    t.signed_request(&format!("/model/{SONNET}/converse-stream"), true);
    let stats = t.stats().await;
    assert_eq!(stats["input_tokens"], 24);
    assert_eq!(stats["output_tokens"], 10);
    assert_eq!(stats["cache_read_input_tokens"], 2);
    assert_eq!(stats["cache_creation_input_tokens"], 12);
}

// A valid tool history with parallel results split over adjacent user turns,
// image lifting, a bare string mixed with typed tool output, and cache marks.
fn multimodal() -> Value {
    json!({"model":"claude-local[1m]", "max_tokens":128, "top_p":0.9, "top_k":7,
        "system":[{"type":"text","text":"Rules","cache_control":{"type":"ephemeral","ttl":"1h"}}],
        "tools":[{"name":"screenshot","input_schema":{"type":"object"}},
                 {"name":"ls","input_schema":{"type":"object"},"description":"list"}],
        "tool_choice":{"type":"tool","name":"ls"},
        "messages":[
            {"role":"user","content":"Take a screenshot and list the files."},
            {"role":"assistant","content":[
                {"type":"tool_use","id":"toolu_01","name":"screenshot","input":{}},
                {"type":"tool_use","id":"toolu_02","name":"ls","input":{"dir":"src"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01",
                "content":["bare string result",{"type":"text","text":"typed block"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}]},
                {"type":"text","text":"Tool loaded."}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_02","content":"a.py",
                "cache_control":{"type":"ephemeral"}}]},
            {"role":"user","content":"Now compare them."}],
        "api_key":"no","endpoint":"https://untrusted.invalid","requestMetadata":{"id":"private"},
        "guardrailConfig":{"guardrailIdentifier":"never-forward"}})
}

fn tool_frames() -> Vec<u8> {
    [
        frame("messageStart",json!({"role":"assistant"})),
        frame("contentBlockDelta",json!({"contentBlockIndex":0,"delta":{"text":"OK"}})),
        frame("contentBlockStop",json!({"contentBlockIndex":0})),
        frame("contentBlockStart",json!({"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"toolu_03","name":"ls"}}})),
        frame("contentBlockDelta",json!({"contentBlockIndex":1,"delta":{"toolUse":{"input":r#"{"dir":"日"#}}})),
        frame("contentBlockDelta",json!({"contentBlockIndex":1,"delta":{"toolUse":{"input":r#"本"}"#}}})),
        frame("contentBlockStop",json!({"contentBlockIndex":1})),
        frame("messageStop",json!({"stopReason":"tool_use"})),
        frame("metadata",json!({"usage":{"inputTokens":500,"outputTokens":50,"cacheReadInputTokens":4000,"cacheWriteInputTokens":500}})),
    ].concat()
}

#[tokio::test]
#[ignore = "set HEADROOM_TEST_PROXY_BINARY to a trusted local headroom CLI"]
async fn proxy_through_operator_pinned_converse_multimodal_and_tool_stream() {
    let json = Json(json!({
        "output":{"message":{"role":"assistant","content":[{"text":"OK"},
            {"toolUse":{"toolUseId":"toolu_03","name":"ls","input":{"dir":"日本"}}}]}},
        "stopReason":"tool_use","usage":{"inputTokens":500,"outputTokens":50,"cacheReadInputTokens":4000,"cacheWriteInputTokens":500},
        "trace":{"diagnostic":"private"}
    })).into_response();
    let mut t = Test::setup(true, true, vec![json, streaming(tool_frames())]).await;
    let (_proxy, addr, listener) = launch_proxy(&t).await;
    let http = t.http.clone();
    let post = |input: Value| {
        http.post(format!("http://{addr}/v1/messages"))
            .header("x-headroom-token", listener)
            .header("x-headroom-bedrock", "messages")
            .header("x-api-key", "placeholder")
            .header("authorization", "Bearer not-forwarded")
            .header("cookie", "private")
            .header(AUTH, TOKEN)
            .header("content-type", "application/json")
            .body(input.to_string())
    };
    let mut input = multimodal();
    let reply = post(input.clone()).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let msg: Value = serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap();
    assert_eq!(msg["model"], "claude-local");
    assert_eq!(msg["stop_reason"], "tool_use");
    assert_eq!(
        msg["content"][1],
        json!({"type":"tool_use","id":"toolu_03","name":"ls","input":{"dir":"日本"}})
    );
    assert!(msg.get("trace").is_none());
    let path = format!("/model/{}/converse", PROFILE.replace('/', "%2F"));
    let body = t.signed_request(&path, false);
    assert_eq!(
        body["system"][1],
        json!({"cachePoint":{"type":"default","ttl":"1h"}})
    );
    assert_eq!(
        body["toolConfig"]["toolChoice"],
        json!({"tool":{"name":"ls"}})
    );
    assert_eq!(
        body["toolConfig"]["tools"][1]["toolSpec"]["inputSchema"]["json"],
        json!({"type":"object"})
    );
    assert_eq!(body["inferenceConfig"], json!({"maxTokens":128,"topP":0.9}));
    assert_eq!(body["additionalModelRequestFields"], json!({"top_k":7}));
    assert_eq!(body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        body["messages"][1]["content"][1]["toolUse"]["input"],
        json!({"dir":"src"})
    );
    assert_eq!(
        body["messages"][2]["content"],
        json!([
        {"toolResult":{"toolUseId":"toolu_01","content":[{"text":"bare string result\ntyped block"}]}},
        {"toolResult":{"toolUseId":"toolu_02","content":[{"text":"a.py"}]}},
        {"cachePoint":{"type":"default"}},
        {"text":"[Image from the result of tool call toolu_01]"},
        {"image":{"format":"png","source":{"bytes":"iVBORw0KGgo="}}},
        {"text":"Tool loaded."},{"text":"Now compare them."}])
    );
    input["stream"] = json!(true);
    let stream = post(input).send().await.unwrap();
    assert_eq!(stream.headers()["content-type"], "text/event-stream");
    let data = events(&stream.text().await.unwrap());
    assert_eq!(data.len(), 10);
    assert_eq!(data[0]["message"]["model"], "claude-local");
    assert_eq!(
        data[4]["content_block"],
        json!({"type":"tool_use","id":"toolu_03","name":"ls","input":{}})
    );
    assert_eq!(
        data[5]["delta"],
        json!({"type":"input_json_delta","partial_json":r#"{"dir":"日"#})
    );
    assert_eq!(data[6]["delta"]["partial_json"], r#"本"}"#);
    assert_eq!(data[8]["usage"], msg["usage"]);
    assert_eq!(data[8]["delta"]["stop_reason"], "tool_use");
    assert_eq!(data[9]["type"], "message_stop");
    assert_eq!(t.signed_request(&format!("{path}-stream"), true), body);
    let stats = t.stats().await;
    assert_eq!(stats["completed"], 2);
    assert_eq!(stats["input_tokens"], 1000);
    assert_eq!(stats["cache_read_input_tokens"], 8000);
    assert_eq!(stats["last_stop_reason"], "tool_use");
}

#[tokio::test]
async fn no_untrusted_route_image_fetch_or_tool_choice_inversion() {
    let mut t = Test::setup(true, true, vec![plain_reply()]).await;
    for model in [
        PROFILE,
        "bad-region",
        "wrong-vendor",
        "bedrock/converse/other.model",
        "claude-disabled",
        "claude-sonnet-4",
        "claude-local-2025",
        "untrusted",
    ] {
        let mut input = simple();
        input["model"] = json!(model);
        assert_eq!(t.post(input).send().await.unwrap().status(), BAD);
    }
    for item in [
        json!({"type":"image","source":{"type":"url","url":"https://untrusted.invalid"}}),
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"!"}}),
        json!({"type":"document","source":{"type":"s3Location"}}),
        json!({"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"invalid"}}),
        json!({"type":"tool_result","tool_use_id":"q","content":[false]}),
    ] {
        let mut input = simple();
        input["messages"][0]["content"] = json!([item]);
        assert_eq!(t.post(input).send().await.unwrap().status(), BAD);
    }
    let mut disabled = multimodal();
    disabled["tool_choice"] = json!({"type":"none"});
    assert_eq!(t.post(disabled).send().await.unwrap().status(), BAD);
    let count = t
        .http
        .post(format!("{}/v1/messages/count_tokens", t.url))
        .header(AUTH, TOKEN)
        .body(multimodal().to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(count.status(), BAD);
    assert!(t.requests.try_recv().is_err());
    let mut none = simple();
    none["tools"] = multimodal()["tools"].clone();
    none["tool_choice"] = json!({"type":"none"});
    assert_eq!(t.post(none).send().await.unwrap().status(), StatusCode::OK);
    let wire = t.signed_request(&format!("/model/{SONNET}/converse"), false);
    assert!(wire.get("toolConfig").is_none());
}

#[tokio::test]
async fn cross_region_profiles_remain_exact_even_with_an_opaque_pin() {
    let names =
        ["au", "us", "eu", "apac", "global"].map(|p| format!("{p}.anthropic.claude-opus-4-8"));
    let signer = configure(|k| match k {
        "HEADROOM_BEDROCK_NATIVE_MESSAGES" | "HEADROOM_BEDROCK_NATIVE_CONVERSE_MESSAGES" => {
            Some("true".into())
        }
        "HEADROOM_BEDROCK_NATIVE_MODELS" => Some(format!("{PROFILE},{}", names.join(","))),
        "HEADROOM_BEDROCK_MODEL_MAP" => Some(format!("claude-opus-4-8={PROFILE}")),
        _ => fixture(k),
    })
    .await
    .unwrap();
    for name in names {
        for id in [&name, &format!("bedrock/{name}")] {
            let target = signer
                .metadata
                .claude_target(&signer, id, metadata::ClaudeOp::Messages)
                .await
                .unwrap();
            assert_eq!(target.id, name);
            assert_eq!(target.wire, Wire::Invoke);
        }
    }
    let pin = signer
        .metadata
        .claude_target(&signer, "claude-opus-4-8", metadata::ClaudeOp::Messages)
        .await
        .unwrap();
    assert_eq!(pin.id, PROFILE);
    assert_eq!(pin.wire, Wire::Converse);
}

#[tokio::test]
async fn invalid_converse_events_or_incomplete_tool_json_cannot_complete_a_turn() {
    let initial = frame("messageStart", json!({"role":"assistant"}));
    let tool = frame(
        "contentBlockStart",
        json!({"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"t","name":"ls"}}}),
    );
    let missing = frame("messageStop", json!({"stopReason":"tool_use"}));
    let broken = [
        frame(
            "metadata",
            json!({"usage":{"inputTokens":1,"outputTokens":1}}),
        ),
        frame(
            "contentBlockDelta",
            json!({"delta":{"toolUse":{"input":"{}"}},"contentBlockIndex":0}),
        ),
        frame(
            "contentBlockDelta",
            json!({"delta":{"text":"x","toolUse":{"input":"{}"}},"contentBlockIndex":0}),
        ),
        [
            tool.clone(),
            frame(
                "contentBlockDelta",
                json!({"delta":{"toolUse":{"input":"{"}},"contentBlockIndex":0}),
            ),
            frame("contentBlockStop", json!({"contentBlockIndex":0})),
        ]
        .concat(),
        [tool, missing.clone()].concat(),
        [
            missing.clone(),
            frame("metadata", json!({"usage":{"outputTokens":"no"}})),
        ]
        .concat(),
        missing,
        encode("exception", b"private diagnostic"),
        chunk(json!({"type":"message_stop"})),
    ];
    let n = broken.len();
    let mut t = Test::setup(
        true,
        true,
        broken
            .into_iter()
            .map(|b| streaming([initial.clone(), b].concat()))
            .collect(),
    )
    .await;
    for _ in 0..n {
        let mut input = simple();
        input["stream"] = json!(true);
        let text = t.post(input).send().await.unwrap().text().await.unwrap();
        assert_eq!(text.matches("event: error\n").count(), 1);
        assert!(!text.contains("event: message_stop") && !text.contains("private diagnostic"));
        t.signed_request(&format!("/model/{SONNET}/converse-stream"), true);
    }
    assert_eq!(t.stats().await["failed"], n);
}

#[tokio::test]
async fn native_invoke_keeps_image_and_tool_blocks_and_validates_terminal_json() {
    let block = json!({"type":"tool_use","id":"t.1:a","name":"ls","input":{"dir":"日本"}});
    let mut json = message();
    json["content"] = json!([block.clone()]);
    json["stop_reason"] = json!("tool_use");
    let stream = |final_piece: &str| {
        let mut wire = start();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t.1:a","name":"ls","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"dir":"日"#}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":final_piece}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":50}}),
            json!({"type":"message_stop"}),
        ] {
            wire.extend(chunk(event));
        }
        streaming(wire)
    };
    let mut t = Test::start(
        true,
        vec![
            Json(json).into_response(),
            stream(r#"本"}"#),
            stream("broken"),
        ],
    )
    .await;
    let mut input = multimodal();
    input["model"] = json!("ops-local");
    let mut bad = input.clone();
    bad["messages"][1]["content"][0]["input"] = json!("invalid");
    assert_eq!(t.post(bad).send().await.unwrap().status(), BAD);
    let mut unsupported = input.clone();
    unsupported["messages"][2]["content"][0]["content"][2]["source"] =
        json!({"type":"url","url":"https://untrusted.invalid/"});
    assert_eq!(t.post(unsupported).send().await.unwrap().status(), BAD);
    assert!(t.requests.try_recv().is_err());
    let reply = t.post(input.clone()).send().await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let msg: Value = serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap();
    assert_eq!(msg["content"][0], block);
    let signed = t.signed_request(&format!("/model/{SONNET}/invoke"), false);
    let mut expected = input["messages"].clone();
    expected[2]["content"][0]["content"][0] = json!({"type":"text","text":"bare string result"});
    assert_eq!(signed["messages"], expected);
    input["stream"] = json!(true);
    for valid in [true, false] {
        let reply = t
            .post(input.clone())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let data = events(&reply);
        if valid {
            assert_eq!(data[2]["delta"]["partial_json"], r#"{"dir":"日"#);
            assert_eq!(data[3]["delta"]["partial_json"], r#"本"}"#);
            assert_eq!(data[5]["delta"]["stop_reason"], "tool_use");
            assert_eq!(data[6]["type"], "message_stop");
        } else {
            assert_eq!(data.last().unwrap()["type"], "error");
            assert!(!reply.contains("event: message_stop"));
        }
        t.signed_request(
            &format!("/model/{SONNET}/invoke-with-response-stream"),
            true,
        );
    }
    assert_eq!(t.stats().await["failed"], 1);
}

#[tokio::test]
async fn malformed_converse_success_responses_are_not_relayed_as_messages() {
    let mut values = Vec::new();
    for content in [
        json!([{"text":"private","toolUse":{"name":"x"}}]),
        json!([{"toolUse":{"toolUseId":"tid","name":"x","input":[]}}]),
        json!([{"unsupported":"private"}]),
        json!([]),
    ] {
        values.push(
            Json(
                json!({"output":{"message":{"role":"assistant","content":content}},
            "usage":{"inputTokens":2,"outputTokens":1},"stopReason":"tool_use"}),
            )
            .into_response(),
        );
    }
    let n = values.len();
    let mut t = Test::setup(true, true, values).await;
    for _ in 0..n {
        let r = t.post(simple()).send().await.unwrap();
        assert_eq!(r.status(), UPSTREAM);
        assert!(!r.text().await.unwrap().contains("private"));
        t.signed_request(&format!("/model/{SONNET}/converse"), false);
    }
    assert_eq!(t.stats().await["failed"], n);
}
