use std::net::SocketAddr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use headroom_proxy::compress_request::RequestCompressConfig;
use headroom_proxy::server::{build_router, build_router_with_body_limits, ProxyState};
use headroom_proxy::upstream::{ForwardOptions, Upstream};
use headroom_store::ccr::CompressionStore;
use headroom_store::ledger::SavingsLedger;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt;

static ENV_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    async fn acquire(keys: &[&'static str]) -> Self {
        let lock = ENV_LOCK.lock().await;
        let saved = keys
            .iter()
            .map(|key| (*key, std::env::var(key).ok()))
            .collect();
        Self { _lock: lock, saved }
    }

    fn set_var(&self, key: &'static str, value: &str) {
        debug_assert!(self.saved.iter().any(|(tracked, _)| *tracked == key));
        std::env::set_var(key, value);
    }

    fn remove_var(&self, key: &'static str) {
        debug_assert!(self.saved.iter().any(|(tracked, _)| *tracked == key));
        std::env::remove_var(key);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, original) in self.saved.iter().rev() {
            match original {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

const PROXY_ENV_KEYS: &[&str] = &[
    "HEADROOM_PROXY_TOKEN",
    "HEADROOM_ALLOWED_ORIGINS",
    "HEADROOM_ALLOW_PRIVATE_UPSTREAM",
    "HEADROOM_MODEL_ROUTER_ENABLED",
    "HEADROOM_MODEL_ROUTER_LOG_ONLY",
    "HEADROOM_MODEL_ROUTES",
    "HEADROOM_PROTECT_TOOL_RESULTS",
    "HEADROOM_RESPONSES_NATIVE_WIRE",
];

async fn isolated_proxy_env() -> EnvGuard {
    let guard = EnvGuard::acquire(PROXY_ENV_KEYS).await;
    for key in PROXY_ENV_KEYS {
        guard.remove_var(key);
    }
    guard
}

fn test_state(upstream: &str) -> Arc<ProxyState> {
    let ledger_path = std::env::temp_dir().join(format!(
        "headroom-proxy-test-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    Arc::new(ProxyState {
        config: RequestCompressConfig::default(),
        upstream: Upstream::new(upstream.into(), upstream.into()).unwrap(),
        store: Some(CompressionStore::open_memory().unwrap()),
        ledger: SavingsLedger::open(ledger_path),
        started: std::time::Instant::now(),
        version: "test",
        requests_total: AtomicU64::new(0),
        requests_compressed: AtomicU64::new(0),
        tokens_saved_total: AtomicU64::new(0),
        errors_total: AtomicU64::new(0),
        by_client: Mutex::new(Default::default()),
        rate_limiter: headroom_proxy::rate_limit::RateLimiter::new(None, None),
        budget: None,
        metrics: headroom_proxy::metrics::Metrics::new(),
        sessions: headroom_proxy::session::SessionTracker::new(),
        cache_mode: true,
    })
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = socket.read(&mut tmp).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(head_end) = find_subslice(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            let len = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head_end + 4 + len {
                break;
            }
        }
        if buf.len() > 16 * 1024 * 1024 {
            break;
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn spawn_sequence(responses: Vec<&'static str>) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = Arc::clone(&seen);
    tokio::spawn(async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = read_http_request(&mut socket).await;
            seen_task.lock().unwrap().push(req);
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = socket.shutdown().await;
        }
    });
    (addr, seen)
}

fn json_response() -> &'static str {
    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
}

#[tokio::test]
async fn upstream_retries_429_strips_dynamic_headers_and_avoids_duplicate_v1() {
    let (addr, seen) = spawn_sequence(vec![
        "HTTP/1.1 429 Too Many Requests\r\nretry-after: 0\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        json_response(),
    ]).await;
    let upstream = Upstream::new(format!("http://{addr}/v1"), format!("http://{addr}/v1")).unwrap();
    let headers = vec![
        (
            "connection".to_string(),
            "X-Dynamic, keep-alive".to_string(),
        ),
        ("x-dynamic".to_string(), "drop".to_string()),
        ("content-encoding".to_string(), "gzip".to_string()),
        ("x-headroom-token".to_string(), "drop".to_string()),
        ("authorization".to_string(), "Bearer keep".to_string()),
    ];
    let resp = upstream
        .forward_with_base(
            headroom_proxy::upstream::Api::Anthropic,
            axum::http::Method::POST,
            "/v1/messages",
            &headers,
            bytes::Bytes::from_static(b"{}"),
            ForwardOptions {
                base_override: None,
                strip_content_encoding: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "429 must be retried once");
    assert!(
        seen[1].starts_with("POST /v1/messages "),
        "no duplicate /v1: {}",
        seen[1]
    );
    assert!(!seen[1].to_ascii_lowercase().contains("x-dynamic"));
    assert!(!seen[1].to_ascii_lowercase().contains("content-encoding"));
    assert!(!seen[1].to_ascii_lowercase().contains("x-headroom-token"));
    assert!(seen[1]
        .to_ascii_lowercase()
        .contains("authorization: bearer keep"));
}

#[tokio::test]
async fn wrap_local_auth_is_separate_from_provider_authorization() {
    let env = isolated_proxy_env().await;
    env.set_var("HEADROOM_PROXY_TOKEN", "local-dummy");
    let (addr, seen) = spawn_sequence(vec![json_response(); 3]).await;
    let app = build_router(test_state(&format!("http://{addr}")));
    for req in [
        Request::builder().method("HEAD").uri("/health"),
        Request::get("/v1/models").header("authorization", "Bearer provider-dummy"),
        Request::get("/agy/v1/models").header("authorization", "Bearer local-dummy"),
        Request::get("/agy/v1/models")
            .header("x-headroom-token", "local-dummy")
            .header("x-headroom-proxy-token", "local-dummy"),
        Request::get("/v1/models")
            .header("authorization", "Bearer local-dummy")
            .header("x-headroom-token", "wrong"),
    ] {
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(!res.headers().contains_key("x-headroom-wrap"));
    }
    for value in ["Bearer local-dummy", "Bearer provider-dummy"] {
        let req = Request::get("/v1/models")
            .header("authorization", value)
            .header("x-headroom-token", "local-dummy")
            .body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);
    }
    // Ordinary Responses clients can authorize the listener without a
    // provider header. That listener credential must stop at the proxy.
    let legacy = Request::post("/v1/responses")
        .header("authorization", "Bearer local-dummy")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(app.oneshot(legacy).await.unwrap().status(), StatusCode::OK);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen[2].starts_with("POST /v1/responses "));
    assert!(!seen[2].to_ascii_lowercase().contains("authorization:"));
    assert!(!seen[2].to_ascii_lowercase().contains("x-headroom-"));
    assert!(seen.iter().all(|r| !r.contains("local-dummy")));
    assert!(!seen[0].to_ascii_lowercase().contains("authorization:"));
    assert!(seen[1].to_ascii_lowercase().contains("authorization: bearer provider-dummy"));
}

#[tokio::test]
async fn wrap_agy_refuses_a_different_listener_upstream() {
    let _env = isolated_proxy_env().await;
    let (addr, seen) = spawn_sequence(vec![json_response()]).await;
    let app = build_router(test_state(&format!("http://{addr}")));
    let probe = || Request::builder().method("HEAD").uri("/health").body(Body::empty()).unwrap();
    let res = app.clone().oneshot(probe()).await.unwrap();
    assert_eq!(res.headers()["x-headroom-wrap"], "agents-v1");
    for req in [
        Request::post("/agy/v1/chat/completions"),
        Request::get("/agy/v1/models"),
        Request::get("/agy/v1/unsupported"),
        Request::get("/agy?mode=list"),
        Request::get("/p/example/agy/v1/models"),
        Request::post("/p/example/agy/v1/chat/completions"),
    ] {
        let req = req.header("authorization", "Bearer dummy").body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert!(matches!(res.status(), StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND));
    }
    assert!(seen.lock().unwrap().is_empty());
    // Local HEAD handler only; no provider request.
    let app = build_router(test_state("https://api.openai.com"));
    let res = app.oneshot(probe()).await.unwrap();
    assert_eq!(res.headers()["x-headroom-wrap"], "agents-openai-v1");
}

#[tokio::test]
async fn security_favicon_compress_retrieve_and_stats_endpoints() {
    let _env = isolated_proxy_env().await;
    _env.set_var("HEADROOM_PROXY_TOKEN", "secret");
    let state = test_state("http://127.0.0.1:9");
    let app = build_router(state);

    let get = |path: &str, token: bool, origin: Option<&str>| {
        let mut b = Request::builder().method("GET").uri(path);
        if token {
            b = b.header("authorization", "Bearer secret");
        }
        if let Some(o) = origin {
            b = b.header("origin", o);
        }
        b.body(Body::empty()).unwrap()
    };
    for path in ["/stats", "/v1/messages", "/v1/other", "/p/example/v1/other"] {
        assert_eq!(
            app.clone()
                .oneshot(get(path, false, None))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(get("/livez", false, None))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.clone()
            .oneshot(get("/stats", true, Some("https://evil.example")))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(get("/favicon.ico", true, None))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/compress")
                .header("authorization", "Bearer secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"claude-sonnet","messages":[{"role":"user","content":"hello"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(v.get("messages").is_some());
    assert!(v.get("tokens_before").is_some());
    assert!(v.get("tokens_saved").is_some());
    assert!(v.get("transforms").is_some());

    let resp = app
        .clone()
        .oneshot(get("/v1/retrieve/stats", true, None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["entries"], serde_json::json!(0));
    assert!(v["max_entries"].as_u64().unwrap() > 0);
    assert!(v["ttl_secs"].as_u64().unwrap() > 0);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/retrieve")
                .header("authorization", "Bearer secret")
                .body(Body::from(r#"{"hash":"aaaaaaaaaaaa"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["status"], serde_json::json!("miss"));

    let resp = app
        .clone()
        .oneshot(get("/stats", true, None))
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["tokens"]["new_input_tokens"], serde_json::json!(0));
    assert_eq!(
        v["tokens"]["new_input_savings_percent"],
        serde_json::json!(0.0)
    );
    assert!(v.get("per_project").is_some());
}

#[tokio::test]
async fn ssrf_override_is_bad_request_and_private_opt_in_routes_to_override() {
    let _env = isolated_proxy_env().await;
    _env.remove_var("HEADROOM_ALLOW_PRIVATE_UPSTREAM");
    let state = test_state("http://127.0.0.1:9");
    let app = build_router(state);
    let body = r#"{"model":"claude-sonnet","messages":[{"role":"user","content":"hi"}]}"#;
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .header("x-headroom-base-url", "http://127.0.0.1:1")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    _env.set_var("HEADROOM_ALLOW_PRIVATE_UPSTREAM", "1");
    let (addr, seen) = spawn_sequence(vec![json_response()]).await;
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .header("x-headroom-base-url", format!("http://{addr}/v1"))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(seen.lock().unwrap()[0].starts_with("POST /v1/messages "));
}

#[tokio::test]
async fn model_router_rewrites_anthropic_model_and_marks_response() {
    let _env = isolated_proxy_env().await;
    _env.set_var("HEADROOM_MODEL_ROUTER_ENABLED", "1");
    _env.set_var(
        "HEADROOM_MODEL_ROUTES",
        r#"[{"match_model_prefix":"claude-opus","target_model":"claude-haiku","reason":"test"}]"#,
    );
    let (addr, seen) = spawn_sequence(vec![json_response()]).await;
    let state = test_state(&format!("http://{addr}"));
    let app = build_router(state);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"claude-opus-4-5","messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("x-headroom-routed-model").unwrap(),
        "claude-haiku"
    );
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(seen.lock().unwrap()[0].contains("claude-haiku"));
}

#[tokio::test]
async fn model_router_ignores_non_object_json_bodies_without_panic() {
    let _env = isolated_proxy_env().await;
    _env.set_var("HEADROOM_MODEL_ROUTER_ENABLED", "1");
    _env.set_var(
        "HEADROOM_MODEL_ROUTES",
        r#"[{"target_model":"claude-haiku","reason":"catch all"}]"#,
    );
    let (addr, seen) = spawn_sequence(vec![json_response(), json_response()]).await;
    let state = test_state(&format!("http://{addr}"));
    let app = build_router(state);

    for body in ["[]", r#""x""#] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "body {body} must forward without panic"
        );
        assert!(resp.headers().get("x-headroom-routed-model").is_none());
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].contains("[]"));
    assert!(seen[1].contains(r#""x""#));
}

#[tokio::test]
async fn ccr_compression_does_not_add_unhandled_retrieve_tool() {
    let _env = isolated_proxy_env().await;
    // The model calls `headroom_retrieve`. The proxy has no handler for that
    // call, so whatever tool the request declares is what the client runs.
    const RETRIEVE_TOOL_USE: &str = concat!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 119\r\n",
        "connection: close\r\n\r\n",
        r#"{"type":"message","role":"assistant","content":[{"type":"tool_use","id":"tu_r","name":"headroom_retrieve","input":{}}]}"#
    );
    let (addr, seen) = spawn_sequence(vec![RETRIEVE_TOOL_USE]).await;
    let app = build_router(test_state(&format!("http://{addr}")));

    let blob = "Abc123+/".repeat(150);
    let rows = serde_json::json!([
        {"id": 0, "msg": "plain object zero"},
        {"id": 1, "msg": "plain object one"},
        {"id": 2, "msg": "plain object two"},
        {"id": 3, "msg": "plain object three"},
        {"id": 4, "payload": blob},
        "plain scalar for mixing"
    ]);
    let client_tools = serde_json::json!([
        {"name": "custom_tool", "input_schema": {"type": "object"}}
    ]);
    let body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "tools": client_tools,
        "messages": [
            {"role": "user", "content": "please summarize"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_1", "name": "custom_tool", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_1", "content": rows.to_string()}
            ]},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "next"},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "final"}
        ]
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let returned: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        returned["content"][0]["name"],
        serde_json::json!("headroom_retrieve"),
        "the retrieve call reaches the client unhandled"
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (_, forwarded_body) = seen[0].split_once("\r\n\r\n").unwrap();
    let forwarded: serde_json::Value = serde_json::from_str(forwarded_body).unwrap();
    assert!(
        forwarded_body.contains("<<ccr:"),
        "the request must have been compressed with a CCR marker: {forwarded_body}"
    );
    assert_eq!(
        forwarded["tools"], client_tools,
        "the proxy must not add a tool it cannot execute, and must keep the client's tools (the prompt-cache prefix) unchanged"
    );
}

