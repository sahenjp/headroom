//! Pinned SmartCrusher wire option, real listener, real local upstream.
use super::*;
use headroom_core::ccr::ccr_hash12;

const WIRE: &str = "HEADROOM_GEMINI_BATCH_WIRE_046";

fn fixture() -> (Value, String, String) {
    let records: Vec<_> = (0..200).map(|i| format!(
        "Example {i}: amount={}, owner=record-{i}, unique warehouse reference and a description of the remaining synthetic inventory.", i*13
    )).collect();
    let text = serde_json::to_string_pretty(&records).unwrap();
    let compact = serde_json::to_string(&records).unwrap();
    let row = json!({"metadata":{"key":"fixture"},"request":{
        "contents":[{"role":"user","parts":[{"text":text}]}],"tools":[]
    }});
    (row, text, compact)
}

fn retrieve(hash: &str) -> Value {
    json!({"functionCall":{"name":"headroom_retrieve","args":{"hash":hash}}})
}

fn status(alias: &str) -> Value {
    result(json!([key_response("fixture", json!([retrieve(alias)]))]))
}

#[tokio::test]
async fn strict_shape_and_all_three_switches_are_required_and_others_keep_original_bytes() {
    let _settings = SETTINGS.lock().await;
    let (row, text, compact) = fixture();
    let wire = status(&ccr_hash12(&compact)).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    std::env::set_var(WIRE, "1");
    let original = create(json!([row]));
    // No opt-in to user arrays. A wire label alone cannot grant permission.
    let missing = Proxy::start(false, false, None).await;
    assert_eq!(missing.create(&original).await, ACCEPTED);
    assert_eq!(take(&provider)[0].data, original.as_bytes());
    verify_passthrough(missing.poll(), &wire, &provider).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_CONTINUATION");
    let no_cont = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_CONTINUATION", "1");
    for rejected in [
        no_cont,
        Proxy::start(true, false, None).await,
        Proxy::start(false, true, None).await,
    ] {
        assert_eq!(rejected.create(&original).await, ACCEPTED);
        assert_eq!(take(&provider)[0].data, original.as_bytes());
        verify_passthrough(rejected.poll(), &wire, &provider).await;
    }
    let app = Proxy::start(false, false, None).await;
    std::env::remove_var(WIRE);
    let mut other = row.clone();
    other["metadata"]["key"] = json!("other");
    let mut tools = row.clone();
    tools["request"]["tools"] = json!([{"googleSearch":{}}]);
    let mut system = row.clone();
    system["request"]["systemInstruction"] = json!({"parts":[{"text":"policy"}]});
    let mut embedded = row.clone();
    embedded["request"]["contents"][0]["parts"][0]["text"] =
        json!(text.replace("Example 2:", "<<ccr:abcdef123456>>"));
    let mut mixed = row.clone();
    mixed["request"]["contents"][0]["parts"]
        .as_array_mut()
        .unwrap()
        .push(json!({"text":"extra"}));
    let mut invalid = row.clone();
    invalid["request"]["contents"][0]["parts"][0]["text"] =
        json!(text.replace("Example 2:", r"\u003c\u003cccr:0123456789ab>>"));
    let mut role = row.clone();
    role["request"]["contents"][0]["role"] = json!("model");
    let mut model = row.clone();
    model["request"]["model"] = json!("gemini-other");
    for body in [
        create(json!([row, other])),
        create(json!([row, row])),
        create(json!([tools])),
        create(json!([system])),
        create(json!([embedded])),
        create(json!([invalid])),
        create(json!([mixed])),
        create(json!([role])),
        create(json!([model])),
        create(json!([super::super::row("many", &text, &text)])),
        original.replace("input_config", "inputConfig"),
        original.replace(r#""key":"fixture""#, r#""key":"other","key":"fixture""#),
        r#"{ "batch" : { "input_config" : {"file_name":"files/no-fetch"} } }"#.to_string(),
    ] {
        assert_ne!(body, original);
        assert_eq!(app.create(&body).await, ACCEPTED);
        let calls = take(&provider);
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].data.as_ref() == body.as_bytes(),
            "ineligible submission mutated"
        );
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    server.abort();
}

