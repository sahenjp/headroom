//! Isolated process: only this test sets Bedrock environment variables.
//! No SDK, credentials on disk or external endpoints are involved.
use std::sync::Arc;

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use headroom_proxy::server::build_router_with_body_limits;
use headroom_proxy::{ProxyConfig, ProxyState};
use serde_json::{json, Value};
use tower::ServiceExt;

const INVOKE: &str = "/model/us.anthropic.claude-sonnet-4-5-20250929-v1:0/invoke";
const FRAMES: &[u8] = b"\0\xff\x01\x02\0frame\r\n\0\x80";
const AUTH: &str = "AWS4-HMAC-SHA256 example";

async fn run(app: &Router, req: Request) -> (StatusCode, HeaderMap, Bytes) {
    let response = app.clone().oneshot(req).await.unwrap();
    let (head, body) = response.into_parts();
    (
        head.status,
        head.headers,
        to_bytes(body, 1024 * 1024).await.unwrap(),
    )
}

fn post(path: &str, payload: impl Into<Body>) -> Request {
    Request::post(path)
        .header("authorization", AUTH)
        .header("x-amz-security-token", "synthetic")
        .header("x-headroom-token", "proxy-only")
        .header("x-headroom-base-url", "https://invalid.invalid/")
        .header("connection", "x-hop")
        .header("x-hop", "internal")
        .header("content-type", "application/json")
        .body(payload.into())
        .unwrap()
}

