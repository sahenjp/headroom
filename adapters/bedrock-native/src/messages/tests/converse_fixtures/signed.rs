//! Synthetic opaque bytes only. Golden shapes produced offline by v0.46.0
//! LiteLLMBackend._convert_messages_for_litellm + locked LiteLLM 1.101.3
//! AmazonConverseConfig.transform_request. See test_litellm_thinking_fidelity.py.
use super::*;

const SIG: &str = "mock_+/==1234";
const OPAQUE: &str = "opaque-✓";

fn block() -> Value {
    json!({"type":"thinking","thinking":OPAQUE,"signature":SIG})
}

fn wire_block() -> Value {
    json!({"reasoningContent":{"reasoningText":{"text":OPAQUE,"signature":SIG}}})
}

fn input() -> Value {
    json!({"model":"converse-only","max_tokens":2048,
        "thinking":{"type":"enabled","budget_tokens":1024},
        "messages":[{"role":"user","content":"one"}],
        "tools":[{"name":"lookup","description":"fixture",
            "input_schema":{"type":"object","properties":{},"required":[]}}],
        "tool_choice":{"type":"auto"}})
}

fn continuation(block: Value) -> Value {
    let mut v = input();
    let messages = v["messages"].as_array_mut().unwrap();
    messages.push(json!({"role":"assistant","content":[block,
        {"type":"tool_use","id":"t1","name":"lookup","input":{"n":1}}]}));
    messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"two"}]}));
    v
}

fn golden() -> Value {
    json!({"messages":[
        {"role":"user","content":[{"text":"one"}]},
        {"role":"assistant","content":[wire_block(),{"toolUse":{"input":{"n":1},"name":"lookup","toolUseId":"t1"}}]},
        {"role":"user","content":[{"toolResult":{"content":[{"text":"two"}],"toolUseId":"t1"}}]}],
        "inferenceConfig":{"maxTokens":2048},
        "additionalModelRequestFields":{"thinking":{"type":"enabled","budget_tokens":1024}},
        "additionalModelResponseFieldPaths":["/usage/output_tokens_details"],
        "toolConfig":{"tools":[{"toolSpec":{"inputSchema":{"json":{"type":"object","properties":{},"required":[]}},
            "name":"lookup","description":"fixture"}}],"toolChoice":{"auto":{}}}})
}

fn reply(content: Value, reason: &str) -> Response {
    Json(
        json!({"output":{"message":{"role":"assistant","content":content}},
        "trace":{"diagnostic":"provider-only"},"stopReason":reason,
        "usage":{"inputTokens":9,"outputTokens":4}}),
    )
    .into_response()
}

fn delta(r: Value) -> Vec<u8> {
    frame(
        "contentBlockDelta",
        json!({"contentBlockIndex":0,"delta":{"reasoningContent":r}}),
    )
}

fn with_prefix(prefix: Vec<u8>) -> Response {
    streaming(
        [
            frame("messageStart", json!({"role":"assistant"})),
            prefix,
            frame("contentBlockStop", json!({"contentBlockIndex":0})),
            frame(
                "contentBlockDelta",
                json!({"contentBlockIndex":1,"delta":{"text":"done"}}),
            ),
            frame("contentBlockStop", json!({"contentBlockIndex":1})),
            frame("messageStop", json!({"stopReason":"end_turn"})),
            frame(
                "metadata",
                json!({"usage":{"inputTokens":9,"outputTokens":4}}),
            ),
        ]
        .concat(),
    )
}

