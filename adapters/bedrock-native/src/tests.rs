use super::*;
use axum::body::{to_bytes, Body};
use axum::http::HeaderValue;
use tower::ServiceExt;

const MODEL: &str = "us.anthropic.claude-local-v1:0";
pub(super) const TOKEN: &str = "synthetic-loopback-gateway-token-for-tests";
const FRAMES: &[u8] = b"\0\xffbinary\0stream\x80";
const PAYLOAD: &[u8] = br#"{"messages":[],"future":{"nested":true}}"#;

// In-memory test values only. Not a single variable falls back to the OS.
pub(super) fn fixture(name: &str) -> Option<String> {
    Some(
        match name {
            "HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE" => "true",
            "HEADROOM_PROXY_BEDROCK_REGION" => "us-east-1",
            "HEADROOM_BEDROCK_NATIVE_MODELS" => MODEL,
            "HEADROOM_BEDROCK_NATIVE_GATEWAY_TOKEN" => TOKEN,
            "HEADROOM_BEDROCK_NATIVE_ACCESS_KEY_ID" => "SYNTHETIC",
            "HEADROOM_BEDROCK_NATIVE_SECRET_ACCESS_KEY" => "mock-only",
            "HEADROOM_BEDROCK_NATIVE_SESSION_TOKEN" => "synthetic-session",
            _ => return None,
        }
        .to_owned(),
    )
}

#[tokio::test]
async fn off_by_default_no_ambient_credentials_or_untrusted_origins() {
    assert!(configure(|_| None).await.is_err());
    for name in [
        "HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE",
        "HEADROOM_PROXY_BEDROCK_REGION",
        "HEADROOM_BEDROCK_NATIVE_MODELS",
        "HEADROOM_BEDROCK_NATIVE_GATEWAY_TOKEN",
        "HEADROOM_BEDROCK_NATIVE_ACCESS_KEY_ID",
        "HEADROOM_BEDROCK_NATIVE_SECRET_ACCESS_KEY",
    ] {
        assert!(configure(|k| if k == name { None } else { fixture(k) })
            .await
            .is_err());
    }
    assert!(configure(|k| if k == "HEADROOM_PROXY_BEDROCK_ENDPOINT" {
        Some("https://not-authorized.invalid".into())
    } else {
        fixture(k)
    })
    .await
    .is_err());
    for region in ["", "us-east-1.invalid", "a/b-c-1", "us@x-e-1"] {
        assert!(runtime_url(region).is_err());
    }
    let signer = configure(fixture).await.unwrap();
    assert!(signer.destination("other", "invoke", None).is_err());
    assert!(signer.destination(MODEL, "other", None).is_err());
    assert!(signer
        .destination(MODEL, "invoke", Some("X-Amz-Signature=old"))
        .is_err());
    assert!(!valid_model("../x"));
    assert!(!valid_model("x/%2e%2e"));
    let mut h = HeaderMap::new();
    h.append(AUTH, HeaderValue::from_static(TOKEN));
    h.append(AUTH, HeaderValue::from_static(TOKEN));
    assert!(!signer.authorized(&h));
}