async fn models(app: &Router, uri: &str, expected: StatusCode) -> Value {
    let req = Request::get(uri)
        .header("anthropic-version", "2023-06-01")
        .header("x-api-key", "placeholder")
        .body(Body::empty())
        .unwrap();
    let (status, _, bytes) = run(app, req).await;
    assert_eq!(status, expected);
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn bedrock_gateway_routes_and_offline_metadata() {
    for var in [
        "HEADROOM_PROXY_TOKEN",
        "HEADROOM_BEDROCK_MODEL_MAP",
        "HEADROOM_BEDROCK_PROFILES_JSON",
        "BEDROCK_TARGET_API_URL",
        "HEADROOM_PROTECT_TOOL_RESULTS",
    ] {
        std::env::remove_var(var);
    }
    std::env::set_var("HEADROOM_STATELESS", "1");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = Router::new().fallback(move |req: Request| {
        let tx = tx.clone();
        async move {
            let (parts, body) = req.into_parts();
            let path = parts.uri.to_string();
            tx.send((
                path.clone(),
                parts.headers,
                to_bytes(body, 1024 * 1024).await.unwrap(),
            ))
            .unwrap();
            if path.contains("invoke-with-response-stream") || path.ends_with("/converse-stream") {
                return Response::builder()
                    .status(200)
                    .header("content-type", "application/vnd.amazon.eventstream")
                    .body(Body::from_stream(futures_util::stream::iter([
                        Ok::<_, std::io::Error>(Bytes::from_static(&FRAMES[..5])),
                        Ok(Bytes::from_static(&FRAMES[5..])),
                    ])))
                    .unwrap();
            }
            if path.contains("redirect") {
                return (
                    StatusCode::TEMPORARY_REDIRECT,
                    [("location", "/never-follow")],
                )
                    .into_response();
            }
            if path.contains("limited") {
                return (StatusCode::TOO_MANY_REQUESTS, "limited").into_response();
            }
            (StatusCode::OK, "upstream").into_response()
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut cfg = ProxyConfig {
        stateless: true,
        cache_mode: false,
        anthropic_base: format!("{base}/fallback"),
        openai_base: format!("{base}/fallback"),
        ..Default::default()
    };
    cfg.compression.lossless = true;
    let state = Arc::new(ProxyState::new(cfg));
    let app = build_router_with_body_limits(state.clone(), 4096, 64 * 1024);
    // An absent / invalid gateway must not send AWS credentials to a default provider.
    assert_eq!(
        run(&app, post(INVOKE, "{}")).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Route classification alone proves rejection before a socket opens.
    // A loopback IPv6 endpoint is still not the fixed 127.0.0.1 adapter.
    std::env::set_var("BEDROCK_TARGET_API_URL", "http://[::1]:1");
    let mut req = post(INVOKE, "{}");
    req.headers_mut().insert(
        "x-bedrock-gateway-token",
        "synthetic-test-token".parse().unwrap(),
    );
    assert_eq!(run(&app, req).await.0, StatusCode::BAD_REQUEST);
    std::env::set_var("BEDROCK_TARGET_API_URL", format!("{base}/gw///"));
    let large = vec![json!({"id":123, "value":"ordinary data"}); 80];
    for action in ["converse", "converse-stream"] {
        let path = format!("/model/test/{action}");
        let mut req = post(&path, r#"{ "messages": [], "future": 1.0000e+00 }"#);
        req.headers_mut().insert(
            "x-bedrock-gateway-token",
            "synthetic-test-token".parse().unwrap(),
        );
        let (status, _, body) = run(&app, req).await;
        assert_eq!(status, StatusCode::OK);
        if action == "converse-stream" {
            assert_eq!(body, FRAMES);
        }
        let (got, headers, sent) = rx.recv().await.unwrap();
        assert_eq!(got, format!("/gw{path}"));
        assert_eq!(headers["x-bedrock-gateway-token"], "synthetic-test-token");
        assert!(!headers.contains_key("authorization"));
        assert!(!headers.contains_key("x-amz-security-token"));
        assert_eq!(sent, r#"{ "messages": [], "future": 1.0000e+00 }"#);
    }
    let mut input = json!({
    "anthropic_version":"bedrock-2023-05-31", "max_tokens":42,
    "extra":{"vendor":"untouched"}, "messages":[
        {"role":"assistant","content":[{"type":"tool_use","id":"t","name":"list","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":serde_json::to_string_pretty(&large).unwrap()}]},
        {"role":"assistant","content":"okay"}, {"role":"user","content":"next"},
        {"role":"assistant","content":"okay"}, {"role":"user","content":"done"}
    ]});
    let raw = serde_json::to_vec(&input).unwrap();
    assert_eq!(
        run(&app, post(&format!("{INVOKE}?x=%2B&x=2"), raw.clone()))
            .await
            .0,
        StatusCode::OK
    );
    let (path, headers, sent) = rx.recv().await.unwrap();
    assert_eq!(
        path,
        "/gw/model/us.anthropic.claude-sonnet-4-5-20250929-v1%3A0/invoke?x=%2B&x=2"
    );
    assert_eq!(headers["authorization"], AUTH);
    assert_eq!(headers["x-amz-security-token"], "synthetic");
    assert_eq!(headers["content-length"], sent.len().to_string());
    assert!(!headers.contains_key("x-hop"));
    assert!(!headers
        .keys()
        .any(|k| k.as_str().starts_with("x-headroom-")));
    assert!(sent.len() < raw.len());
    let forwarded: Value = serde_json::from_slice(&sent).unwrap();
    let compact = &forwarded["messages"][1]["content"][0]["content"];
    assert_eq!(
        compact.as_str().unwrap().matches("ordinary data").count(),
        80
    );
    input["messages"][1]["content"][0]["content"] = compact.clone();
    assert_eq!(forwarded, input);
    for (key, value) in [
        ("x-headroom-bypass", "TRUE"),
        ("x-headroom-bypass", "1"),
        ("x-headroom-mode", "passthrough"),
        ("content-encoding", "gzip"),
    ] {
        let mut req = post(INVOKE, raw.clone());
        req.headers_mut().insert(key, value.parse().unwrap());
        assert_eq!(run(&app, req).await.0, StatusCode::OK);
        let (_, headers, sent) = rx.recv().await.unwrap();
        assert_eq!(sent, raw);
        if key == "content-encoding" {
            assert_eq!(headers[key], value);
        }
    }
    let (status, h, body) = run(
        &app,
        post(
            "/model/arn%3Aaws%3Abedrock%3Ax/abc/invoke-with-response-stream",
            "bad json",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h["content-type"], "application/vnd.amazon.eventstream");
    assert_eq!(body, FRAMES);
    let (path, _, sent) = rx.recv().await.unwrap();
    assert_eq!(
        path,
        "/gw/model/arn%3Aaws%3Abedrock%3Ax%2Fabc/invoke-with-response-stream"
    );
    assert_eq!(sent, "bad json");

    for (id, expected) in [
        ("redirect", StatusCode::TEMPORARY_REDIRECT),
        ("limited", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let (status, _, _) = run(&app, post(&format!("/model/{id}/invoke"), raw.clone())).await;
        assert_eq!(status, expected);
        assert_eq!(rx.recv().await.unwrap().2, raw);
    }
    assert!(state
        .metrics
        .render()
        .contains("headroom_bedrock_responses_total{status=\"429\"} 1"));
    let (status, _, body) = run(&app, post(INVOKE, vec![0u8; 65537])).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["type"],
        "request_too_large"
    );

    std::env::set_var(
        "HEADROOM_BEDROCK_PROFILES_JSON",
        r#"[
      {"inferenceProfileSummaries":[
        {"inferenceProfileId":"global.anthropic.claude-sonnet-4-6"},
        {"inferenceProfileId":"us.anthropic.claude-haiku-4-5-20251001-v1:0"},
        {"inferenceProfileId":"us.amazon.nova-pro-v1:0"}]},
      {"inferenceProfileSummaries":[
        {"inferenceProfileId":"au.anthropic.claude-haiku-4-5-20250601-v2:0"},
        {"inferenceProfileId":"us.anthropic.claude-internal-v1","type":"APPLICATION"}]}
    ]"#,
    );
    std::env::set_var(
        "HEADROOM_BEDROCK_MODEL_MAP",
        "claude-opus-4-9-20260101=arn:aws:bedrock:private/abc",
    );
    let first = models(&app, "/v1/models?limit=2", StatusCode::OK).await;
    assert_eq!(first["first_id"], "claude-haiku-4-5-20250601");
    assert_eq!(first["last_id"], "claude-haiku-4-5-20251001");
    assert_eq!(first["has_more"], true);
    let next = models(
        &app,
        "/v1/models?limit=2&after_id=claude-haiku-4-5-20251001",
        StatusCode::OK,
    )
    .await;
    assert_eq!(next["has_more"], false);
    assert_eq!(next["data"].as_array().unwrap().len(), 2);
    assert!(!next.to_string().contains("private"));
    for alias in [
        "claude-haiku-4-5",
        "claude-opus-4-9",
        "claude-sonnet-4-6%5B1m%5D",
    ] {
        let one = models(&app, &format!("/v1/models/{alias}"), StatusCode::OK).await;
        assert_eq!(one["type"], "model");
    }
    let missing = models(&app, "/v1/models/claude-sonnet-4", StatusCode::NOT_FOUND).await;
    assert_eq!(missing["error"]["type"], "not_found_error");
    assert!(rx.try_recv().is_err());
    // OpenAI metadata still takes the original route.
    let (_, _, body) = run(
        &app,
        Request::get("/v1/models")
            .header("authorization", "Bearer other")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(body, "upstream");
    assert_eq!(rx.recv().await.unwrap().0, "/fallback/v1/models");
    server.abort();
}
