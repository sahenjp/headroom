//! Standalone executable: this one test owns its process's fake provider
//! settings. No account credentials, external model calls or browser needed.
use std::sync::{Arc, Mutex};

use axum::{
    body::{to_bytes, Body, Bytes},
    http::{HeaderMap, Method, Request, StatusCode, Uri},
    routing::any,
    Router,
};
use headroom_proxy::server::{
    build_router, build_router_with_body_limits, ProxyConfig, ProxyState,
};
use serde_json::{json, Value};
use tower::ServiceExt;

const STREAM: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"東京\"}]}}],\"usageMetadata\":{\"promptTokenCount\":24,\"cachedContentTokenCount\":4,\"candidatesTokenCount\":3,\"thoughtsTokenCount\":2,\"totalTokenCount\":29}}\r\n\r\n";
const GENERATED: &str = r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}],"usageMetadata":{"promptTokenCount":13,"cachedContentTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":17}}"#;
const STATUS: &str = r#"{"name":"batches/b1","metadata":{"state":"BATCH_STATE_RUNNING"}}"#;

struct Seen {
    method: Method,
    url: String,
    headers: HeaderMap,
    data: Bytes,
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    payload: &str,
) -> (StatusCode, HeaderMap, Bytes) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-headroom-token", "test-listener")
        .header("x-headroom-private-tag", "internal")
        .header("x-goog-api-key", "test-provider");
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::from(payload.to_owned())).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status,
        parts.headers,
        to_bytes(body, 1 << 20).await.unwrap(),
    )
}

