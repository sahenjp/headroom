//! Two real loopback sockets, no model credentials. Fixture shapes follow
//! af9f752/tests/test_ccr_batch_processor.py and test_ccr_response_handler.py.
use super::*;
use tokio::time::{timeout, Duration};

fn configure(base: &str, rounds: &str) {
    std::env::set_var("GEMINI_TARGET_API_URL", base);
    std::env::set_var("HEADROOM_PROXY_TOKEN", "fake-listener-token");
    std::env::set_var("NO_PROXY", "127.0.0.1");
    std::env::remove_var("HEADROOM_ALLOW_PRIVATE_UPSTREAM");
    std::env::remove_var("HEADROOM_STATELESS");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_WIRE_046");
    std::env::set_var("HEADROOM_GEMINI_BATCH_CONTINUATION", "1");
    std::env::set_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS", rounds);
}

fn candidate(parts: Value) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]})
}

fn create(rows: Value) -> String {
    json!({"batch":{"input_config":{"requests":{"requests":rows}}}}).to_string()
}

fn result(rows: Value) -> Value {
    json!({"name":NAME,"done":true,"metadata":{"state":"SUCCEEDED","model":MODEL},
        "response":{"responses":rows}})
}

fn key_response(key: &str, parts: Value) -> Value {
    json!({"metadata":{"key":key},"response":candidate(parts)})
}

fn pause(provider: &Provider) -> (Arc<Notify>, Arc<Notify>) {
    let pair = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    provider.lock().unwrap().pause = Some(pair.clone());
    pair
}

fn queue(provider: &Provider, answers: &[Value]) {
    provider.lock().unwrap().answers = answers
        .iter()
        .map(|v| (StatusCode::OK, v.to_string()))
        .collect();
}

fn start_poll(app: &Proxy) -> JoinHandle<String> {
    let request = app.poll();
    tokio::spawn(async move {
        request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
    })
}

const WAIT: Duration = Duration::from_secs(12);