#[tokio::test]
async fn wire_only_binds_scope_model_row_and_concurrent_duplicate_polls() {
    let _settings = SETTINGS.lock().await;
    let (row, text, compact) = fixture();
    let alias = ccr_hash12(&compact);
    assert_eq!(alias, "bcd2b5fe73e3");
    let status = status(&alias);
    let wire = status.to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    std::env::set_var(WIRE, "1");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let app = Proxy::start(false, false, None).await;
    std::env::remove_var(WIRE);
    let original = create(json!([row]));
    assert_eq!(app.create(&original).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    let request = &sent["batch"]["input_config"]["requests"]["requests"][0]["request"];
    let reduced = request["contents"][0]["parts"][0]["text"].as_str().unwrap();
    assert_eq!(reduced.matches(&alias).count(), 1);
    assert!(!reduced.contains(&ccr_hash(&text)));
    assert_eq!(
        request["tools"][0]["functionDeclarations"][0]["description"]
            .as_str()
            .unwrap()
            .len(),
        153
    );
    let store = app.state.store.as_ref().unwrap();
    for key in [&alias, &ccr_hash(&text)] {
        assert!(
            store.retrieve(key).is_none(),
            "shared CCR storage not authorized"
        );
    }
    for denied in [
        app.request(Method::GET, POLL)
            .header("x-goog-api-key", "unrelated"),
        app.request(Method::GET, POLL)
            .header("authorization", format!("Bearer {KEY}")),
        app.request(Method::GET, &POLL.replace("/team/", "/other/"))
            .header("x-goog-api-key", KEY),
        app.request(Method::GET, &POLL.replace("run-1", "run-2"))
            .header("x-goog-api-key", KEY),
        app.poll().header("x-goog-user-project", "other"),
    ] {
        verify_passthrough(denied, &wire, &provider).await;
    }
    let duplicate = result(json!([key_response(
        "fixture",
        json!([retrieve(&alias), retrieve(&alias)])
    )]));
    for bad in [
        wire.replace("fixture", "wrong-row"),
        wire.replace(NAME, "batches/other"),
        wire.replace(MODEL, "gemini-other"),
        wire.replace(&alias, &ccr_hash(&text)),
        wire.replace(&alias, &alias[..11]),
        wire.replace(&alias, &format!("{alias}0")),
        duplicate.to_string(),
    ] {
        provider.lock().unwrap().result = bad.clone();
        verify_passthrough(app.poll(), &bad, &provider).await;
    }
    provider.lock().unwrap().result = wire.clone();
    let (started, release) = pause(&provider);
    let mut polls = vec![start_poll(&app)];
    timeout(WAIT, started.notified()).await.unwrap();
    polls.extend((0..7).map(|_| start_poll(&app)));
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
    polls.push(start_poll(&app));
    for poll in polls {
        let data = timeout(WAIT, poll).await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&data).unwrap(), expected);
    }
    let calls = take(&provider);
    let posts: Vec<_> = calls.iter().filter(|c| c.method == Method::POST).collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(calls.len(), 10);
    let replay: Value = serde_json::from_slice(&posts[0].data).unwrap();
    assert_eq!(replay["tools"], request["tools"]);
    assert_eq!(replay["contents"][0]["parts"][0]["text"], text);
    let response = &replay["contents"][2]["parts"][0]["functionResponse"]["response"];
    assert_eq!(
        response,
        &json!({"hash":alias,"original_content":compact,"original_item_count":0})
    );
    assert_eq!(posts[0].headers["x-goog-api-key"], KEY);
    assert!(!posts[0].headers.contains_key("x-headroom-token"));
    verify_passthrough(
        app.request(Method::GET, POLL)
            .header("x-goog-api-key", "wrong-owner"),
        &wire,
        &provider,
    )
    .await;
    // Reusing a provider name cannot bind a new request to an old cached result.
    assert_eq!(app.create(&original).await, ACCEPTED);
    take(&provider);
    verify_passthrough(app.poll(), &wire, &provider).await;
    server.abort();
}

fn native_row(key: &str, source: &str) -> Value {
    let parts: Vec<_> = source.lines().map(|s| json!({"text": s})).collect();
    json!({"metadata":{"key":key},"request":{
        "contents":[{"role":"user","parts":parts}],
        "systemInstruction":{"parts":[{"text":"Preserve."},{"text":key}]},
        "tools":[{"googleSearch":{}},{"functionDeclarations":[
            {"name":"lookup","description":"Look up a record.","parameters":{"type":"OBJECT"}}
        ]},{"codeExecution":{}}]
    }})
}

