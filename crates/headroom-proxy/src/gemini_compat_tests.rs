use super::*;
use crate::server::ProxyConfig;

fn state() -> ProxyState {
    ProxyState::new(ProxyConfig {
        stateless: true,
        cache_mode: false,
        ..ProxyConfig::default()
    })
}

#[test]
fn pinned_route_matrix() {
    // Extracted method/path pairs, with example variables substituted, from
    // headroom/providers/route_specs.py@af9f752, lines 44-70 and 136-200.
    let cases = [
        (Method::GET, "/v1beta/models", Operation::Passthrough),
        (
            Method::GET,
            "/v1beta/models/gemini-1.5-pro-latest",
            Operation::Passthrough,
        ),
        (
            Method::POST,
            "/v1beta/models/gemini-1.5-pro-latest:embedContent",
            Operation::Passthrough,
        ),
        (
            Method::POST,
            "/v1beta/models/gemini-1.5-pro-latest:batchEmbedContents",
            Operation::Passthrough,
        ),
        (
            Method::POST,
            "/v1beta/cachedContents",
            Operation::Passthrough,
        ),
        (
            Method::GET,
            "/v1beta/cachedContents",
            Operation::Passthrough,
        ),
        (
            Method::GET,
            "/v1beta/cachedContents/c1",
            Operation::Passthrough,
        ),
        (
            Method::DELETE,
            "/v1beta/cachedContents/c1",
            Operation::Passthrough,
        ),
        (
            Method::POST,
            "/v1beta/models/gemini-1.5-pro-latest:generateContent",
            Operation::Generate,
        ),
        (
            Method::POST,
            "/v1beta/models/gemini-1.5-pro-latest:streamGenerateContent",
            Operation::Stream,
        ),
        (
            Method::POST,
            "/v1beta/models/gemini-1.5-pro-latest:countTokens",
            Operation::Count,
        ),
        (
            Method::POST,
            "/v1beta/models/gemini-1.5-pro-latest:batchGenerateContent",
            Operation::Batch,
        ),
        (Method::GET, "/v1beta/batches/b1", Operation::Passthrough),
        (
            Method::POST,
            "/v1beta/batches/b1:cancel",
            Operation::Passthrough,
        ),
        (Method::DELETE, "/v1beta/batches/b1", Operation::Passthrough),
        (
            Method::POST,
            "/v1internal:streamGenerateContent",
            Operation::Stream,
        ),
        (
            Method::POST,
            "/v1/v1internal:streamGenerateContent",
            Operation::Stream,
        ),
    ];
    assert_eq!(cases.len(), 17);
    for (method, path, op) in cases {
        let route = route(&method, path).unwrap();
        assert!(route.op == op, "{method} {path}");
        assert_eq!(
            route.provider == Provider::CloudCode,
            path.contains("v1internal:")
        );
    }
    for unrelated in [
        "/v1/messages",
        "/v1/models",
        "/v1/batches",
        "/v1beta/models2",
        "/v1/chat/completions",
        "/v1/projects/id/locations/us/publishers/anthropic/models/p:generateContent",
    ] {
        assert!(route(&Method::POST, unrelated).is_none(), "{unrelated}");
    }
}

#[test]
fn stream_aliases_preserve_unrelated_query_bytes() {
    for (from, to) in [
        (
            "/v1beta/models/gemini-pro:generateContent?k=a%2Fb&%61lt=sse&k=2",
            "/v1beta/models/gemini-pro:streamGenerateContent?k=a%2Fb&k=2&alt=sse",
        ),
        (
            "/v1beta/models/gemini-pro:streamGenerateContent?alt=foo&key=fake%2Btoken&%61lt=json",
            "/v1beta/models/gemini-pro:streamGenerateContent?key=fake%2Btoken&alt=sse",
        ),
        (
            "/v1beta/models/gemini-pro:generateContent?alt=sse&alt=json",
            "/v1beta/models/gemini-pro:generateContent?alt=sse&alt=json",
        ),
        (
            "/v1beta/models/x:streamGenerateContent",
            "/v1beta/models/x:streamGenerateContent?alt=sse",
        ),
        (
            "/v1/v1internal:streamGenerateContent?x=y",
            "/v1internal:streamGenerateContent?x=y",
        ),
        (
            "/v1/v1internal:loadCodeAssist?x=y",
            "/v1internal:loadCodeAssist?x=y",
        ),
        (
            "/v1beta/models/x:countTokens?alt=sse",
            "/v1beta/models/x:countTokens?alt=sse",
        ),
    ] {
        assert_eq!(
            upstream_path(route(&Method::POST, from).unwrap(), from, GEMINI),
            to
        );
    }
    let model = "/v1beta/models/gemini-pro:generateContent";
    let r = route(&Method::POST, model).unwrap();
    assert_eq!(
        upstream_path(r, model, "https://gw.invalid/v1beta"),
        "/models/gemini-pro:generateContent"
    );
    assert_eq!(upstream_path(r, model, "https://v1beta"), model);
}