#[tokio::test]
async fn deterministic_offline_aws_sdk_signature_binds_final_bytes() {
    let mut signer = configure(fixture).await.unwrap();
    let arn = "arn:aws:bedrock:us-east-1:000000000000:application-inference-profile/example";
    signer.allowed.insert(arn.to_owned());
    let url = signer
        .destination(arn, "invoke", Some("a=1&a=%2B"))
        .unwrap();
    assert_eq!(
        url.host_str(),
        Some("bedrock-runtime.us-east-1.amazonaws.com")
    );
    assert!(url.as_str().ends_with("profile%2Fexample/invoke?a=1&a=%2B"));
    let instant = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let sign_bytes = |body: &'static [u8]| {
        signer.signed(
            Method::POST,
            url.clone(),
            HeaderMap::new(),
            Bytes::from_static(body),
            instant,
        )
    };
    let req = sign_bytes(PAYLOAD).await.unwrap();
    let h = req.headers();
    assert_eq!(h["x-amz-date"], "20231114T221320Z");
    assert_eq!(h["x-amz-security-token"], "synthetic-session");
    assert_eq!(
        h["x-amz-content-sha256"],
        hex::encode(Sha256::digest(PAYLOAD))
    );
    let auth = h["authorization"].to_str().unwrap();
    assert!(auth.starts_with(
        "AWS4-HMAC-SHA256 Credential=SYNTHETIC/20231114/us-east-1/bedrock/aws4_request,"
    ));
    assert_eq!(
        sign_bytes(PAYLOAD).await.unwrap().headers()["authorization"],
        auth
    );
    assert_ne!(
        sign_bytes(b"changed").await.unwrap().headers()["authorization"],
        auth
    );
    assert_eq!(req.body().unwrap().as_bytes().unwrap(), PAYLOAD);
}