#[tokio::test]
async fn extended_rejects_ambiguous_submissions_as_an_entire_batch() {
    let _settings = SETTINGS.lock().await;
    let (_, text, compact) = fixture();
    let alias = ccr_hash12(&compact);
    let row = native_row("fixture", &text);
    let wire = status(&alias).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    let body = create(json!([row]));
    std::env::set_var(WIRE, "extended");
    let no_arrays = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_CONTINUATION");
    let no_cont = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_CONTINUATION", "1");
    std::env::set_var(WIRE, "extended ");
    let typo = Proxy::start(false, false, None).await;
    std::env::set_var(WIRE, "1");
    for rejected in [
        no_arrays,
        no_cont,
        typo,
        Proxy::start(false, false, None).await,
    ] {
        assert_eq!(rejected.create(&body).await, ACCEPTED);
        assert_eq!(take(&provider)[0].data.as_ref(), body.as_bytes());
        verify_passthrough(rejected.poll(), &wire, &provider).await;
    }
    std::env::set_var(WIRE, "extended");
    let app = Proxy::start(false, false, None).await;
    std::env::remove_var(WIRE);
    let mut image = row.clone();
    image["request"]["contents"][0]["parts"][1] = json!({"inlineData":{"data":"AA=="}});
    let mut mixed = native_row("other", &text.replace("Example", "Report"));
    mixed["request"]["systemInstruction"]["parts"][0]["thought"] = json!(true);
    let mut external = row.clone();
    external["request"]["tools"][0] = json!({"urlContext":{}});
    let mut duplicate_tool = row.clone();
    duplicate_tool["request"]["tools"][0] = json!({"codeExecution":{}});
    let mut reserved = row.clone();
    reserved["request"]["tools"][1]["functionDeclarations"][0]["name"] =
        json!("mcp__headroom__headroom_retrieve");
    let mut hidden = native_row("hidden", &text.replace("Example", "Report"));
    let hidden_alias = format!(r"\u{:04x}{}", alias.as_bytes()[0], &alias[1..]);
    hidden["request"]["contents"][0]["parts"][94]["text"] = json!(format!(
        r#"  "Record containing an ambiguous reference {hidden_alias}", "#
    ));
    for invalid in [
        create(json!([
            row,
            native_row("fixture", &text.replace("Example", "Report"))
        ])),
        create(json!([row, native_row("other", &compact)])), // same compact hash
        create(json!([row, hidden])),
        create(json!([row, mixed])),
        create(json!([image])),
        create(json!([external])),
        create(json!([duplicate_tool])),
        create(json!([reserved])),
        body.replace("fixture", " fixture"),
        body.replace(
            r#""input_config":"#,
            r#""display_name":123,"input_config":"#,
        ),
        body.replace(
            r#""input_config":"#,
            r#""display_name":"   ","input_config":"#,
        ),
        body.replace(r#""role":"user""#, r#""role":"model""#),
        body.replace(r#""role":"user""#, r#""role":null"#),
        body.replace("Preserve.", &alias),
        body.replace("Preserve.", "<<ccr:0123456789ab>>"),
        body.replace("functionDeclarations", "function_declarations"),
        body.replace("input_config", "inputConfig"),
    ] {
        assert_ne!(invalid, body);
        assert_eq!(app.create(&invalid).await, ACCEPTED);
        let sent = take(&provider);
        assert!(sent.len() == 1 && sent[0].data.as_ref() == invalid.as_bytes());
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    server.abort();
}

#[tokio::test]
async fn extended_preflights_all_aliases_before_sending_and_replays_reversed_rows_once() {
    let _settings = SETTINGS.lock().await;
    let (_, text, compact) = fixture();
    let (b_text, b_compact) = (
        text.replace("Example", "Report"),
        compact.replace("Example", "Report"),
    );
    let (a, b) = (ccr_hash12(&compact), ccr_hash12(&b_compact));
    let plain = json!({"metadata":{"key":"plain"},"request":{
        "contents":[{"role":"user","parts":[{"text":"Short."}]}]
    }});
    let body = create(json!([
        native_row("first", &text),
        plain,
        native_row("last", &b_text)
    ]));
    let mut signed = retrieve(&b);
    signed["functionCall"]["id"] = json!("call-1");
    signed["thoughtSignature"] = json!("opaque-signature");
    let success = result(json!([
        key_response("last", json!([signed])),
        key_response("plain", json!([{"text":"Preserve."}])),
        key_response("first", json!([retrieve(&a)]))
    ]));
    let wire = success.to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    std::env::set_var(WIRE, "extended");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let app = Proxy::start(false, false, None).await;
    std::env::remove_var(WIRE);
    assert_eq!(app.create(&body).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    let requests = &sent["batch"]["input_config"]["requests"]["requests"];
    assert_eq!(requests[1], plain);
    for (i, label) in [(0, &a), (2, &b)] {
        let request = &requests[i]["request"];
        assert!(request["contents"][0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains(label));
        assert_eq!(
            request["tools"][1]["functionDeclarations"][0]["name"],
            "lookup"
        );
        assert_eq!(
            request["tools"][1]["functionDeclarations"][1]["name"],
            "headroom_retrieve"
        );
        assert!(app.state.store.as_ref().unwrap().retrieve(label).is_none());
    }
    for denied in [
        app.poll().header("x-goog-api-key", "different"),
        app.poll().header("x-goog-user-project", "other"),
        app.request(Method::GET, &POLL.replace("team", "another"))
            .header("x-goog-api-key", KEY),
    ] {
        verify_passthrough(denied, &wire, &provider).await;
    }
    let mut wrong_plain = success.clone();
    wrong_plain["response"]["responses"][1] = key_response("plain", json!([retrieve(&a)]));
    let mut mixed = success.clone();
    mixed["response"]["responses"][2] = key_response(
        "first",
        json!([retrieve(&a), {"functionCall":{"name":"lookup"}}]),
    );
    let mut ambiguous = success.clone();
    let final_candidates = &mut ambiguous["response"]["responses"][2]["response"]["candidates"];
    let duplicate = final_candidates[0].clone();
    final_candidates.as_array_mut().unwrap().push(duplicate);
    for forged in [
        ambiguous.to_string(),
        wire.replace(&a, &b), // the first result is valid; do not spend before validating the last
        wire.replace(&b, &a),
        wire.replace("first", "last"),
        wire.replace("opaque-signature", ""),
        wire.replace("call-1", " "),
        wire.replace(MODEL, "gemini-other"),
        wire.replace("first", "unknown"),
        wrong_plain.to_string(),
        mixed.to_string(),
    ] {
        assert_ne!(forged, wire);
        provider.lock().unwrap().result = forged.clone();
        verify_passthrough(app.poll(), &forged, &provider).await;
    }
    provider.lock().unwrap().result = wire.clone();
    let again = candidate(json!([retrieve(&b)]));
    let finished_b = candidate(json!([{"text":"Last answer."}]));
    let finished_a = candidate(json!([{"text":"First answer."}]));
    queue(
        &provider,
        &[again.clone(), again, finished_b.clone(), finished_a.clone()],
    );
    let mut expected = success;
    expected["response"]["responses"][0]["response"] = finished_b;
    expected["response"]["responses"][2]["response"] = finished_a;
    let polls: Vec<_> = (0..8).map(|_| start_poll(&app)).collect();
    for poll in polls {
        let raw = timeout(WAIT, poll).await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), expected);
    }
    let posts: Vec<_> = take(&provider)
        .into_iter()
        .filter(|c| c.method == Method::POST)
        .collect();
    assert_eq!(posts.len(), 4);
    for (i, call) in posts.iter().enumerate() {
        let (idx, key, original, canonical) = if i < 3 {
            (2, "last", &b_text, &b_compact)
        } else {
            (0, "first", &text, &compact)
        };
        let replay: Value = serde_json::from_slice(&call.data).unwrap();
        assert_eq!(replay["tools"], requests[idx]["request"]["tools"]);
        assert_eq!(
            replay["systemInstruction"]["parts"],
            json!([{"text":format!("Preserve.\n{key}")}])
        );
        let history = replay["contents"].as_array().unwrap();
        assert_eq!(history[0]["parts"], json!([{"text":original}]));
        if i < 3 {
            assert_eq!(history[1]["parts"][0], signed);
            assert_eq!(history[2]["parts"][0]["functionResponse"]["id"], "call-1");
        }
        let recovered = &history.last().unwrap()["parts"][0]["functionResponse"]["response"];
        assert_eq!(
            recovered["original_content"].as_str(),
            Some(canonical.as_str())
        );
        assert_eq!(recovered["original_item_count"], 0);
        assert_eq!(call.headers["x-goog-api-key"], KEY);
        assert!(!call.headers.contains_key("x-headroom-token"));
    }
    verify_passthrough(
        app.poll().header("x-goog-api-key", "other"),
        &wire,
        &provider,
    )
    .await;
    server.abort();
}

#[tokio::test]
async fn extended_annotations_are_bounded_and_cannot_authorize_retrieval() {
    let _settings = SETTINGS.lock().await;
    let (mut row, text, compact) = fixture();
    let alias = ccr_hash12(&compact);
    let mut success = status(&alias);
    row["metadata"] = json!({"key":"fixture","test_label":"example","split":"test",
        "synthetic":true,"fold":9});
    success["response"]["responses"][0]["metadata"] = row["metadata"].clone();
    let wire = success.to_string();
    let body = create(json!([row]));
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    std::env::set_var(WIRE, "1");
    let strict = Proxy::start(false, false, None).await;
    assert_eq!(strict.create(&body).await, ACCEPTED);
    assert_eq!(take(&provider)[0].data.as_ref(), body.as_bytes());
    verify_passthrough(strict.poll(), &wire, &provider).await;

    std::env::set_var(WIRE, "extended");
    let app = Proxy::start(false, false, None).await;
    std::env::remove_var(WIRE);
    let mut malformed = vec![
        body.replace(r#""fold":9"#, r#""fold":1,"\u0066old":9"#),
        body.replace(
            r#""key":"fixture""#,
            r#""key":"other","\u006bey":"fixture""#,
        ),
        body.replace(r#""key":"fixture","#, ""),
    ];
    for attrs in [
        json!({"api_key":"synthetic-private"}),
        json!({"unknown":true}),
        json!({"label":"control","test_label":"control"}),
        json!({"label":alias}),
        json!({"label":"unrestricted"}),
        json!({"test_label":{"key":"fixture"}}),
        json!({"test_label":["example"]}),
        json!({"split":"TEST"}),
        json!({"fold":true}),
        json!({"fold":-1}),
        json!({"fold":10}),
        json!({"fold":1.5}),
        json!({"synthetic":1}),
    ] {
        let mut invalid = row.clone();
        invalid["metadata"] = attrs;
        invalid["metadata"]["key"] = json!("other");
        invalid["request"]["contents"][0]["parts"][0]["text"] =
            json!(text.replace("Example", "Report"));
        malformed.push(create(json!([row, invalid])));
    }
    for invalid in malformed {
        assert_ne!(invalid, body);
        assert_eq!(app.create(&invalid).await, ACCEPTED);
        let calls = take(&provider);
        assert!(calls.len() == 1 && calls[0].data.as_ref() == invalid.as_bytes());
        verify_passthrough(app.poll(), &wire, &provider).await;
    }

    assert_eq!(app.create(&body).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    let sent = &sent["batch"]["input_config"]["requests"]["requests"][0];
    assert_eq!(sent["metadata"], row["metadata"]);
    assert!(sent["request"].to_string().contains(&alias));
    for denied in [
        app.request(Method::GET, POLL)
            .header("x-goog-api-key", "other"),
        app.request(Method::GET, &POLL.replace("run-1", "run-2"))
            .header("x-goog-api-key", KEY),
    ] {
        verify_passthrough(denied, &wire, &provider).await;
    }
    let secret = wire.replace("test_label", "api_key");
    for bad in [
        secret.clone(),
        wire.replace("fixture", "other"),
        wire.replace("fixture", "example"),
        wire.replace(&alias, "example"),
        wire.replace(r#""fold":9"#, r#""fold":9,"fold":9"#),
        wire.replace(r#""fold":9"#, r#""fold":99"#),
    ] {
        assert_ne!(bad, wire);
        provider.lock().unwrap().result = bad.clone();
        verify_passthrough(app.poll(), &bad, &provider).await;
    }
    provider.lock().unwrap().result = wire.clone();
    let answer: Value = serde_json::from_str(FINAL).unwrap();
    success["response"]["responses"][0]["response"] = answer.clone();
    let result: Value = serde_json::from_str(&start_poll(&app).await.unwrap()).unwrap();
    assert_eq!(result, success);
    let calls = take(&provider);
    assert_eq!(calls.len(), 2);
    let replay: Value = serde_json::from_slice(&calls[1].data).unwrap();
    assert!(replay.get("metadata").is_none());
    assert!(!replay.to_string().contains("test_label"));
    assert_eq!(replay["contents"][0]["parts"][0]["text"], text);
    // Never authorize a cached substitution with an unsupported map. A
    // subsequent key-only reply must preserve the new provider envelope.
    provider.lock().unwrap().result = secret.clone();
    verify_passthrough(app.poll(), &secret, &provider).await;
    let mut missing = status(&alias);
    provider.lock().unwrap().result = missing.to_string();
    missing["response"]["responses"][0]["response"] = answer;
    let cached: Value = serde_json::from_str(&start_poll(&app).await.unwrap()).unwrap();
    assert_eq!(cached, missing);
    assert_eq!(take(&provider).len(), 1);
    server.abort();
}

#[tokio::test]
async fn two_switch_arrays_keep_consent_eligibility_and_row_scope() {
    let _settings = SETTINGS.lock().await;
    let (mut item, text, compact) = fixture();
    let alias = ccr_hash12(&compact);
    let full = ccr_hash(&text);
    let wire = status(&alias).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS");
    let only_cont = Proxy::start(false, false, None).await;
    std::env::remove_var("HEADROOM_GEMINI_BATCH_CONTINUATION");
    let neither = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let only_arrays = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_CONTINUATION", "1");
    let app = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS", "4");
    let invalid_cap = Proxy::start(false, false, None).await;
    std::env::remove_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS");
    let body = create(json!([item]));
    for refused in [
        neither,
        only_arrays,
        only_cont,
        invalid_cap,
        Proxy::start(true, false, None).await,
        Proxy::start(false, true, None).await,
    ] {
        assert_eq!(refused.create(&body).await, ACCEPTED);
        assert_eq!(take(&provider)[0].data, body.as_bytes());
        verify_passthrough(refused.poll(), &wire, &provider).await;
    }
    let mut sibling = item.clone();
    sibling["metadata"]["key"] = json!("other");
    sibling["request"]["contents"][0]["parts"][0]["text"] = json!(compact);
    let duplicate_alias = create(json!([item, sibling]));
    sibling["request"]["contents"][0]["parts"][0]["text"] = json!(r#"["short"]"#);
    for refused in [
        duplicate_alias,
        create(json!([item, sibling])),
        create(json!([native_row("fixture", &text)])),
        body.replace(
            r#""key":"fixture""#,
            r#""key":"fixture","api_key":"synthetic""#,
        ),
        body.replace("input_config", "inputConfig"),
        body.replace("Example 1:", "<<ccr:abcdef123456>>"),
    ] {
        assert_ne!(refused, body);
        assert_eq!(app.create(&refused).await, ACCEPTED);
        assert_eq!(take(&provider)[0].data.as_ref(), refused.as_bytes());
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    item["metadata"]["synthetic"] = json!(true);
    item["request"]["contents"][0]
        .as_object_mut()
        .unwrap()
        .remove("role");
    let body = create(json!([item]));
    assert_eq!(app.create(&body).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    let request = &sent["batch"]["input_config"]["requests"]["requests"][0]["request"];
    let turn = &request["contents"][0];
    assert_eq!(turn["role"], "user");
    let reduced = turn["parts"][0]["text"].as_str().unwrap();
    assert_eq!(reduced.matches(&alias).count(), 1);
    assert!(!reduced.contains(&full));
    for key in [&alias, &full] {
        assert!(app.state.store.as_ref().unwrap().retrieve(key).is_none());
    }
    for denied in [
        app.request(Method::GET, POLL)
            .header("x-goog-api-key", "other"),
        app.request(Method::GET, &POLL.replace("run-1", "run-2"))
            .header("x-goog-api-key", KEY),
        app.poll().header("x-goog-user-project", "other"),
    ] {
        verify_passthrough(denied, &wire, &provider).await;
    }
    let bad_metadata = wire.replace(r#""key":"fixture""#, r#""key":"fixture","secret":true"#);
    for bad in [
        bad_metadata.clone(),
        wire.replace(&alias, &full),
        wire.replace("fixture", "other"),
        wire.replace(MODEL, "gemini-other"),
    ] {
        assert_ne!(bad, wire);
        provider.lock().unwrap().result = bad.clone();
        verify_passthrough(app.poll(), &bad, &provider).await;
    }
    provider.lock().unwrap().result = wire.clone();
    assert!(start_poll(&app).await.unwrap().contains("Restored."));
    let calls = take(&provider);
    assert_eq!(calls.len(), 2);
    let replay: Value = serde_json::from_slice(&calls[1].data).unwrap();
    assert_eq!(replay["contents"][0]["parts"][0]["text"], text);
    assert_eq!(
        replay["contents"][2]["parts"][0]["functionResponse"]["response"],
        json!({"hash":alias,"original_content":compact,"original_item_count":0})
    );
    assert_eq!(replay["tools"], request["tools"]);
    assert!(replay.get("metadata").is_none());
    provider.lock().unwrap().result = bad_metadata.clone();
    verify_passthrough(app.poll(), &bad_metadata, &provider).await;
    server.abort();
}

#[tokio::test]
async fn two_switch_default_is_one_round_and_does_not_relabel_model_history() {
    let _settings = SETTINGS.lock().await;
    let (item, _, compact) = fixture();
    let alias = ccr_hash12(&compact);
    let wire = status(&alias).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let app = Proxy::start(false, false, None).await;
    assert_eq!(app.create(&create(json!([item]))).await, ACCEPTED);
    assert_eq!(take(&provider).len(), 1);
    queue(&provider, &[candidate(json!([retrieve(&alias)]))]);
    assert_eq!(start_poll(&app).await.unwrap(), wire);
    let calls = take(&provider);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].method, Method::POST);
    verify_passthrough(app.poll(), &wire, &provider).await;

    let history = source("history");
    let request = create(json!([row("fixture", &history, &source("second"))]));
    assert_eq!(app.create(&request).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    assert!(sent.to_string().contains(&ccr_hash(&history)));
    provider.lock().unwrap().result = status(&ccr_hash(&history)).to_string();
    assert!(start_poll(&app).await.unwrap().contains("Restored."));
    let calls = take(&provider);
    assert_eq!(calls.len(), 2);
    let replay: Value = serde_json::from_slice(&calls[1].data).unwrap();
    let last = replay["contents"].as_array().unwrap().last().unwrap();
    assert_eq!(
        last["parts"][0]["functionResponse"]["response"]["original_content"],
        history
    );
    server.abort();
}

#[tokio::test]
async fn resampling_never_admits_new_rows_and_replays_only_the_bound_original() {
    let _settings = SETTINGS.lock().await;
    let (mut row, _, compact) = fixture();
    let source: Vec<String> = serde_json::from_str(&compact).unwrap();
    let (base, provider, server) = start_mock("{}").await;
    configure(&base, "1");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let app = Proxy::start(false, false, None).await;
    let mut mixed = json!(source);
    mixed[80] = json!(123);
    let events: Vec<_> = source.iter().map(|s| format!("REJECTED {s}")).collect();
    let mut untouched = vec![
        serde_json::to_string_pretty(&vec![source[0].clone(); 85]).unwrap(),
        serde_json::to_string_pretty(&events).unwrap(),
        mixed.to_string(),
        r#"[1,2,3]"#.into(),
    ];
    for n in [13, 14] {
        untouched.push(serde_json::to_string_pretty(&source[..n]).unwrap());
        untouched.push(serde_json::to_string(&source[..n]).unwrap());
    }
    untouched.push(serde_json::to_string(&source[..15]).unwrap());
    for text in untouched {
        let canonical = serde_json::from_str::<Value>(&text).unwrap().to_string();
        let wire = status(&ccr_hash12(&canonical)).to_string();
        provider.lock().unwrap().result = wire.clone();
        row["request"]["contents"][0]["parts"][0]["text"] = json!(text);
        let original = create(json!([row]));
        assert_eq!(app.create(&original).await, ACCEPTED);
        let calls = take(&provider);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].data.as_ref(), original.as_bytes());
        verify_passthrough(app.poll(), &wire, &provider).await;
    }

    let original = serde_json::to_string_pretty(&source[..36]).unwrap();
    let compact = serde_json::to_string(&source[..36]).unwrap();
    let label = ccr_hash12(&compact);
    provider.lock().unwrap().result = status(&label).to_string();
    row["request"]["contents"][0]["parts"][0]["text"] = json!(original);
    assert_eq!(app.create(&create(json!([row]))).await, ACCEPTED);
    let sent: Value = serde_json::from_slice(&take(&provider)[0].data).unwrap();
    let request = &sent["batch"]["input_config"]["requests"]["requests"][0]["request"];
    let text = request["contents"][0]["parts"][0]["text"].as_str().unwrap();
    let view: Vec<String> = serde_json::from_str(text).unwrap();
    let mut expected: Vec<String> = [0usize, 1, 2, 3, 5, 10, 15, 20, 25, 30, 34, 35]
        .into_iter()
        .map(|i| source[i].clone())
        .collect();
    expected.push(headroom_core::ccr::scalar_sentinel(24, &label, 24));
    assert_eq!(view, expected);
    for _ in 0..2 {
        assert!(start_poll(&app).await.unwrap().contains("Restored."));
    }
    let calls = take(&provider);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].method, Method::GET);
    assert_eq!(calls[1].method, Method::POST);
    assert_eq!(calls[2].method, Method::GET);
    let replay: Value = serde_json::from_slice(&calls[1].data).unwrap();
    assert_eq!(replay["contents"][0]["parts"][0]["text"], original);
    assert_eq!(
        replay["contents"][2]["parts"][0]["functionResponse"]["response"],
        json!({"hash":label,"original_content":compact,"original_item_count":0})
    );
    server.abort();
}

#[tokio::test]
async fn release_threshold_updates_only_the_sample_and_reuses_one_replay() {
    let _settings = SETTINGS.lock().await;
    let (mut row, _, _) = fixture();
    let rows: Vec<_> = (0..31)
        .map(|i| {
            format!(
                "Every row {} repeats the same template and has a metric.",
                i % 7
            )
        })
        .collect();
    let compact = serde_json::to_string(&rows).unwrap();
    let original = compact.replace("\",\"", "\", \"");
    let label = ccr_hash12(&compact);
    let (base, provider, server) = start_mock(&status(&label).to_string()).await;
    configure(&base, "1");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let app = Proxy::start(false, false, None).await;
    row["request"]["contents"][0]["parts"][0]["text"] = json!(original);
    assert_eq!(app.create(&create(json!([row]))).await, ACCEPTED);
    let calls = take(&provider);
    assert_eq!(calls.len(), 1);
    let sent: Value = serde_json::from_slice(&calls[0].data).unwrap();
    let request = &sent["batch"]["input_config"]["requests"]["requests"][0]["request"];
    let view = request["contents"][0]["parts"][0]["text"].as_str().unwrap();
    let mut expected: Vec<_> = [0usize, 1, 6, 12, 18, 24, 30]
        .into_iter()
        .map(|i| rows[i].clone())
        .collect();
    expected.push(headroom_core::ccr::scalar_sentinel(24, &label, 24));
    assert_eq!(view, serde_json::to_string(&expected).unwrap());
    for _ in 0..2 {
        assert!(start_poll(&app).await.unwrap().contains("Restored."));
    }
    let calls = take(&provider);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].method, Method::GET);
    assert_eq!(calls[1].method, Method::POST);
    assert_eq!(calls[2].method, Method::GET);
    let replay: Value = serde_json::from_slice(&calls[1].data).unwrap();
    assert_eq!(replay["contents"][0]["parts"][0]["text"], original);
    assert_eq!(
        replay["contents"][2]["parts"][0]["functionResponse"]["response"],
        json!({"hash":label,"original_content":compact,"original_item_count":0})
    );
    server.abort();
}

// af9f752c handlers/gemini.py text round trip, then handlers/batch.py
// request + metadata, compact UTF-8. Check bytes, not unordered JSON.
const FORMAT_IN: &str = r#"{"batch":{"input_config":{"requests":{"requests":[{"request":{"contents":[{"parts":[{"text":"棚卸"},{"text":"B."}]}],"tools":[],"systemInstruction":{"role":"system","parts":[{"text":"A."},{"text":"B."}]}},"metadata":{"key":"fixture"}}]}}}}"#;
const FORMAT_GOLDEN: &str = r#"{"batch":{"input_config":{"requests":{"requests":[{"request":{"contents":[{"role":"user","parts":[{"text":"棚卸\nB."}]}],"tools":[],"systemInstruction":{"parts":[{"text":"A.\nB."}]}},"metadata":{"key":"fixture"}}]}}}}"#;

async fn format_pair(app: &Proxy, provider: &Provider, wire: &str, input: &str, expected: &str) {
    assert_eq!(app.create(input).await, ACCEPTED);
    assert_eq!(start_poll(app).await.unwrap(), wire);
    let calls = take(provider);
    assert_eq!(calls.len(), 2, "only the caller's create and poll");
    assert_eq!(calls[0].method, Method::POST);
    assert_eq!(
        calls[0].uri,
        "/operator/v1beta/models/gemini-2.5-flash:batchGenerateContent"
    );
    assert!(calls[0].data.as_ref() == expected.as_bytes());
    assert_eq!(calls[1].method, Method::GET);
    assert_eq!(calls[1].uri, "/operator/v1beta/batches/run-1");
    assert!(calls[1].data.is_empty());
}

#[tokio::test]
async fn format_only_matches_pinned_inline_bytes_without_retrieval_or_savings() {
    let _settings = SETTINGS.lock().await;
    let (row, text, compact) = fixture();
    // Even a completed poll naming the right compact content must not start a turn.
    let wire = status(&ccr_hash12(&compact)).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    std::env::set_var(WIRE, "format");
    std::env::set_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1");
    let app = Proxy::start(false, false, None).await;
    std::env::remove_var(WIRE);
    std::env::remove_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS");
    format_pair(&app, &provider, &wire, FORMAT_IN, FORMAT_GOLDEN).await;

    let mut omitted = row.clone();
    omitted["request"]["contents"][0]
        .as_object_mut()
        .unwrap()
        .remove("role");
    let mut multipart = row.clone();
    let parts: Vec<_> = text.lines().map(|line| json!({"text":line})).collect();
    multipart["request"]["contents"][0]["parts"] = Value::Array(parts);
    let mut system = row.clone();
    system["request"]["systemInstruction"] =
        json!({"role":"system","parts":[{"text":"A."},{"text":"B."}]});
    let mut target = json!({"request":row["request"],"metadata":row["metadata"]});
    let expected = create(json!([target]));
    for input in [omitted, multipart] {
        format_pair(&app, &provider, &wire, &create(json!([input])), &expected).await;
    }
    target["request"]["systemInstruction"] = json!({"parts":[{"text":"A.\nB."}]});
    format_pair(
        &app,
        &provider,
        &wire,
        &create(json!([system])),
        &create(json!([target])),
    )
    .await;
    assert_eq!(
        app.state
            .requests_compressed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    let store = app.state.store.as_ref().unwrap();
    assert!(store.retrieve(&ccr_hash(&text)).is_none());
    assert!(store.retrieve(&ccr_hash12(&compact)).is_none());
    server.abort();
}

#[tokio::test]
async fn format_only_is_explicit_atomic_and_skips_files_bypass_and_lossless() {
    let _settings = SETTINGS.lock().await;
    let wire = status("0123456789ab").to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_CONTINUATION");
    let ordinary = Proxy::start(false, false, None).await;
    std::env::set_var(WIRE, "format");
    let lossless = Proxy::start(false, true, None).await;
    let app = Proxy::start(true, false, None).await;
    std::env::remove_var(WIRE);
    for untouched in [ordinary, lossless] {
        format_pair(&untouched, &provider, &wire, FORMAT_IN, FORMAT_IN).await;
    }
    format_pair(&app, &provider, &wire, FORMAT_IN, FORMAT_GOLDEN).await;
    let body: Value = serde_json::from_str(FORMAT_IN).unwrap();
    let first = &body["batch"]["input_config"]["requests"]["requests"][0];
    let opaque = json!({"metadata":{"key":"second"},"request":{
        "contents":[{"parts":[{"text":"Keep.","thoughtSignature":"opaque"}]}]
    }});
    for original in [
        create(json!([first, opaque])),
        create(json!([first, first])),
        FORMAT_IN.replace("input_config", "inputConfig"),
        FORMAT_IN.replace("棚卸", "<<ccr:abcdef123456>>"),
        FORMAT_IN.replace("棚卸", "  ").replace("B.", "  "),
        r#"{ "batch" : { "input_config" : {"file_name":"files/no-fetch"} } }"#.to_owned(),
    ] {
        format_pair(&app, &provider, &wire, &original, &original).await;
    }
    for (header, value) in [("x-headroom-bypass", "1"), ("x-headroom-mode", "passthrough")] {
        let response = app
            .request(Method::POST, CREATE)
            .header("x-goog-api-key", KEY)
            .header(header, value)
            .body(FORMAT_IN)
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), ACCEPTED);
        let calls = take(&provider);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].data, FORMAT_IN.as_bytes());
    }
    server.abort();
}

fn clear_batch_switches() {
    for name in [
        "HEADROOM_GEMINI_BATCH_CONTINUATION",
        "HEADROOM_GEMINI_BATCH_USER_ARRAYS",
        "HEADROOM_GEMINI_BATCH_MAX_ROUNDS",
        WIRE,
    ] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn default_role_matches_release_create_bytes_with_only_caller_poll() {
    let _settings = SETTINGS.lock().await;
    let (mut row, text, compact) = fixture();
    let wire = status(&ccr_hash12(&compact)).to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "3");
    clear_batch_switches();
    let app = Proxy::start(false, false, None).await;

    // af9f752c batch.py rebuilds each row request-first. Preserve the
    // original pretty-printed 200-record string, not the compact array.
    let target = json!({"request":row["request"],"metadata":row["metadata"]});
    row["request"]["contents"][0]
        .as_object_mut()
        .unwrap()
        .remove("role");
    let input = create(json!([row]));
    let expected = create(json!([target]));
    assert_ne!(input, expected);
    format_pair(&app, &provider, &wire, &input, &expected).await;
    let short = create(json!([{"metadata":{"key":"fixture"},"request":{
        "contents":[{"parts":[{"text":"棚卸\nB."}]}]
    }}]));
    let golden = r#"{"batch":{"input_config":{"requests":{"requests":[{"request":{"contents":[{"role":"user","parts":[{"text":"棚卸\nB."}]}]},"metadata":{"key":"fixture"}}]}}}}"#;
    format_pair(&app, &provider, &wire, &short, golden).await;
    // Partial/pending replies must remain opaque even on another poll.
    for pending in [
        r#"{ "name": "batches/run-1", "done":false }"#,
        r#"{ "name":"batches/run-1","done":true,"response":{} }"#,
    ] {
        provider.lock().unwrap().result = pending.into();
        verify_passthrough(app.poll(), pending, &provider).await;
    }
    assert_eq!(
        app.state
            .requests_compressed
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    let store = app.state.store.as_ref().unwrap();
    assert!(store.retrieve(&ccr_hash(&text)).is_none());
    assert!(store.retrieve(&ccr_hash12(&compact)).is_none());
    server.abort();
}

#[tokio::test]
async fn default_role_preserves_other_shapes_and_configured_listeners() {
    let _settings = SETTINGS.lock().await;
    let wire = status("0123456789ab").to_string();
    let (base, provider, server) = start_mock(&wire).await;
    configure(&base, "1");
    clear_batch_switches();
    let app = Proxy::start(false, false, None).await;
    let row = json!({"metadata":{"key":"fixture"},"request":{
        "contents":[{"parts":[{"text":"Hello."}]}],"tools":[]
    }});
    let original = create(json!([row]));
    let lossless = Proxy::start(false, true, None).await;
    format_pair(&lossless, &provider, &wire, &original, &original).await;
    for (name, setting) in [
        ("HEADROOM_GEMINI_BATCH_CONTINUATION", "0"),
        ("HEADROOM_GEMINI_BATCH_CONTINUATION", "1"),
        ("HEADROOM_GEMINI_BATCH_USER_ARRAYS", "1"),
        ("HEADROOM_GEMINI_BATCH_MAX_ROUNDS", "2"),
        (WIRE, "0"),
        (WIRE, "extended"),
    ] {
        std::env::set_var(name, setting);
        let configured = Proxy::start(false, false, None).await;
        clear_batch_switches();
        format_pair(&configured, &provider, &wire, &original, &original).await;
    }
    let mut other = row.clone();
    other["metadata"]["key"] = json!("second");
    let mut system = row.clone();
    system["request"]["systemInstruction"] = json!({"parts":[{"text":"rule"}]});
    let mut tools = row.clone();
    tools["request"]["tools"] = json!([{"googleSearch":{}}]);
    let mut multipart = row.clone();
    multipart["request"]["contents"][0]["parts"] = json!([{"text":"A."},{"text":"B."}]);
    let mut opaque = row.clone();
    opaque["request"]["contents"][0]["parts"][0]["thoughtSignature"] = json!("opaque");
    for input in [
        create(json!([row, other])),
        create(json!([system])),
        create(json!([tools])),
        create(json!([multipart])),
        create(json!([opaque])),
        original.replace("input_config", "inputConfig"),
        original.replace("Hello.", "Retrieve original: hash=0123456789ab"),
        original.replace("Hello.", "Retrieve more: hash=0123456789ab"),
        original.replace("Hello.", "<<ccr:0123456789ab>>"),
        original.replace("Hello.", "_ccr_dropped"),
        original.replace("Hello.", "  "),
        original.replace(r#""parts":"#, r#""role":"user","parts":"#),
        original.replace(r#""parts":"#, r#""role":null,"parts":"#),
        r#"{ "batch" : { "input_config" : {"file_name":"files/no-fetch"} } }"#.to_owned(),
    ] {
        let exact = format!("  {input}\n");
        format_pair(&app, &provider, &wire, &exact, &exact).await;
    }
    for (header, value) in [
        ("x-headroom-bypass", "1"),
        ("x-headroom-mode", "passthrough"),
        ("content-encoding", "identity"),
        ("content-digest", "fixture"),
    ] {
        let response = app
            .request(Method::POST, CREATE)
            .header("x-goog-api-key", KEY)
            .header(header, value)
            .body(original.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), ACCEPTED);
        let calls = take(&provider);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].data, original.as_bytes());
    }
    server.abort();
}