#[test]
fn provider_separation_and_configured_targets() {
    let path =
        "/v1beta1/projects/foo/locations/eu/publishers/google/models/gemini-2.0-flash:countTokens";
    let r = route(&Method::POST, path).unwrap();
    assert!(r.provider == Provider::Vertex("eu"));
    assert!(r.op == Operation::Count);
    assert_eq!(upstream_path(r, path, VERTEX), path);
    assert_eq!(
        vertex_base("asia-northeast1", VERTEX_DEFAULT),
        "https://asia-northeast1-aiplatform.googleapis.com"
    );
    assert_eq!(
        vertex_base("eu", VERTEX_DEFAULT),
        "https://aiplatform.eu.rep.googleapis.com"
    );
    assert_eq!(
        vertex_base("us", "https://proxy.invalid/gateway"),
        "https://proxy.invalid/gateway"
    );
    for bad in [
        "",
        "global",
        "-bad",
        "us--central1",
        "us-X",
        "host.invalid",
        "usa%2Ffoo",
    ] {
        assert_eq!(vertex_base(bad, VERTEX_DEFAULT), VERTEX);
    }
    assert_eq!(
        normalize_base("https://proxy.invalid/other/v1/").unwrap(),
        "https://proxy.invalid/other"
    );
    assert_eq!(normalize_base("https://v1/").unwrap(), "https://v1");
    for bad in [
        "ftp://test.invalid",
        "http://gateway.invalid",
        "https://user@test.invalid",
        "https://test.invalid?key=x",
        "https://test.invalid#frag",
    ] {
        assert!(normalize_base(bad).is_none());
    }
    let mut headers = HeaderMap::new();
    assert!(!daily_client(
        &headers,
        Some(&json!({"model":"gemini-3.1-pro-high"}))
    ));
    assert!(daily_client(
        &headers,
        Some(&json!({"requestType":"agent"}))
    ));
    assert!(daily_client(
        &headers,
        Some(&json!({"userAgent":"AntiGravity"}))
    ));
    headers.insert("user-agent", HeaderValue::from_static("Antigravity/1"));
    assert!(daily_client(&headers, None));
}

