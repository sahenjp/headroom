//! Local Gemini contracts from af9f752: test_ccr_batch_processor.py
//! and test_proxy_handlers_batch.py. Only a synthetic loopback key is used.

use headroom_core::ccr::{ccr_hash, pointer_marker};
use headroom_proxy::gemini_batch::continue_once;
use serde_json::{json, Value};

const MODEL: &str = "gemini-2.5-flash";
const ID: &str = "batches/native-tools";

fn batch(rows: Value) -> Value {
    json!({"batch":{"input_config":{"requests":{"requests":rows}}}})
}

fn row(key: &str, text: &str, forwarded: bool) -> Value {
    let mut request = json!({"contents":[{"role":"user","parts":[{"text":text}]}],
        "tools":[{"functionDeclarations":[{"name":"lookup"}]},{"googleSearch":{}},{"codeExecution":{}}],
        "systemInstruction":{"parts":[{"text":"A"},{"text":"B"}]}});
    if forwarded {
        request["contents"][0]["parts"][0]["text"] = json!(pointer_marker(&ccr_hash(text)));
        request["tools"][0]["functionDeclarations"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"headroom_retrieve"}));
        request["systemInstruction"]["parts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"text":"retrieval instructions"}));
    }
    json!({"metadata":{"key":key},"request":request})
}

fn call(text: &str) -> Value {
    json!({"functionCall":{"id":"call-1","name":"headroom_retrieve","args":{"hash":ccr_hash(text)}}})
}

fn result(key: &str, parts: Value) -> Value {
    json!({"metadata":{"key":key},"response":{"candidates":[{"content":{"role":"model","parts":parts}}]}})
}

fn poll(rows: Value) -> Value {
    json!({"name":ID,"metadata":{"state":"SUCCEEDED"},"response":{"responses":rows}})
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn final_answer() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"All records recovered"}]}}],
        "usageMetadata":{"promptTokenCount":null}})
}