#[tokio::test]
#[ignore = "set HEADROOM_TEST_PROXY_BINARY to a trusted local headroom CLI"]
async fn proxy_signed_continuation_replays_only_to_pinned_claude() {
    let signed = reply(
        json!([wire_block(),{"toolUse":{"toolUseId":"t1","name":"lookup","input":{"n":1}}}]),
        "tool_use",
    );
    let sse = with_prefix(
        [
            delta(json!({"text":"opaque-"})),
            delta(json!({"text":"✓"})),
            delta(json!({"signature":SIG})),
        ]
        .concat(),
    );
    let mut t = Test::setup(true, true, vec![signed, sse]).await;
    let (_proxy, addr, listener) = launch_proxy(&t).await;
    let http = t.http.clone();
    let post = |body: &Value| {
        http.post(format!("http://{addr}/v1/messages"))
            .header("x-headroom-bedrock", "messages")
            .header("x-headroom-token", listener)
            .header("cookie", "local-only")
            .header("authorization", "Bearer local-only")
            .header("x-api-key", "local-only")
            .header("content-type", "application/json")
            .body(body.to_string())
    };
    let mut request = input();
    request["additionalModelRequestFields"] = json!({"untrusted":"local-only"});
    request["additionalModelResponseFieldPaths"] = json!(["/trace"]);
    request["endpoint"] = json!("https://not-allowed.invalid");
    assert_eq!(
        post(&request).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    for bad in [
        json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"YmFzZQ=="}}),
        json!({"type":"document","source":{"type":"url","url":"https://untrusted.invalid"}}),
        json!({"type":"document","source":{"type":"file","path":"not-a-real-path"}}),
        json!({"type":"unknown","data":OPAQUE}),
    ] {
        let mut doc = input();
        doc["messages"][0]["content"] = json!([{"type":"text","text":"one"},bad]);
        let r = post(&doc).header(AUTH, TOKEN).send().await.unwrap();
        assert_eq!(r.status(), BAD);
        assert!(!r.text().await.unwrap().contains(OPAQUE));
    }
    let mut oversized = block();
    oversized["signature"] = json!("A".repeat(65537));
    assert_eq!(
        post(&continuation(oversized))
            .header(AUTH, TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        BAD
    );
    assert!(t.requests.try_recv().is_err());
    let r = post(&request).header(AUTH, TOKEN).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    for secret in [
        "provider-only",
        "local-only",
        TOKEN,
        listener,
        "synthetic-session",
    ] {
        assert!(!text.contains(secret));
    }
    let message: Value = serde_json::from_str(&text).unwrap();
    let mut replay = continuation(block());
    assert_eq!(message["content"], replay["messages"][1]["content"]);
    assert_eq!(message["stop_reason"], "tool_use");
    let mut expected = golden();
    expected["messages"].as_array_mut().unwrap().truncate(1);
    let path = format!("/model/{SONNET}/converse");
    assert_eq!(t.signed_request(&path, false), expected);
    replay["messages"][1]["content"] = message["content"].clone();
    replay["stream"] = json!(true);
    let r = post(&replay).header(AUTH, TOKEN).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let data = events(&r.text().await.unwrap());
    assert_eq!(data.len(), 10);
    assert_eq!(
        data[1],
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}})
    );
    assert_eq!(
        data[2],
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":OPAQUE}})
    );
    assert_eq!(
        data[3],
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":SIG}})
    );
    assert_eq!(data[4], json!({"type":"content_block_stop","index":0}));
    assert_eq!(data[5]["index"], 1);
    assert_eq!(data[6]["delta"]["text"], "done");
    assert_eq!(
        data[8]["usage"],
        json!({"input_tokens":9,"output_tokens":4})
    );
    assert_eq!(data[9]["type"], "message_stop");
    assert_eq!(t.signed_request(&format!("{path}-stream"), true), golden());
    let stats = t.stats().await;
    assert_eq!(stats["completed"], 2);
    assert!(!stats.to_string().contains(OPAQUE) && !stats.to_string().contains(SIG));
    assert!(t.requests.try_recv().is_err());
}