#[tokio::test]
async fn gemini_wire_contract_on_loopback() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::env::set_var("GEMINI_TARGET_API_URL", format!("{base}/native/v1"));
    std::env::set_var("CLOUDCODE_TARGET_API_URL", format!("{base}/cloud/v1"));
    std::env::set_var("ANTIGRAVITY_TARGET_API_URL", format!("{base}/daily/v1"));
    std::env::set_var("VERTEX_TARGET_API_URL", format!("{base}/vertex"));
    std::env::set_var("HEADROOM_PROXY_TOKEN", "test-listener");
    std::env::set_var("HEADROOM_STATELESS", "1");
    std::env::set_var("NO_PROXY", "127.0.0.1");
    std::env::remove_var("HEADROOM_ALLOW_PRIVATE_UPSTREAM");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&captured);
    let server = Router::new().fallback(any(
        move |method: Method, uri: Uri, headers: HeaderMap, data: Bytes| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().unwrap().push(Seen {
                    method,
                    url: uri.to_string(),
                    headers,
                    data,
                });
                let (code, mime, data) = if uri.path().ends_with(":streamGenerateContent") {
                    (StatusCode::OK, "text/event-stream", STREAM)
                } else if uri.path().ends_with(":countTokens") {
                    (StatusCode::OK, "application/json", r#"{"totalTokens":4}"#)
                } else if uri.query() == Some("error=1") {
                    (StatusCode::BAD_GATEWAY, "text/plain", "upstream text")
                } else if uri.query() == Some("retry=1") {
                    (StatusCode::TOO_MANY_REQUESTS, "text/plain", "try later")
                } else if uri.path().ends_with(":generateContent") {
                    (StatusCode::OK, "application/json", GENERATED)
                } else {
                    (StatusCode::OK, "application/json", STATUS)
                };
                (
                    code,
                    [("content-type", mime), ("x-upstream-id", "fake")],
                    data,
                )
            }
        },
    ));
    let server_task = tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });
    let state = Arc::new(ProxyState::new(ProxyConfig {
        stateless: true,
        cache_mode: false,
        anthropic_base: base.clone(),
        openai_base: base.clone(),
        ..ProxyConfig::default()
    }));
    let app = build_router(state.clone());
    let pop = || {
        captured
            .lock()
            .unwrap()
            .pop()
            .expect("one provider request")
    };
    let prompt =
        r#"{ "contents":[{"role":"user","parts":[{"text":"keep this"}]}], "future":true }"#;
    let (code, headers, bytes) = call(
        &app,
        "POST",
        "/p/a/v1beta/models/gemini-pro:generateContent?key=fake%2Bpair&x=1&x=2",
        &[("authorization", "Bearer test-listener")],
        prompt,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(bytes, GENERATED);
    assert_eq!(headers["x-upstream-id"], "fake");
    let req = pop();
    assert_eq!(
        req.url,
        "/native/v1beta/models/gemini-pro:generateContent?key=fake%2Bpair&x=1&x=2"
    );
    assert_eq!(req.data, prompt);
    assert_eq!(req.headers["x-goog-api-key"], "test-provider");
    assert!(req
        .headers
        .keys()
        .all(|h| !h.as_str().starts_with("x-headroom-")));
    assert!(!req.headers.contains_key("authorization"));
    for (path, expected, payload) in [
        ("/v1beta/models/a:generateContent?alt=sse&k=a%2Fb", "/native/v1beta/models/a:streamGenerateContent?k=a%2Fb&alt=sse",prompt),
        ("/v1/v1internal:streamGenerateContent?alt=sse", "/cloud/v1internal:streamGenerateContent?alt=sse",r#"{"model":"gemini-3.1-pro-high","request":{"contents":[]}}"#),
        ("/v1internal:streamGenerateContent?alt=sse", "/daily/v1internal:streamGenerateContent?alt=sse",r#"{"model":"gemini-3.1-pro-high","requestType":"agent","request":{"contents":[]}}"#),
        ("/v1/projects/id/locations/us/publishers/google/models/a:streamGenerateContent", "/vertex/v1/projects/id/locations/us/publishers/google/models/a:streamGenerateContent?alt=sse",prompt),
    ] {
        let (status, _, data) = call(&app,"POST",path,&[("authorization","Bearer test-upstream")],payload).await;
        assert_eq!(status,StatusCode::OK);
        assert_eq!(data,STREAM);
        let req = pop();
        assert_eq!(req.url,expected);
        assert_eq!(req.headers["authorization"],"Bearer test-upstream");
        assert_eq!(req.data,payload);
    }
    assert_eq!(state.metrics.get("headroom_sse_usage_observed"), 4);

    for (method, path) in [
        ("GET", "/v1beta/batches/b1"),
        ("POST", "/v1beta/batches/b1:cancel?alt=json"),
        ("DELETE", "/v1beta/batches/b1"),
        ("GET", "/v1beta/models/gemini-pro"),
    ] {
        let (status, _, data) = call(&app, method, path, &[], "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(data, STATUS);
        let req = pop();
        assert_eq!(req.method, method);
        assert_eq!(req.url, format!("/native{path}"));
    }

    let create = "/v1beta/models/gemini-pro:batchGenerateContent";
    // Validation is local and never echoes input or decoder diagnostics.
    for (body, reason) in [
        ("", "malformed JSON"),
        (r#"{"private-data":}"#, "malformed JSON"),
        ("[]", "must be a JSON object"),
        ("null", "must be a JSON object"),
        (r#""private-data""#, "must be a JSON object"),
    ] {
        let (code, headers, raw) = call(&app, "POST", create, &[], body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap(),
            json!({"error":{"code":400,"message":format!("Invalid request body: {reason}"),
                "status":"INVALID_ARGUMENT"}})
        );
        assert!(captured.lock().unwrap().is_empty());
    }
    // Don't treat an unsupported rewrite as a syntax error. Signed,
    // compressed, bypassed or otherwise opaque traffic is still raw.
    for extra in [
        &[("signature", "signed")][..],
        &[("content-encoding", "gzip")],
        &[("x-headroom-bypass", "true")],
        &[("x-headroom-mode", "passthrough")],
        &[("content-type", "application/json")],
    ] {
        call(&app, "POST", create, extra, "{").await;
        assert_eq!(pop().data, "{");
    }
    for other in [
        "/v1beta/models/another:batchGenerateContent",
        "/v1beta/models/gemini-pro:generateContent",
        "/v1beta/batches/b1:cancel",
    ] {
        call(&app, "POST", other, &[], "{").await;
        assert_eq!(pop().data, "{");
    }
    let row = serde_json::to_string(
        &(0..100)
            .map(|i| json!({"long_field_name":i,"fixed_column_name":"unchanged"}))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let history = json!({"contents":[{"role":"model","parts":[{"text":row}]},
        {"role":"user","parts":[{"text":"ok"}]},{"role":"model","parts":[{"text":"ok"}]},
        {"role":"user","parts":[{"text":"ok"}]},{"role":"model","parts":[{"text":"ok"}]}]});
    let batch = json!({"batch":{"input_config":{"requests":{"requests":[{"request":history,"metadata":{"key":"a"}}]}}}});
    let payload = serde_json::to_string_pretty(&batch).unwrap();
    for (name, value) in [
        ("x-headroom-bypass", "true"),
        ("x-headroom-mode", "passthrough"),
        ("content-encoding", "gzip"),
    ] {
        call(&app, "POST", create, &[(name, value)], &payload).await;
        let req = pop();
        assert_eq!(req.data, payload);
        if name == "content-encoding" {
            assert_eq!(req.headers["content-encoding"], value);
        }
    }
    for opaque in [
        r#"{ "batch": {"input_config":{"file_name":"files/in"}} }"#,
        r#"{"opaque":1,"opaque":2}"#,
    ] {
        call(&app, "POST", create, &[], opaque).await;
        assert_eq!(pop().data, opaque);
    }
    let count = "/v1beta/models/gemini-pro:countTokens";
    let history_bytes = history.to_string();
    assert_eq!(
        call(&app, "POST", count, &[], &history_bytes).await.2,
        r#"{"totalTokens":4}"#
    );
    assert!(pop().data.len() < history_bytes.len());
    assert_eq!(
        state
            .tokens_saved_total
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    call(&app, "POST", create, &[], &payload).await;
    let reduced = pop();
    assert_eq!(reduced.url, format!("/native{create}"));
    assert_eq!(
        reduced.headers["content-length"].to_str().unwrap(),
        reduced.data.len().to_string()
    );
    let mut value: Value = serde_json::from_slice(&reduced.data).unwrap();
    let text = &mut value["batch"]["input_config"]["requests"]["requests"][0]["request"]
        ["contents"][0]["parts"][0]["text"];
    assert!(text.as_str().unwrap().len() < row.len());
    *text = Value::String(row);
    assert_eq!(value, batch);
    assert!(
        state
            .tokens_saved_total
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
    );

    let (status, _, data) = call(
        &app,
        "POST",
        "/v1beta/models/x:generateContent?error=1",
        &[],
        prompt,
    )
    .await;
    assert_eq!(
        (status, data.as_ref()),
        (StatusCode::BAD_GATEWAY, b"upstream text".as_slice())
    );
    pop();
    assert_eq!(
        call(&app, "POST", &format!("{create}?retry=1"), &[], "{}")
            .await
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    pop(); // No duplicate create.
    assert_eq!(
        call(
            &app,
            "POST",
            count,
            &[("x-headroom-base-url", "http://127.0.0.1")],
            prompt
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, "POST", "/v1internal:streamGenerateContent", &[], "{}")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let small = build_router_with_body_limits(state, 4, 4);
    assert_eq!(
        call(&small, "POST", create, &[], prompt).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let limited = build_router(Arc::new(ProxyState::new(ProxyConfig {
        stateless: true,
        rpm: Some(0),
        ..ProxyConfig::default()
    })));
    for path in [
        count,
        "/v1internal:streamGenerateContent",
        "/v1beta/models/x:generateContent",
    ] {
        assert_eq!(
            call(&limited, "POST", path, &[], prompt).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert!(captured.lock().unwrap().is_empty());
    // A connection cut before response headers is not a reason to
    // repeat a create. Only the pinned inline adapter owns this 500.
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "GEMINI_TARGET_API_URL",
        format!("http://{}", sink.local_addr().unwrap()),
    );
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts = count.clone();
    let closer = tokio::spawn(async move {
        while let Ok((conn, _)) = sink.accept().await {
            attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            drop(conn);
        }
    });
    let (code, _, raw) = call(&app, "POST", create, &[], &payload).await;
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap(),
        json!({"error":{"code":500,"message":"Failed to forward batch request","status":"INTERNAL"}})
    );
    assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
    for (path, body, extra) in [
        (
            create,
            r#"{"batch":{"input_config":{"file_name":"files/in"}}}"#,
            &[][..],
        ),
        (create, payload.as_str(), &[("x-headroom-bypass", "1")]),
        (create, "{}", &[]),
        ("/v1beta/models/gemini-pro:generateContent", prompt, &[]),
        ("/v1beta/batches/b1:cancel", "", &[]),
    ] {
        let (code, _, raw) = call(&app, "POST", path, extra, body).await;
        assert_eq!(code, StatusCode::BAD_GATEWAY);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap(),
            json!({"error":"upstream unreachable"})
        );
    }
    assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 6);
    closer.abort();
    server_task.abort();
}