#[tokio::test]
async fn native_200_record_input_preserves_each_upstream_tool_profile() {
    let _settings = SETTINGS.lock().await;
    let items: Vec<_> = (0..200).map(|i| format!(
        "Record {i}: amount={}, owner=account-{i}, unique source information with a detailed transaction description.", i*13
    )).collect();
    let text = serde_json::to_string_pretty(&items).unwrap();
    let status = result(json!([key_response(
        "request",
        json!([{
            "functionCall":{"name":"headroom_retrieve","args":{"hash":ccr_hash(&text)}}
        }])
    )]));
    let wire = status.to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    // Explicit opt-out keeps the original 24-hex and exact-text contract.
    std::env::set_var("HEADROOM_GEMINI_BATCH_WIRE_046", "0");
    let request = |tools: &Value| {
        create(json!([{"metadata":{"key":"request"},"request":{
            "contents":[{"role":"user","parts":[{"text":text}]}],"tools":tools
        }}]))
    };
    let original = request(&json!([]));
    for enabled in [false, true] {
        if enabled {
            std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
            std::env::set_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS", "4");
        }
        let app = Proxy::start(false, false, None).await;
        assert_eq!(app.create(&original).await, ACCEPTED);
        assert_eq!(take(&provider)[0].data, original.as_bytes());
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    std::env::set_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS", "3");
    let siblings = json!([{"googleSearch":{}},{"codeExecution":{}}]);
    let mut functions = siblings.clone();
    functions.as_array_mut().unwrap().insert(
        0,
        json!({"functionDeclarations":[
            {"name":"lookup","description":"Look up one record.","parameters":{"type":"OBJECT"}}
        ]}),
    );
    for tools in [functions, siblings, json!([])] {
        let app = Proxy::start(false, false, None).await;
        assert_eq!(app.create(&request(&tools)).await, ACCEPTED);
        let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
        let row = &sent["batch"]["input_config"]["requests"]["requests"][0]["request"];
        let wire_text = row["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(wire_text.contains(&ccr_hash(&text)));
        assert_eq!(
            serde_json::from_str::<Vec<String>>(wire_text)
                .unwrap()
                .len(),
            13
        );
        let effective = row["tools"].as_array().unwrap();
        for tool in tools.as_array().unwrap() {
            if let Some(decls) = tool.get("functionDeclarations") {
                assert_eq!(effective[0]["functionDeclarations"][0], decls[0]);
            } else {
                assert!(effective.contains(tool));
            }
        }
        assert_eq!(
            effective
                .iter()
                .filter_map(|tool| tool["functionDeclarations"].as_array())
                .flatten()
                .filter(|d| d["name"] == "headroom_retrieve")
                .count(),
            1
        );
        assert!(start_poll(&app).await.unwrap().contains("Restored."));
        let calls = take(&provider);
        assert_eq!(calls.len(), 2);
        let replay: Value = serde_json::from_slice(&calls[1].data).unwrap();
        assert_eq!(replay["tools"], row["tools"]);
        let recovery = &replay["contents"][2]["parts"][0]["functionResponse"];
        assert_eq!(recovery["response"]["original_content"], text);
        assert_eq!(recovery["response"]["original_item_count"], 200);
        assert!(recovery.get("id").is_none());
        assert!(!replay.to_string().contains(KEY));
    }
    server.abort();
}

#[tokio::test]
async fn one_flight_for_concurrent_polls_and_three_rounds_bound_to_the_correct_row() {
    let _settings = SETTINGS.lock().await;
    let (a, b, c, d) = (
        source("light"),
        source("dark"),
        source("yellow"),
        source("green"),
    );
    let original = create(json!([
        row("failed", &c, &d),
        row("error", "plain", "plain"),
        row("main", &a, &b),
        row("mixed", &c, &d),
        row("cross", &c, &d)
    ]));
    let first = json!([{"text":"Retrieving."},call("one",&b),call("two",&a),call("repeat",&b)]);
    let second = json!([call("three", &a)]);
    let third = json!([call("four", &b)]);
    let status = result(json!([
        key_response("main",first.clone()),
        {"metadata":{"key":"error"},"error":{"code":13,"message":"Keep this error"}},
        key_response("mixed",json!([call("other",&c),{"functionCall":{"name":"lookup","args":{}}}])),
        key_response("cross",json!([call("cross-row",&a)])),
        key_response("failed",json!([call("retry",&c)]))
    ]));
    let wire = serde_json::to_string_pretty(&status)
        .unwrap()
        .replace("Keep", r#"\u004beep"#);
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    let app = Proxy::start(false, false, None).await;
    assert_eq!(app.create(&original).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    queue(
        &provider,
        &[
            candidate(second.clone()),
            candidate(third.clone()),
            serde_json::from_str(FINAL).unwrap(),
            candidate(json!([call("failed-later", &d)])),
        ],
    );
    provider
        .lock()
        .unwrap()
        .answers
        .push_back((StatusCode::BAD_GATEWAY, "failed".into()));
    let (started, release) = pause(&provider);
    let mut pending = vec![start_poll(&app)];
    timeout(WAIT, started.notified()).await.unwrap();
    // Deliberately overlap the others while the first billable POST is in flight.
    pending.extend((0..7).map(|_| start_poll(&app)));
    let changed = provider.lock().unwrap().changed.clone();
    timeout(WAIT, async {
        while provider
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|c| c.method == Method::GET)
            .count()
            < 8
        {
            changed.notified().await;
        }
    })
    .await
    .unwrap();
    release.notify_one();
    let mut expected = status.clone();
    expected["response"]["responses"][0]["response"] = serde_json::from_str(FINAL).unwrap();
    let mut received = None;
    for poll in pending {
        let raw = timeout(WAIT, poll).await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), expected);
        assert!(raw.contains(r#"\u004beep this error"#));
        assert_eq!(received.get_or_insert(raw.clone()), &raw);
    }
    let posts: Vec<_> = take(&provider)
        .into_iter()
        .filter(|c| c.method == Method::POST)
        .collect();
    assert_eq!(
        posts.len(),
        5,
        "three rounds for main; two for failed; none for siblings"
    );
    let transcripts: Vec<Value> = posts
        .iter()
        .map(|request| {
            assert_eq!(
                request.uri,
                "/operator/v1beta/models/gemini-2.5-flash:generateContent"
            );
            assert_eq!(request.headers["x-goog-api-key"], KEY);
            serde_json::from_slice(&request.data).unwrap()
        })
        .collect();
    for (idx, parts) in [first, second, third].iter().enumerate() {
        let body = &transcripts[idx];
        assert_eq!(
            body["tools"],
            sent["batch"]["input_config"]["requests"]["requests"][2]["request"]["tools"]
        );
        let messages = body["contents"].as_array().unwrap();
        let offset = 9 + 2 * idx;
        assert_eq!(messages.len(), offset + 2);
        if idx > 0 {
            assert_eq!(
                &messages[..offset],
                transcripts[idx - 1]["contents"].as_array().unwrap()
            );
        }
        assert_eq!(messages[offset], json!({"role":"model","parts":parts}));
        assert_eq!(messages[offset + 1]["role"], "user");
        let answers = messages[offset + 1]["parts"].as_array().unwrap();
        let calls = parts
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part.get("functionCall"));
        assert_eq!(answers.len(), calls.clone().count());
        for (answer, call) in answers.iter().zip(calls) {
            let reply = &answer["functionResponse"];
            assert_eq!(reply["id"], call["id"]);
            assert_eq!(reply["response"]["hash"], call["args"]["hash"]);
            assert_eq!(
                reply["response"]["original_content"],
                if call["args"]["hash"] == ccr_hash(&a) {
                    a.as_str()
                } else {
                    b.as_str()
                }
            );
        }
        assert!(!body.to_string().contains(&c));
    }
    assert_eq!(
        transcripts[3]["contents"][10]["parts"][0]["functionResponse"]["response"]
            ["original_content"],
        c
    );
    assert_eq!(
        transcripts[4]["contents"][12]["parts"][0]["functionResponse"]["response"]
            ["original_content"],
        d
    );
    assert_eq!(
        app.state
            .metrics
            .get("headroom_gemini_continuation_attempts_total"),
        5
    );
    assert_eq!(
        app.state
            .metrics
            .get("headroom_gemini_batches_continued_total"),
        1
    );
    assert_eq!(
        app.state
            .metrics
            .get("headroom_gemini_batch_cache_hits_total"),
        7
    );

    // Cache hits always require a fresh successful poll of the right scope,
    // keyed source result and model. Carrier metadata/order may change.
    verify_passthrough(
        app.request(Method::GET, POLL)
            .header("x-goog-api-key", "another"),
        &wire,
        &provider,
    )
    .await;
    let mut wrong = status.clone();
    wrong["response"]["responses"][0]["response"] = candidate(json!([call("new", &a)]));
    let wrong = wrong.to_string();
    provider.lock().unwrap().result = wrong.clone();
    verify_passthrough(app.poll(), &wrong, &provider).await;
    let mut refreshed = status;
    refreshed["response"]["responses"]
        .as_array_mut()
        .unwrap()
        .reverse();
    refreshed["metadata"]["updateTime"] = json!("later");
    provider.lock().unwrap().result = refreshed.to_string();
    refreshed["response"]["responses"][4]["response"] = serde_json::from_str(FINAL).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&start_poll(&app).await.unwrap()).unwrap(),
        refreshed
    );
    assert_eq!(take(&provider).len(), 1);
    server.abort();
}