fn records() -> String {
    serde_json::to_string(
        &(0..120)
            .map(|id| json!({"identifier":id,"region_name":"somewhere","encoded_value":id*20}))
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

fn batch_fixture() -> Value {
    // Interleaved call/result fixture from tests/test_proxy_handlers_batch.py
    // @af9f752:1532-1543. Exercise actual shortening next to that sequence.
    let interleaved = json!([{"role":"user","parts":[{"text":"What's the weather in Paris?"}]},{"role":"model","parts":[{"functionCall":{"name":"get_weather","args":{"city":"Paris"}}}]},{"role":"user","parts":[{"functionResponse":{"name":"get_weather","response":{"temp_c":18}}}]},{"role":"model","parts":[{"text":"It's 18C and cloudy in Paris."}]}]);
    let mut history = interleaved.as_array().unwrap().clone();
    history.insert(0, json!({"role":"model","parts":[{"text":records()}]}));
    history.push(json!({"role":"user","parts":[{"text":"Keep this question."}]}));
    json!({"batch": {
        "display_name":"test",
        "input_config": {"requests":{"requests":[
            {"metadata":{"key":"r1"},"extra":"untouched","request":{
                "contents":history,"systemInstruction":{"parts":[{"text":"never rewrite me"},{"text":"or me"}]},
                "tools":[{"googleSearch":{}},{"codeExecution":{}},{"functionDeclarations":[{"name":"lookup"}]}],
                "generationConfig":{"temperature":0.25}
            }},
            {"metadata":{"key":"r2"},"request":{"contents":interleaved}},
            {"metadata":{"key":"r3"},"other":"preserve unknown row"}
        ]}}
    }})
}

#[test]
fn genuine_inline_batch_shape_shortens_history_without_losing_sibling_data() {
    for field in ["input_config", "inputConfig"] {
        let mut value = batch_fixture();
        if field == "inputConfig" {
            let input = value["batch"]
                .as_object_mut()
                .unwrap()
                .remove("input_config")
                .unwrap();
            value["batch"][field] = input;
        }
        let original = value.clone();
        let before = serde_json::to_vec(&value).unwrap().len();
        let (wire, summary) = optimize(
            &state(),
            &mut value,
            "gemini-pro",
            Operation::Batch,
            false,
            before,
        )
        .unwrap();
        assert!(summary.tokens_saved() > 0 && summary.ccr_hashes.is_empty());
        let mut output: Value = serde_json::from_slice(&wire).unwrap();
        let text = &mut output["batch"][field]["requests"]["requests"][0]["request"]["contents"][0]
            ["parts"][0]["text"];
        assert!(text.as_str().unwrap().len() < records().len());
        *text = Value::String(records());
        assert_eq!(output, original);
    }
}

#[test]
fn no_optimization_for_opaque_or_empty_batches() {
    for mut value in [
        json!({"batch":{"input_config":{"file_name":"files/in"}}}),
        json!({"batch":{"input_config":{"requests":{"requests":[]}}}}),
        json!({"batch":{"inputConfig":{},"input_config":{}}}),
        json!({"someOtherBatch":[{"role":"model","parts":[{"text":records()}]}]}),
    ] {
        let before = value.clone();
        assert!(optimize(
            &state(),
            &mut value,
            "x",
            Operation::Batch,
            false,
            usize::MAX
        )
        .is_none());
        assert_eq!(value, before);
    }
}

#[test]
fn preserves_user_system_and_every_part_of_mixed_or_opaque_turns() {
    let mut state = state();
    state.config.protect_recent = 0;
    let mut history = vec![
        json!({"role":"user","parts":[{"text":records()}]}),
        json!({"role":"system","parts":[{"text":records()}]}),
        json!({"parts":[{"text":records()}]}),
        json!({"role":"model","parts":[{"text":records(),"thoughtSignature":"signature"}]}),
        json!({"role":"model","parts":[{"text":records()}],"futureField":true}),
    ];
    for key in [
        "functionCall",
        "function_response",
        "inlineData",
        "file_data",
        "executableCode",
        "code_execution_result",
        "thought",
        "thought_signature",
        "unknown",
    ] {
        history.push(json!({"role":"model","parts":[{"text":records()},{(key):{}}]}));
    }
    let mut value = json!({"contents":history,"systemInstruction":{"parts":[{"text":records()}]}});
    let original = value.clone();
    assert!(optimize(
        &state,
        &mut value,
        "x",
        Operation::Generate,
        false,
        usize::MAX
    )
    .is_none());
    assert_eq!(value, original);
}

#[test]
fn frozen_and_recent_floor_and_cloudcode_wrapper() {
    let mut state = state();
    state.config.protect_recent = 1;
    state.config.frozen_message_count = 1;
    let turn = json!({"role":"model","parts":[{"text":records()}]});
    let mut value = json!({"project":"keep","request":{"contents":[turn,turn,turn]}});
    let before = value.clone();
    optimize(
        &state,
        &mut value,
        "gemini-pro",
        Operation::Stream,
        true,
        usize::MAX,
    )
    .unwrap();
    assert_ne!(value["request"]["contents"][1], turn);
    value["request"]["contents"][1] = turn;
    assert_eq!(value, before);
}