#[tokio::test]
async fn malformed_replay_and_lossy_config_do_not_reach_provider() {
    let mut t = Test::setup(true, true, vec![plain_reply()]).await;
    let mut bad = vec![
        continuation(json!({"type":"redacted_thinking","data":"YWJjZA=="})),
        continuation(json!({"type":"thinking","thinking":OPAQUE})),
        continuation(json!({"type":"thinking","thinking":OPAQUE,"signature":""})),
        continuation(json!({"type":"thinking","thinking":OPAQUE,"signature":"A\nB"})),
        continuation(
            json!({"type":"thinking","thinking":OPAQUE,"signature":SIG,"extra":"unknown"}),
        ),
        continuation(json!({"type":"thinking","thinking":"x".repeat(1_048_577),"signature":SIG})),
    ];
    for (k, v) in [
        ("model", json!("claude-local")),
        ("model", json!("untrusted")),
        ("thinking", json!({"type":"enabled","budget_tokens":1023})),
        ("thinking", json!({"type":"enabled","budget_tokens":2048})),
        (
            "thinking",
            json!({"type":"enabled","budget_tokens":1024,"display":"updates"}),
        ),
        ("thinking", json!({"type":"adaptive","unknown":1})),
        ("thinking", json!({"type":"disabled"})),
        ("temperature", json!(0.5)),
        ("tool_choice", json!({"type":"any"})),
        ("max_tokens", json!(64_001)),
    ] {
        let mut req = continuation(block());
        req[k] = v;
        bad.push(req);
    }
    let mut wrong_role = input();
    wrong_role["messages"][0]["content"] = json!([block()]);
    bad.push(wrong_role);
    let mut no_config = continuation(block());
    no_config.as_object_mut().unwrap().remove("thinking");
    bad.push(no_config);
    for blocks in [
        json!([{"type":"text","text":"x"},block()]),
        json!([block(), block()]),
        json!([{"type":"tool_use","id":"t1","name":"lookup","input":{}}]),
    ] {
        let mut req = continuation(block());
        req["messages"][1]["content"] = blocks;
        bad.push(req);
    }
    for req in bad {
        let r = t.post(req).send().await.unwrap();
        assert_eq!(r.status(), BAD);
        let text = r.text().await.unwrap();
        assert!(!text.contains(OPAQUE) && !text.contains(SIG));
    }
    assert!(t.requests.try_recv().is_err());
    let mut adaptive = input();
    adaptive["thinking"] = json!({"type":"adaptive"});
    assert_eq!(
        t.post(adaptive).send().await.unwrap().status(),
        StatusCode::OK
    );
    let sent = t.signed_request(&format!("/model/{SONNET}/converse"), false);
    assert_eq!(
        sent["additionalModelRequestFields"],
        json!({"thinking":{"type":"adaptive"}})
    );
}

#[tokio::test]
async fn unsigned_never_emitted_and_invalid_prefixes_fail_closed() {
    let unsigned = reply(
        json!([{"reasoningContent":{"reasoningText":{"text":OPAQUE}}},{"text":"done"}]),
        "end_turn",
    );
    let invalid = reply(json!([{"text":"done"},wire_block()]), "end_turn");
    let unsolicited = reply(json!([wire_block()]), "end_turn");
    let redacted = reply(
        json!([{"reasoningContent":{"redactedContent":OPAQUE}}]),
        "end_turn",
    );
    let mut replies = vec![
        unsigned,
        invalid,
        unsolicited,
        redacted,
        with_prefix(delta(json!({"text":OPAQUE}))),
    ];
    let bad = [
        delta(json!({"redactedContent":OPAQUE})),
        delta(json!({"signature":SIG,"text":OPAQUE})),
        [
            delta(json!({"signature":SIG})),
            delta(json!({"signature":SIG})),
        ]
        .concat(),
        [
            delta(json!({"text":OPAQUE})),
            frame(
                "contentBlockDelta",
                json!({"contentBlockIndex":0,"delta":{"text":"mixed"}}),
            ),
        ]
        .concat(),
        [
            delta(json!({"text":OPAQUE})),
            frame("contentBlockStop", json!({"contentBlockIndex":1})),
        ]
        .concat(),
        [
            delta(json!({"text":OPAQUE})),
            frame("messageStop", json!({"stopReason":"end_turn"})),
        ]
        .concat(),
        frame(
            "contentBlockDelta",
            json!({"contentBlockIndex":1,"delta":{"reasoningContent":{"text":OPAQUE}}}),
        ),
    ];
    let n = bad.len();
    replies.extend(bad.into_iter().map(with_prefix));
    let mut t = Test::setup(true, true, replies).await;
    let path = format!("/model/{SONNET}/converse");
    let r = t.post(input()).send().await.unwrap();
    let m: Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(m["content"], json!([{"type":"text","text":"done"}]));
    t.signed_request(&path, false);
    for req in [input(), simple(), input()] {
        let r = t.post(req).send().await.unwrap();
        assert_eq!(r.status(), UPSTREAM);
        let text = r.text().await.unwrap();
        assert!(!text.contains(OPAQUE) && !text.contains(SIG));
        t.signed_request(&path, false);
    }
    let mut req = input();
    req["stream"] = json!(true);
    for i in 0..=n {
        let text = t
            .post(req.clone())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!text.contains(OPAQUE) && !text.contains(SIG));
        let data = events(&text);
        if i == 0 {
            assert_eq!(data[1]["content_block"]["type"], "text");
            assert_eq!(data[1]["index"], 0);
            assert_eq!(data[2]["delta"]["text"], "done");
            assert_eq!(data.last().unwrap()["type"], "message_stop");
        } else {
            assert_eq!(data.last().unwrap()["type"], "error");
            assert!(!text.contains("event: message_stop"));
        }
        t.signed_request(&format!("{path}-stream"), true);
    }
    let stats = t.stats().await;
    assert_eq!(stats["failed"], 3 + n);
    // Completed counts all finalized calls. Only successful ones add usage.
    assert_eq!(stats["completed"], 5 + n);
    assert_eq!(stats["input_tokens"], 18);
    assert_eq!(stats["output_tokens"], 8);
}