#[tokio::test]
async fn cap_rate_and_invalid_followups_keep_the_exact_original_and_do_not_retry() {
    let _settings = SETTINGS.lock().await;
    let (a, b) = (source("first"), source("last"));
    let body = create(json!([row("main", &a, &b)]));
    let wire = serde_json::to_string_pretty(&result(json!([key_response(
        "main",
        json!([call("init", &a)])
    )])))
    .unwrap();
    let (base, provider, server) = start_mock(&wire).await;
    let again = candidate(json!([call("again", &a)]));
    let mut wrong = again.clone();
    wrong["modelVersion"] = json!("gemini-another");
    for (rounds, rpm, reply, count) in [
        ("2", None, again.clone(), 2),
        ("3", None, again.clone(), 3),
        ("3", Some(1), again.clone(), 1),
        ("3", None, wrong, 1),
        (
            "3",
            None,
            candidate(json!([call("invalid", &source("unknown"))])),
            1,
        ),
        (
            "3",
            None,
            candidate(json!([call("mixed",&b),{"functionCall":{"name":"lookup"}}])),
            1,
        ),
    ] {
        configure(&base, rounds);
        let app = Proxy::start(false, false, rpm).await;
        assert_eq!(app.create(&body).await, ACCEPTED);
        take(&provider);
        queue(&provider, &[reply, again.clone(), again.clone()]);
        assert_eq!(start_poll(&app).await.unwrap(), wire);
        assert_eq!(take(&provider).len(), count + 1);
        verify_passthrough(app.poll(), &wire, &provider).await;
        assert_eq!(
            app.state.metrics.get("headroom_rate_limited_total"),
            u64::from(rpm.is_some())
        );
    }
    server.abort();
}