#[tokio::test]
async fn one_bound_continuation_replays_effective_native_tools_and_preserves_other_rows() {
    use axum::body::Bytes;
    use axum::http::{HeaderMap, Uri};
    use axum::routing::post;
    use axum::Router;
    let records = json!((0..200)
        .map(|i| format!("Record {i}: amount={}", i * 13))
        .collect::<Vec<_>>())
    .to_string();
    let original = batch(json!([
        row("first", "unrelated", false),
        row("request", &records, false)
    ]));
    let sent = row("request", &records, true);
    let forwarded = batch(json!([sent, row("first", "unrelated", true)]));
    let effective = sent["request"]["tools"].clone();
    let requested = call(&records);
    let mut status = poll(json!([
        result("request", json!([requested])),
        result("first", json!([{"text":"unchanged"}]))
    ]));
    status["response"]["responses"][0]["metadata"]["trace"] = json!("kept");
    let initial = serde_json::to_string_pretty(&status)
        .unwrap()
        .replace("unchanged", r#"\u0075nchanged"#);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let route = "/v1beta/models/gemini-2.5-flash:generateContent";
    let echo = Router::new().route(
        route,
        post(
            move |uri: Uri, headers: HeaderMap, body: Bytes| async move {
                assert_eq!(uri.query(), None);
                assert_eq!(headers["x-goog-api-key"], "loopback-fake");
                let value: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(value["tools"], effective);
                assert_eq!(
                    value["systemInstruction"],
                    json!({"parts":[{"text":"A\nB\nretrieval instructions"}]})
                );
                assert_eq!(value["contents"][0]["parts"][0]["text"], records);
                assert_eq!(
                    value["contents"][1],
                    json!({"role":"model","parts":[requested]})
                );
                assert_eq!(value["contents"][2]["role"], "user");
                let response = &value["contents"][2]["parts"][0]["functionResponse"];
                assert_eq!(response["name"], "headroom_retrieve");
                assert_eq!(response["id"], "call-1");
                assert_eq!(response["response"]["original_content"], records);
                assert_eq!(response["response"]["original_item_count"], 200);
                assert!(!value.to_string().contains("loopback-fake"));
                bytes(&final_answer())
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, echo).await.unwrap() });
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let mut calls = 0;
    let out = continue_once(
        MODEL,
        ID,
        &bytes(&original),
        &bytes(&forwarded),
        initial.as_bytes(),
        |path, body| {
            calls += 1;
            assert_eq!(path, route);
            let request = client
                .post(format!("{origin}{path}"))
                .header("x-goog-api-key", "loopback-fake")
                .body(body);
            async move {
                Some(
                    request
                        .send()
                        .await
                        .ok()?
                        .error_for_status()
                        .ok()?
                        .bytes()
                        .await
                        .ok()?
                        .to_vec(),
                )
            }
        },
    )
    .await
    .unwrap();
    server.abort();
    assert_eq!(calls, 1);
    status["response"]["responses"][0]["response"] = final_answer();
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), status);
    assert!(std::str::from_utf8(&out)
        .unwrap()
        .contains(r#"\u0075nchanged"#));
}

#[tokio::test]
async fn reject_unbound_or_mixed_retrievals_before_invoking_any_callback() {
    let source = batch(json!([row("a", "alpha", false), row("b", "beta", false)]));
    let sent = batch(json!([row("a", "alpha", true), row("b", "beta", true)]));
    let valid = result("a", json!([call("alpha")]));
    let status = poll(json!([valid]));
    let mut running = status.clone();
    running["metadata"]["state"] = json!("RUNNING");
    let mut wrong = status.clone();
    wrong["name"] = json!("batches/other");
    let mut extra = status.clone();
    extra["response"]["responses"][0]["response"]["candidates"][0]["content"]["parts"][0]
        ["functionCall"]["args"]["url"] = json!("invalid");
    let duplicate = batch(json!([row("a", "alpha", false), row("a", "alpha", false)]));
    let mut incompatible = sent.clone();
    incompatible["batch"]["input_config"]["file_name"] = json!("files/in");
    let mut forged = sent.clone();
    forged["batch"]["input_config"]["requests"]["requests"][0]["request"]["contents"][0]["parts"]
        [0]["text"] = json!(format!("<<ccr:other>> hash={}", ccr_hash("alpha")));
    let mut wrong_turn = sent.clone();
    wrong_turn["batch"]["input_config"]["requests"]["requests"][0]["request"]["contents"][0]
        ["parts"][0]["text"] = json!(pointer_marker(&ccr_hash("beta")));
    let refused = |_: String, _: Vec<u8>| -> std::future::Ready<Option<Vec<u8>>> {
        panic!("an unbound result must not issue a continuation")
    };
    for p in [
        running,
        wrong,
        extra,
        poll(json!([valid, valid])),
        poll(json!([result("a", json!([call("beta")]))])),
        poll(json!([result("unknown", json!([call("alpha")]))])),
        poll(json!([result(
            "a",
            json!([call("alpha"),{"functionCall":{"name":"lookup"}}])
        )])),
    ] {
        assert!(continue_once(
            MODEL,
            ID,
            &bytes(&source),
            &bytes(&sent),
            &bytes(&p),
            refused
        )
        .await
        .is_none());
    }
    for target in [
        "gemini-fake?key=bad",
        "gemini-fake/other",
        "https://example.invalid",
        "gemini-",
    ] {
        assert!(continue_once(
            target,
            ID,
            &bytes(&source),
            &bytes(&sent),
            &bytes(&status),
            refused
        )
        .await
        .is_none());
    }
    for (a, b) in [
        (&duplicate, &sent),
        (&source, &source),
        (&source, &incompatible),
        (&sent, &sent),
        (&source, &forged),
        (&source, &wrong_turn),
    ] {
        assert!(
            continue_once(MODEL, ID, &bytes(a), &bytes(b), &bytes(&status), refused)
                .await
                .is_none()
        );
    }
    for bad in [
        r#"{"name":"wrong","name":"batches/native-tools"}"#,
        "not json",
    ] {
        assert!(continue_once(
            MODEL,
            ID,
            &bytes(&source),
            &bytes(&sent),
            bad.as_bytes(),
            refused
        )
        .await
        .is_none());
    }
}

#[tokio::test]
async fn failed_invalid_or_residual_retrieval_does_not_overwrite_a_result_or_retry() {
    let source = bytes(&batch(json!([row("a", "alpha", false)])));
    let sent = bytes(&batch(json!([row("a", "alpha", true)])));
    let next = result("a", json!([call("alpha")]));
    let status = bytes(&poll(json!([next])));
    for reply in [
        None,
        Some(b"not json".to_vec()),
        Some(bytes(&next["response"])),
        Some(bytes(&json!({"error":{"code":429}}))),
    ] {
        let mut attempts = 0;
        let out = continue_once(MODEL, ID, &source, &sent, &status, |_, _| {
            attempts += 1;
            std::future::ready(reply.clone())
        })
        .await;
        assert_eq!(attempts, 1);
        assert!(out.is_none());
    }
}

#[tokio::test]
async fn two_parallel_calls_share_one_round_and_retain_optional_ids_in_order() {
    let build = |forwarded| {
        let mut a = row("same", "alpha", forwarded);
        a["request"]["contents"]
            .as_array_mut()
            .unwrap()
            .push(row("same", "beta", forwarded)["request"]["contents"][0].clone());
        bytes(&batch(json!([a])))
    };
    let mut second = call("beta");
    second["functionCall"].as_object_mut().unwrap().remove("id");
    let status = bytes(&poll(json!([result(
        "same",
        json!([call("alpha"), second])
    )])));
    let mut attempts = 0;
    let out = continue_once(
        MODEL,
        ID,
        &build(false),
        &build(true),
        &status,
        |_, body| {
            attempts += 1;
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let responses = parsed["contents"][3]["parts"].as_array().unwrap();
            assert_eq!(responses.len(), 2);
            assert_eq!(responses[0]["functionResponse"]["id"], "call-1");
            assert!(responses[1]["functionResponse"].get("id").is_none());
            assert_eq!(
                responses[1]["functionResponse"]["response"]["original_content"],
                "beta"
            );
            std::future::ready(Some(bytes(&final_answer())))
        },
    )
    .await;
    assert!(out.is_some());
    assert_eq!(attempts, 1);
}