#[test]
fn locked_catalog_accepts_only_unchanged_budgets_and_modes() {
    let mut n = 0;
    for (id, regions, adaptive) in [
        ("claude-sonnet-4-6", "- global us eu au jp", true),
        ("claude-opus-4-6-v1", "- global us eu au", true),
        (
            "claude-haiku-4-5-20251001-v1:0",
            "- global us eu au jp apac",
            false,
        ),
        (
            "claude-sonnet-4-5-20250929-v1:0",
            "- global us eu au jp us-gov",
            false,
        ),
        ("claude-opus-4-5-20251101-v1:0", "- global us eu", false),
    ] {
        for prefix in regions.split_whitespace() {
            let region = if prefix == "-" {
                String::new()
            } else {
                format!("{prefix}.")
            };
            let model = format!("{region}anthropic.{id}");
            let mut req = continuation(block());
            let mut expected = golden();
            assert_eq!(converse::request(&req, &model).unwrap(), expected);
            n += 1;
            req["thinking"] = json!({"type":"adaptive"});
            expected["additionalModelRequestFields"]["thinking"] = req["thinking"].clone();
            if adaptive {
                assert_eq!(converse::request(&req, &model).unwrap(), expected);
                n += 1;
            } else {
                assert!(converse::request(&req, &model).is_none());
            }
        }
    }
    assert_eq!(n, 40);
    for model in [
        PROFILE,
        "unknown.anthropic.claude-sonnet-4-6",
        "global.anthropic.claude-opus-4-7",
        "global.anthropic.claude-sonnet-4-6-extra",
    ] {
        assert!(converse::request(&input(), model).is_none());
    }
}

#[test]
fn split_blocks_are_bounded_and_emit_nothing_before_close() {
    let mut state = MessageStream::new("local".into(), Wire::Converse, true);
    state
        .translate("messageStart", json!({"role":"assistant"}))
        .unwrap();
    let piece = |s: &str| json!({"contentBlockIndex":0,"delta":{"reasoningContent":{"text":s}}});
    for _ in 0..2 {
        assert!(state
            .translate("contentBlockDelta", piece(&"x".repeat(524_288)))
            .unwrap()
            .is_empty());
    }
    assert!(state.translate("contentBlockDelta", piece("x")).is_none());
    let mut state = MessageStream::new("local".into(), Wire::Converse, true);
    state
        .translate("messageStart", json!({"role":"assistant"}))
        .unwrap();
    assert!(state
        .translate(
            "contentBlockStart",
            json!({"contentBlockIndex":0,"start":{"reasoningContent":{"text":OPAQUE}}})
        )
        .unwrap()
        .is_empty());
    assert!(state
        .translate(
            "contentBlockDelta",
            json!({"contentBlockIndex":0,"delta":{"reasoningContent":{"signature":SIG}}})
        )
        .unwrap()
        .is_empty());
    let events = state
        .translate("contentBlockStop", json!({"contentBlockIndex":0}))
        .unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[1]["delta"]["thinking"], OPAQUE);
    assert_eq!(events[2]["delta"]["signature"], SIG);
    assert!(state
        .translate("contentBlockDelta", piece("duplicate"))
        .is_none());
}