#[tokio::test]
async fn budget_or_cancellation_between_turns_stops_the_next_post() {
    use headroom_proxy::budget::{Budget, BudgetPeriod};
    use headroom_store::ledger::SavingsEvent;
    let _settings = SETTINGS.lock().await;
    let (a, b) = (source("first"), source("second"));
    let body = create(json!([row("main", &a, &b)]));
    let wire = result(json!([key_response("main", json!([call("init", &a)]))])).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    let dir = std::env::temp_dir().join(format!(
        "headroom-gemini-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let ledger = dir.join("test.jsonl");
    for cancel in [false, true] {
        let app = Proxy::with_limits(
            false,
            false,
            None,
            (!cancel).then_some(Budget {
                limit_usd: 1.0,
                period: BudgetPeriod::Hourly,
            }),
            ledger.clone(),
        )
        .await;
        assert_eq!(app.create(&body).await, ACCEPTED);
        take(&provider);
        queue(&provider, &[candidate(json!([call("second", &b)]))]);
        let (started, release) = pause(&provider);
        let first = start_poll(&app);
        timeout(WAIT, started.notified()).await.unwrap();
        if cancel {
            let response = app
                .request(Method::DELETE, POLL)
                .header("x-goog-api-key", KEY)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        } else {
            // Another request exhausted the existing proxy ledger while the
            // first POST was in flight. Round two must re-check it.
            let mut ev = SavingsEvent::new_proxy(MODEL, "synthetic", 1000, 10);
            ev.cost_usd = 2.0;
            app.state.ledger.record(&ev);
        }
        release.notify_one();
        assert_eq!(timeout(WAIT, first).await.unwrap().unwrap(), wire);
        assert_eq!(
            take(&provider)
                .iter()
                .filter(|c| c.method == Method::POST)
                .count(),
            1
        );
        verify_passthrough(app.poll(), &wire, &provider).await;
        assert_eq!(
            app.state.metrics.get("headroom_budget_exceeded_total"),
            u64::from(!cancel)
        );
    }
    std::fs::remove_file(ledger).unwrap();
    std::fs::remove_dir(dir).unwrap();
    server.abort();
}

#[path = "wire_046.rs"]
mod wire_046;