#[tokio::test]
async fn all_four_routes_require_gateway_auth_and_resign_for_a_loopback_mock() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = Router::new().fallback(move |r: Request| {
        let tx = tx.clone();
        async move {
            let (parts, body) = r.into_parts();
            let query = parts.uri.query().unwrap_or_default().to_owned();
            tx.send((parts, to_bytes(body, 1024).await.unwrap()))
                .unwrap();
            match query.as_str() {
                "redirect" => {
                    (StatusCode::TEMPORARY_REDIRECT, [("location", "/no-follow")]).into_response()
                }
                "limited" => (StatusCode::TOO_MANY_REQUESTS, "throttled").into_response(),
                _ => (
                    [("content-type", "application/vnd.amazon.eventstream")],
                    FRAMES,
                )
                    .into_response(),
            }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut signer = configure(fixture).await.unwrap();
    signer.endpoint = Url::parse(&format!("http://{addr}/")).unwrap();
    let app = router(signer);
    let req = |action: &str, token: &'static str| {
        Request::post(format!("/model/us.anthropic.claude-local-v1%3A0/{action}"))
            .header(AUTH, token)
            .header("authorization", "Bearer stale")
            .header("x-amz-security-token", "wrong-session")
            .header("x-amz-content-sha256", "wrong-hash")
            .header("x-headroom-token", "local")
            .header("cookie", "private")
            .header("x-amzn-bedrock-trace", "ENABLED")
            .header("accept", "application/vnd.amazon.eventstream")
            .header("content-type", "application/json")
            .body(Body::from(PAYLOAD))
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(req("invoke", "unauthorized"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.clone()
            .oneshot(req("other", TOKEN))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(rx.try_recv().is_err());
    for action in [
        "invoke",
        "invoke-with-response-stream",
        "converse",
        "converse-stream",
    ] {
        let result = app.clone().oneshot(req(action, TOKEN)).await.unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(to_bytes(result.into_body(), 1024).await.unwrap(), FRAMES);
        let (parts, body) = rx.recv().await.unwrap();
        assert_eq!(parts.uri.path(), format!("/model/{MODEL}/{action}"));
        assert_eq!(body, PAYLOAD);
        let h = parts.headers;
        assert_eq!(h["host"], addr.to_string());
        assert_eq!(h["x-amzn-bedrock-trace"], "ENABLED");
        assert_eq!(h["x-amz-security-token"], "synthetic-session");
        assert_eq!(
            h["x-amz-content-sha256"],
            hex::encode(Sha256::digest(&body))
        );
        assert!(h["authorization"]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=SYNTHETIC/"));
        for internal in [AUTH, "cookie", "x-headroom-token"] {
            assert!(!h.contains_key(internal));
        }
    }
    for (suffix, code) in [
        ("redirect", StatusCode::BAD_GATEWAY),
        ("limited", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let response = app
            .clone()
            .oneshot(req(&format!("invoke?{suffix}"), TOKEN))
            .await
            .unwrap();
        assert_eq!(response.status(), code);
        assert!(response.headers().get("location").is_none());
        assert_eq!(rx.recv().await.unwrap().0.uri.query(), Some(suffix));
        assert!(rx.try_recv().is_err());
    }
    server.abort();
}

// Optional cross-process check against an explicitly supplied trusted build of
// the main proxy. The adapter and provider are both local test servers.
#[tokio::test]
#[ignore = "set HEADROOM_TEST_PROXY_BINARY to the local headroom CLI executable"]
async fn proxy_to_signer_to_local_mock() {
    struct Proxy(std::process::Child);
    impl Drop for Proxy {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mock_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_socket.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = Router::new().fallback(move |request: Request| {
        let tx = tx.clone();
        async move {
            let (parts, body) = request.into_parts();
            tx.send((parts, to_bytes(body, 64 * 1024).await.unwrap()))
                .unwrap();
            (
                [("content-type", "application/vnd.amazon.eventstream")],
                FRAMES,
            )
        }
    });
    let provider = tokio::spawn(async move { axum::serve(mock_socket, mock).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = format!("http://{}", listener.local_addr().unwrap());
    let mut signer = configure(fixture).await.unwrap();
    signer.endpoint = Url::parse(&format!("http://{mock_addr}/")).unwrap();
    let local = tokio::spawn(async move { axum::serve(listener, router(signer)).await.unwrap() });
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let proxy_token = "synthetic-proxy-only";
    let mut cli = Proxy(
        std::process::Command::new(std::env::var_os("HEADROOM_TEST_PROXY_BINARY").unwrap())
            .env_clear()
            .env("HEADROOM_STATELESS", "true")
            .env("HEADROOM_PROXY_TOKEN", proxy_token)
            .env("BEDROCK_TARGET_API_URL", &gateway)
            .env("ANTHROPIC_TARGET_API_URL", "http://127.0.0.1:1")
            .env("OPENAI_TARGET_API_URL", "http://127.0.0.1:1")
            .args([
                "proxy",
                "--host",
                "127.0.0.1",
                "--mode",
                "token",
                "--port",
                &addr.port().to_string(),
            ])
            .spawn()
            .unwrap(),
    );
    let http = client().unwrap();
    let url = format!("http://{addr}/model/{MODEL}/invoke-with-response-stream");
    for _ in 0..100 {
        if http
            .get(format!("http://{addr}/livez"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        assert!(cli.0.try_wait().unwrap().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let rows = vec![r#"{    \"id\": 123,    \"value\": \"ordinary data\"    }"#; 80].join(", ");
    let payload = r#"{"anthropic_version":"bedrock-2023-05-31","max_tokens":42,
        "messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"list","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"[ROWS]"}]},
        {"role":"assistant","content":"okay"},{"role":"user","content":"next"},
        {"role":"assistant","content":"okay"},{"role":"user","content":"done"}]}"#.replace("ROWS",&rows);
    let call = |proxy: &'static str, gateway: &'static str| {
        http.post(&url)
            .header("x-headroom-token", proxy)
            .header(AUTH, gateway)
            .header("accept", "application/vnd.amazon.eventstream")
            .header("content-type", "application/json")
            .body(payload.clone())
            .send()
    };
    assert_eq!(
        call("wrong", TOKEN).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(proxy_token, "wrong").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(rx.try_recv().is_err());
    let result = call(proxy_token, TOKEN).await.unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(result.bytes().await.unwrap(), FRAMES);
    let (parts, body) = rx.recv().await.unwrap();
    assert!(body.len() < payload.len());
    assert_eq!(
        std::str::from_utf8(&body)
            .unwrap()
            .matches("ordinary data")
            .count(),
        80
    );
    assert_eq!(
        parts.headers["x-amz-content-sha256"],
        hex::encode(Sha256::digest(&body))
    );
    assert!(parts.headers["authorization"]
        .to_str()
        .unwrap()
        .starts_with("AWS4-HMAC-SHA256 Credential=SYNTHETIC/"));
    for name in [AUTH, "x-headroom-token"] {
        assert!(!parts.headers.contains_key(name));
    }
    assert!(rx.try_recv().is_err());
    local.abort();
    provider.abort();
}

#[tokio::test]
async fn default_and_binary_responses_capture_usage_and_stop_authenticated() {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let mut expected = eventstream::tests::encode("messageStop", br#"{"stopReason":"end_turn"}"#);
    expected.extend(eventstream::tests::encode(
        "metadata",
        br#"{"usage":{"inputTokens":7,"outputTokens":2}}"#,
    ));
    let frames = expected.clone();
    let mock = Router::new().fallback(move |h: HeaderMap| {
        let b = frames.clone();
        async move {
            assert_eq!(h["accept"], eventstream::BINARY);
            assert!(!h.contains_key(AUTH));
            (
                [(
                    "content-type",
                    "application/vnd.amazon.eventstream; protocol=test",
                )],
                b,
            )
        }
    });
    let server = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
    let mut signer = configure(fixture).await.unwrap();
    signer.endpoint = Url::parse(&format!("http://{addr}/")).unwrap();
    let app = router(signer);
    for accept in [
        None,
        Some("*/*"),
        Some("text/event-stream"),
        Some("text/event-stream, Application/Vnd.Amazon.EventStream;q=0.9"),
    ] {
        let mut req = Request::post(format!("/model/{MODEL}/converse-stream")).header(AUTH, TOKEN);
        if let Some(value) = accept {
            req = req.header("accept", value);
        }
        let resp = app
            .clone()
            .oneshot(req.body(Body::from(PAYLOAD)).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let (parts, body) = resp.into_parts();
        let bytes = to_bytes(body, 1024).await.unwrap();
        if accept.is_some_and(|v| v.contains("Amazon")) {
            assert_eq!(bytes, expected);
        } else {
            assert_eq!(parts.headers["content-type"], "text/event-stream");
            assert_eq!(bytes,"data: {\"stopReason\":\"end_turn\"}\n\ndata: {\"usage\":{\"inputTokens\":7,\"outputTokens\":2}}\n\n");
        }
    }
    let unauthorized = app
        .clone()
        .oneshot(Request::get("/stats").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let stats = app
        .oneshot(
            Request::get("/stats")
                .header(AUTH, TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let usage: serde_json::Value =
        serde_json::from_slice(&to_bytes(stats.into_body(), 2048).await.unwrap()).unwrap();
    assert_eq!(usage["completed"], 4);
    assert_eq!(usage["input_tokens"], 28);
    assert_eq!(usage["output_tokens"], 8);
    assert_eq!(usage["last_stop_reason"], "end_turn");
    server.abort();
}

fn adapter_args(values: &[&str]) -> Vec<std::ffi::OsString> {
    values
        .iter()
        .copied()
        .map(std::ffi::OsString::from)
        .collect()
}

#[tokio::test]
async fn startup_controls_bind_the_regional_origin_and_signature() {
    let args = adapter_args(&[
        "--bedrock-endpoint=https://bedrock-runtime.us-west-2.amazonaws.com",
        "--bedrock-region",
        "us-west-2",
        "--bedrock-validate-eventstream-crc=true",
    ]);
    let signer = startup::load(args, |k| fixture(k).map(Into::into))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(signer.region, "us-west-2");
    let url = signer.destination(MODEL, "invoke", None).unwrap();
    assert_eq!(
        url.host_str(),
        Some("bedrock-runtime.us-west-2.amazonaws.com")
    );
    let signed = signer
        .signed(
            Method::POST,
            url,
            HeaderMap::new(),
            Bytes::from_static(PAYLOAD),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )
        .await
        .unwrap();
    assert!(signed.headers()["authorization"]
        .to_str()
        .unwrap()
        .contains("/20231114/us-west-2/bedrock/aws4_request,"));
    assert!(signer.destination("different", "invoke", None).is_err());
}

#[tokio::test]
async fn startup_controls_keep_explicit_opt_in_and_crc() {
    let env = |k: &str| match k {
        "HEADROOM_PROXY_BEDROCK_ENDPOINT" => {
            Some("https://bedrock-runtime.us-east-1.amazonaws.com/".into())
        }
        "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC" => Some("true".into()),
        _ => fixture(k).map(Into::into),
    };
    let signer = startup::load([], env).await.unwrap().unwrap();
    assert_eq!(signer.endpoint, runtime_url("us-east-1").unwrap());
    let args = adapter_args(&[
        "--bedrock-region=us-east-1",
        "--bedrock-validate-eventstream-crc",
        "true",
    ]);
    let without_region = |k: &str| {
        if k == "HEADROOM_PROXY_BEDROCK_REGION" {
            None
        } else {
            env(k)
        }
    };
    assert!(startup::load([], without_region).await.is_err());
    assert!(startup::load(args.clone(), without_region)
        .await
        .unwrap()
        .is_some());
    assert!(startup::load(args, |_| None).await.is_err());
    assert!(startup::load([], |k| {
        if k == "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC" {
            Some("false".into())
        } else {
            env(k)
        }
    })
    .await
    .is_err());
    // The pinned east endpoint cannot silently follow a west region override.
    assert!(
        startup::load(adapter_args(&["--bedrock-region=us-west-2"]), env)
            .await
            .is_err()
    );
    for arg in ["-h", "--help"] {
        assert!(startup::load(adapter_args(&[arg]), |_| panic!(
            "help read the environment"
        ))
        .await
        .unwrap()
        .is_none());
    }
}

#[tokio::test]
async fn startup_controls_refuse_untrusted_destinations_and_unknown_flags() {
    let env = |k: &str| fixture(k).map(Into::into);
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let invalid = || OsString::from_vec(vec![0xff]);
        assert!(
            startup::load([OsString::from("--bedrock-region"), invalid()], env)
                .await
                .is_err()
        );
        for name in [
            "HEADROOM_PROXY_BEDROCK_REGION",
            "HEADROOM_PROXY_BEDROCK_ENDPOINT",
            "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC",
        ] {
            assert!(
                startup::load([], |k| if k == name { Some(invalid()) } else { env(k) })
                    .await
                    .is_err()
            );
        }
    }
    for value in [
        "https://bedrock-runtime.us-east-1.amazonaws.com:443",
        "https://bedrock-runtime.us-east-1.amazonaws.com/.",
        "https://bedrock-runtime.us-east-1.amazonaws.com/?q=synthetic",
        "https://bedrock-runtime.us-east-1.amazonaws.com/#synthetic",
        "https://synthetic@bedrock-runtime.us-east-1.amazonaws.com",
        "https://bedrock-runtime.us-west-2.amazonaws.com",
        "https://bedrock-runtime.us-east-1.amazonaws.com.invalid",
        "http://127.0.0.1:8789",
    ] {
        let err = startup::load(adapter_args(&["--bedrock-endpoint", value]), env)
            .await
            .err()
            .unwrap();
        assert_eq!(err, "expected the fixed regional Bedrock endpoint");
    }
    for args in [
        &["--bedrock-validate-eventstream-crc=false"][..],
        &["--bedrock-validate-eventstream-crc", "1"],
        &["--bedrock-region="],
        &["--bedrock-region"],
        &[
            "--bedrock-region=us-east-1",
            "--bedrock-region",
            "us-east-1",
        ],
        &["--bedrock-region", "--help"],
        &["--aws-profile", "synthetic"],
        &["--enable-bedrock-native=true"],
        &["--help", "--bedrock-region", "us-east-1"],
    ] {
        assert!(startup::load(adapter_args(args), env).await.is_err());
    }
}