#[tokio::test]
async fn anthropic_messages_accepts_bodies_over_axum_default_2mib() {
    let _env = isolated_proxy_env().await;
    let (addr, seen) = spawn_sequence(vec![json_response()]).await;
    let state = test_state(&format!("http://{addr}"));
    let app = build_router(state);
    // Long Claude Code contexts and base64 images routinely exceed axum's
    // 2 MiB `Bytes` extractor default.
    let text = "a".repeat(3 * 1024 * 1024);
    let body = serde_json::json!({
        "model": "claude-sonnet",
        "messages": [{"role": "user", "content": text}],
    })
    .to_string();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (_, forwarded_body) = seen[0].split_once("\r\n\r\n").unwrap();
    let forwarded: serde_json::Value = serde_json::from_str(forwarded_body).unwrap();
    assert_eq!(forwarded["messages"][0]["content"], text);
}

#[tokio::test]
async fn retrieve_endpoint_keeps_2mib_body_limit() {
    let _env = isolated_proxy_env().await;
    let app = build_router(test_state("http://127.0.0.1:1"));
    let resp = app
        .oneshot(
            Request::post("/v1/retrieve")
                .body(Body::from("a".repeat(2 * 1024 * 1024 + 1)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn passthrough_returns_413_when_body_exceeds_limit() {
    let _env = isolated_proxy_env().await;
    let (addr, seen) = spawn_sequence(vec![json_response(), json_response()]).await;
    let app = build_router_with_body_limits(test_state(&format!("http://{addr}")), 512, 1024);
    for path in ["/v1/other", "/p/example/v1/other"] {
        let resp = app
            .clone()
            .oneshot(
                Request::post(path)
                    .body(Body::from(vec![b'a'; 2048]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        let resp = app
            .clone()
            .oneshot(
                Request::post(path)
                    .body(Body::from(vec![b'a'; 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn passthrough_returns_400_on_body_read_failure() {
    let _env = isolated_proxy_env().await;
    let app = build_router(test_state("http://127.0.0.1:1"));
    let stream =
        futures_util::stream::iter([Err::<&[u8], _>(std::io::Error::other("body stream failed"))]);
    let resp = app
        .oneshot(
            Request::post("/v1/other")
                .body(Body::from_stream(stream))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn release_046_provider_routes_preserve_query_and_unparsed_encoding() {
    let _env = isolated_proxy_env().await;
    for (uri, target, payload) in [
        ("/anthropic/v1/messages", "/v1/messages", "{}"),
        ("/p/example/v1/messages", "/v1/messages", "{}"),
        ("/chat/completions", "/v1/chat/completions", "{}"),
        (
            "/p/example/v1/chat/completions",
            "/v1/chat/completions",
            "raw-body",
        ),
        ("/v1/codex/responses", "/v1/responses", "raw-body"),
        ("/p/example/v1/responses", "/v1/responses", "{}"),
    ] {
        let (addr, seen) = spawn_sequence(vec![json_response()]).await;
        let app = build_router(test_state(&format!("http://{addr}")));
        let q = "?beta=true&mode=a%2Bb&mode=B";
        let mut req = Request::builder().method("POST").uri(format!("{uri}{q}"));
        if payload == "raw-body" {
            req = req.header("content-encoding", "gzip");
        }
        let resp = app
            .oneshot(req.body(Body::from(payload)).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with(&format!("POST {target}{q} ")), "{uri}");
        assert!(seen[0].ends_with(payload));
        if payload == "raw-body" {
            assert!(seen[0].to_lowercase().contains("content-encoding: gzip"));
        }
    }
}

#[tokio::test]
async fn release_046_observes_cr_only_sse_without_changing_bytes() {
    let _env = isolated_proxy_env().await;
    const WIRE: &str = "\u{feff}data:{\"text\":\"東京\",\"usage\":{\"prompt_tokens\":15}}\r\rdata:{\"usage\":{\"completion_tokens\":9}}\r\r";
    const RESPONSE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\u{feff}data:{\"text\":\"東京\",\"usage\":{\"prompt_tokens\":15}}\r\rdata:{\"usage\":{\"completion_tokens\":9}}\r\r";
    let (addr, _) = spawn_sequence(vec![RESPONSE]).await;
    let state = test_state(&format!("http://{addr}"));
    let resp = build_router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        axum::body::to_bytes(resp.into_body(), 4096)
            .await
            .unwrap()
            .as_ref(),
        WIRE.as_bytes()
    );
    assert_eq!(state.metrics.get("headroom_new_input_tokens"), 15);
    assert_eq!(state.metrics.get("headroom_output_tokens"), 9);
}

#[tokio::test]
async fn release_046_default_gateway_preserves_short_logs_and_diffs_without_a_store() {
    let _env = isolated_proxy_env().await;
    let mut state = test_state("http://127.0.0.1:9");
    let setup = Arc::get_mut(&mut state).unwrap();
    setup.store = None;
    setup.cache_mode = false;
    let app = build_router(state);
    let log = format!(
        "{}Finished archive review",
        "INFO package installation progress and routing detail\n".repeat(48)
    );
    let diff = format!(
        "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,44 +1,44 @@\n{}-old\n+new",
        " original contract details for the next review\n".repeat(43)
    );
    for raw in [log, diff] {
        assert_eq!(raw.split('\n').count(), 49);
        let body = serde_json::json!({"mode":"default","messages":[
            {"role":"assistant","tool_calls":[{"type":"function","id":"x","function":{"name":"custom_tool","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"x","content":raw},
            {"role":"assistant","content":"ok"}, {"role":"user","content":"next"},
            {"role":"assistant","content":"ok"}, {"role":"user","content":"again"}
        ]});
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/compress")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 16_384)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["messages"], body["messages"]);
        assert_eq!(result["tokens_saved"], 0);
        assert_eq!(result["transforms"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn release_046_gateway_diff_requires_backed_sha256_not_preview_hints() {
    let _env = isolated_proxy_env().await;
    let patch = format!(
        "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,61 +1,61 @@\n{}-before\n+after\n",
        " original contents preserved through retrieval\n".repeat(60)
    );
    let legacy = headroom_core::transforms::DiffCompressor::default()
        .compress(&patch, "")
        .cache_key
        .unwrap();
    let key = headroom_core::ccr::ccr_hash(&patch);
    let body = serde_json::json!({"mode":"default","messages":[
        {"role":"assistant","tool_calls":[{"type":"function","id":"x","function":{"name":"branch_view","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"x","content":patch},
        {"role":"assistant","content":"ok"}, {"role":"user","content":"next"},
        {"role":"assistant","content":"ok"}, {"role":"user","content":"again"}
    ]});
    for enabled in [false, true] {
        let mut state = test_state("http://127.0.0.1:9");
        let settings = Arc::get_mut(&mut state).unwrap();
        settings.cache_mode = false;
        if !enabled {
            settings.store = None;
        }
        let resp = build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/compress")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let data = axum::body::to_bytes(resp.into_body(), 16_384)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let sent = result["messages"][1]["content"].as_str().unwrap();
        if let Some(storage) = &state.store {
            assert!(sent.contains(&key));
            assert!(!sent.contains(&legacy));
            assert_eq!(storage.retrieve(&key).unwrap().original_content, patch);
            assert!(storage.retrieve(&legacy).is_none());
        } else {
            assert_eq!(sent, patch);
        }
    }
}

#[tokio::test]
async fn release_046_lossless_gateway_never_strips_fallback_data() {
    let _env = isolated_proxy_env().await;
    let app = build_router(test_state("http://127.0.0.1:9"));
    let body = serde_json::json!({"mode":"lossless","messages":[{"role":"user","content":[
        {"type":"text","text":"keep"}, {"type":"fallback","data":"also keep"}
    ]}]});
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/compress")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let result: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), 4096).await.unwrap())
            .unwrap();
    assert_eq!(result["messages"], body["messages"]);
}

#[tokio::test]
async fn release_046_listener_auth_never_reaches_upstream_or_alters_bypass() {
    let env = isolated_proxy_env().await;
    env.set_var("HEADROOM_PROXY_TOKEN", "local-secret");
    let (addr, seen) =
        spawn_sequence(vec![json_response(), json_response(), json_response()]).await;
    let app = build_router(test_state(&format!("http://{addr}")));
    let body = r#"{  "input": [{"type":"web_search_call","id":"orphan"}] }"#;
    for (index, (path, expected)) in [
        ("/responses", "/v1/responses"),
        ("/p/project/backend-api/codex/responses", "/v1/responses"),
        ("/p/project/misc/a%2Fb%3Fx", "/misc/a%2Fb%3Fx"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("{path}?mode=a%2Bb"))
            .header("x-headroom-bypass", "true");
        if index == 0 {
            req = req.header("authorization", "Bearer local-secret");
        } else {
            req = req
                .header("authorization", "Bearer mock-vendor")
                .header("x-headroom-token", "local-secret");
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let captured = seen.lock().unwrap();
        assert!(captured[index].starts_with(&format!("POST {expected}?mode=a%2Bb ")));
        assert!(captured[index].ends_with(body));
        assert!(!captured[index].contains("local-secret"));
        assert!(!captured[index].to_ascii_lowercase().contains("x-headroom-"));
        assert_eq!(captured[index].contains("Bearer mock-vendor"), index != 0);
    }
}

#[tokio::test]
async fn native_http_alias_changes_only_the_original_string_token() {
    let env = isolated_proxy_env().await;
    env.set_var("HEADROOM_RESPONSES_NATIVE_WIRE", "yes");
    let (addr, seen) = spawn_sequence(vec![json_response(); 4]).await;
    let app = build_router(test_state(&format!("http://{addr}")));
    let data = serde_json::json!((0..90)
        .map(|i| serde_json::json!({"id":i,"text":"日本語","price":3*i}))
        .collect::<Vec<_>>());
    let output = serde_json::to_string(&data.to_string()).unwrap();
    let raw = format!(
        r#" {{ "messages" : [
        {{"type":"function_call","name":"list","call_id":"1","arguments":"{{}}"}},
        {{"type":"function_call_output","call_id":"1","output":{output}}},
        {{ "type": "unknown", "future" : 1.000e+00 }}, {{}}, {{}}, {{}}
      ], "unchanged":{output} }}  "#
    );
    for (index, (key, value)) in [
        ("x-bedrock-gateway-token", "misrouted"),
        ("content-encoding", "gzip"),
        ("x-headroom-bypass", "true"),
        ("content-digest", "present"),
    ]
    .into_iter()
    .enumerate()
    {
        let req = Request::post("/p/demo/v1/responses")
            .header(key, value)
            .body(Body::from(raw.clone()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let received = seen.lock().unwrap();
        let (headers, body) = received[index].split_once("\r\n\r\n").unwrap();
        assert!(!headers.contains("misrouted"));
        if index == 0 {
            let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
            let replacement = parsed["messages"][1]["output"].to_string();
            assert!(replacement.len() < output.len());
            assert_eq!(body, raw.replacen(&output, &replacement, 1));
        } else {
            assert_eq!(body, raw);
            if key == "content-encoding" {
                assert!(headers.to_lowercase().contains("content-encoding: gzip"));
            }
        }
    }
}

#[tokio::test]
async fn release_046_log_context_and_marker_require_a_retrievable_original() {
    let _env = isolated_proxy_env().await;
    let raw = (0..140)
        .map(|i| {
            if i == 121 {
                "ERROR delivery task failed".to_string()
            } else {
                format!("INFO queue {i}: this delivery requires confirmation")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let modest_saving = format!(
        "{}{}",
        "Finished INFO processing each status entry\n".repeat(40),
        "INFO information about another status entry\n".repeat(20)
    );
    for (log, with_store) in [
        (&raw, false),
        (&modest_saving, false),
        (&modest_saving, true),
        (&raw, true),
    ] {
        let mut state = test_state("http://127.0.0.1:9");
        let setup = Arc::get_mut(&mut state).unwrap();
        setup.cache_mode = false;
        if !with_store {
            setup.store = None;
        }
        let app = build_router(state);
        let input = serde_json::json!({"mode":"default","messages":[
            {"role":"assistant","tool_calls":[{"type":"function","id":"x","function":{"name":"custom_tool","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"x","content":log},
            {"role":"assistant","content":"ok"}, {"role":"user","content":"next"},
            {"role":"assistant","content":"ok"}, {"role":"user","content":"again"}
        ]});
        let req = Request::post("/v1/compress")
            .body(Body::from(input.to_string()))
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 32_768)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if !with_store || log == &modest_saving {
            assert_eq!(result["messages"], input["messages"]);
            assert_eq!(result["transforms"], serde_json::json!([]));
            continue;
        }
        assert_eq!(result["transforms"], serde_json::json!(["log_compressor"]));
        let text = result["messages"][1]["content"].as_str().unwrap();
        let key = headroom_core::ccr::ccr_hash(log);
        assert!(text.starts_with("INFO queue 118:"));
        assert!(text.contains("ERROR delivery task failed"));
        assert!(text.contains("INFO queue 124:"));
        assert!(text.ends_with(&format!(
            "[140 lines compressed to 7. Retrieve more: hash={key}]"
        )));
        let get = Request::get(format!("/v1/retrieve/{key}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(get).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 32_768)
            .await
            .unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(stored["original_content"], *log);
    }
}

#[tokio::test]
async fn zstd_responses_are_decoded_before_transformation_and_forwarding() {
    let _env = isolated_proxy_env().await;
    let (addr, seen) = spawn_sequence(vec![json_response(), json_response()]).await;
    let app = build_router(test_state(&format!("http://{addr}")));
    let input = br#"{"input":[{"type":"web_search_call"},{"type":"message","content":"keep"}]}"#;
    for payload in [&input[..], b"malformed JSON"] {
        let request = Request::post("/v1/responses")
            .header("content-encoding", "ZSTD")
            .header("authorization", "Bearer test")
            .body(Body::from(zstd::encode_all(payload, 1).unwrap()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::OK
        );
    }
    let seen = seen.lock().unwrap();
    for request in seen.iter() {
        let headers = request.split_once("\r\n\r\n").unwrap().0.to_lowercase();
        assert!(!headers.contains("content-encoding"));
        assert!(headers.contains("authorization: bearer test"));
    }
    assert!(seen[1].ends_with("\r\n\r\nmalformed JSON"));
    let body = seen[0].split_once("\r\n\r\n").unwrap().1;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        serde_json::json!({"input":[{"type":"message","content":"keep"}]})
    );
}

#[tokio::test]
async fn responses_reject_oversized_or_corrupt_zstd_before_forwarding() {
    let _env = isolated_proxy_env().await;
    let app = build_router_with_body_limits(test_state("http://127.0.0.1:1"), 64, 128);
    let oversized = zstd::encode_all(&[b'a'; 129][..], 1).unwrap();
    assert!(oversized.len() < 128);
    for path in [
        "/v1/responses",
        "/p/test/v1/codex/responses",
        "/chatgpt/responses",
        "/xai/v1/responses",
        "/grok/v1/responses",
    ] {
        for (data, expected) in [
            (oversized.clone(), StatusCode::PAYLOAD_TOO_LARGE),
            (b"invalid".to_vec(), StatusCode::BAD_REQUEST),
        ] {
            let request = Request::post(path)
                .header("content-encoding", "zstd")
                .body(Body::from(data))
                .unwrap();
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                expected,
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn responses_zstd_preserves_project_queries_and_integrity_bound_bytes() {
    let _env = isolated_proxy_env().await;
    let (addr, seen) = spawn_sequence(vec![json_response(); 4]).await;
    let app = build_router(test_state(&format!("http://{addr}")));
    let uri = "/p/project/v1/codex/responses?mode=a%2Bb&mode=b";
    for guard in [None, Some("x-headroom-bypass"), Some("content-digest"), Some("signature")] {
        let mut request = Request::post(uri).header("content-encoding", "zstd");
        let payload = if let Some(name) = guard {
            request = request.header(name, "true");
            // Deliberately not a zstd frame: a protected body is opaque.
            b"opaque".to_vec()
        } else {
            zstd::encode_all(&b"non-JSON"[..], 1).unwrap()
        };
        let response = app.clone().oneshot(request.body(Body::from(payload)).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    for (index, request) in seen.iter().enumerate() {
        assert!(request.starts_with("POST /v1/responses?mode=a%2Bb&mode=b "));
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert_eq!(body, if index == 0 { "non-JSON" } else { "opaque" });
        assert_eq!(headers.to_lowercase().contains("content-encoding: zstd"), index != 0);
    }
}
