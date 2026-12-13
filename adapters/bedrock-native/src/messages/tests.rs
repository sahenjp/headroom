//! Real HTTP requests through the public router, a real SigV4 signer with
//! synthetic credentials, and a second loopback HTTP server standing in for AWS.
use super::*;
use crate::eventstream::tests::encode;
use crate::tests::{fixture, TOKEN};
use crate::{client, configure, router, AUTH};
use axum::body::Body;
use axum::http::request::Parts;
use axum::Router;
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::stream;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

mod converse_fixtures;
mod invoke_json;

const PROFILE: &str =
    "arn:aws:bedrock:us-east-1:000000000000:application-inference-profile/testprofile";
const WRONG_REGION: &str =
    "arn:aws:bedrock:eu-west-1:000000000000:application-inference-profile/testprofile";
const LATEST: &str = "us.anthropic.claude-haiku-4-5-20251001-v1:0";
const PRIOR: &str = "us.anthropic.claude-haiku-4-5-20250601-v1:0";
const SONNET: &str = "global.anthropic.claude-sonnet-4-6";

struct Test {
    http: reqwest::Client,
    url: String,
    requests: mpsc::UnboundedReceiver<(Parts, Bytes)>,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Test {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Test {
    async fn start(enabled: bool, responses: Vec<Response>) -> Self {
        Self::setup(enabled, false, responses).await
    }

    async fn setup(enabled: bool, converse: bool, responses: Vec<Response>) -> Self {
        let (tx, requests) = mpsc::unbounded_channel();
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let aws = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", aws.local_addr().unwrap());
        let mock = Router::new().fallback(move |req: Request| {
            let queue = queue.clone();
            let tx = tx.clone();
            async move {
                let (parts, body) = req.into_parts();
                tx.send((parts, to_bytes(body, 64 * 1024).await.unwrap()))
                    .unwrap();
                queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected AWS call")
            }
        });
        let fake = tokio::spawn(async move { axum::serve(aws, mock).await.unwrap() });
        let mut signer = configure(|key| match key {
            "HEADROOM_BEDROCK_NATIVE_MESSAGES" if enabled => Some("true".into()),
            "HEADROOM_BEDROCK_NATIVE_CONVERSE_MESSAGES" if converse => Some("true".into()),
            "HEADROOM_BEDROCK_NATIVE_COUNT_TOKENS" => Some("true".into()),
            "HEADROOM_BEDROCK_NATIVE_MODELS" => Some(format!("{LATEST},{PRIOR},{SONNET},other.model,us.anthropic.claude-disabled,{PROFILE},{WRONG_REGION}")),
            "HEADROOM_BEDROCK_MODEL_MAP" => Some(format!(
                "ops-local=bedrock/invoke/{SONNET},converse-only=bedrock/converse/{SONNET},claude-disabled=mantle/anthropic.claude-disabled,claude-local-20260101={PROFILE},bad-region={WRONG_REGION},wrong-vendor=converse/other.model"
            )),
            _ => fixture(key),
        }).await.unwrap();
        signer.endpoint = endpoint.parse().unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let adapter =
            tokio::spawn(async move { axum::serve(socket, router(signer)).await.unwrap() });
        Self {
            http: client().unwrap(),
            url,
            requests,
            tasks: [fake, adapter],
        }
    }

    fn post(&self, input: Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}/v1/messages?beta=true", self.url))
            .header(AUTH, TOKEN)
            .header("content-type", "application/json; charset=utf-8")
            .header("x-headroom-token", "local-private")
            .header("cookie", "unsafe")
            .header("authorization", "Bearer stale")
            .header("x-amz-security-token", "stale")
            .header("x-amzn-bedrock-trace", "ENABLED")
            .header("x-api-key", "placeholder")
            .body(input.to_string())
    }

    fn signed_request(&mut self, expected: &str, stream: bool) -> Value {
        let (parts, body) = self.requests.try_recv().unwrap();
        assert_eq!(parts.method, Method::POST);
        assert_eq!(parts.uri.to_string(), expected);
        let h = parts.headers;
        assert!(h["authorization"]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 Credential=SYNTHETIC/"));
        assert_eq!(h["x-amz-security-token"], "synthetic-session");
        assert_eq!(
            h["x-amz-content-sha256"],
            hex::encode(Sha256::digest(&body))
        );
        for key in [
            AUTH,
            "x-headroom-token",
            "x-api-key",
            "cookie",
            "x-amzn-bedrock-trace",
        ] {
            assert!(!h.contains_key(key));
        }
        assert_eq!(h["content-type"], "application/json");
        let converse = expected.ends_with("/converse") || expected.ends_with("/converse-stream");
        assert_eq!(
            h["accept"],
            if stream {
                eventstream::BINARY
            } else {
                "application/json"
            }
        );
        if stream && !converse {
            assert_eq!(h["x-amzn-bedrock-accept"], "application/json");
        } else {
            assert!(!h.contains_key("x-amzn-bedrock-accept"));
        }
        let value: Value = serde_json::from_slice(&body).unwrap();
        if converse {
            for key in [
                "model",
                "anthropic_version",
                "stream",
                "api_key",
                "endpoint",
                "guardrailConfig",
                "requestMetadata",
            ] {
                assert!(value.get(key).is_none());
            }
        } else {
            assert!(body.starts_with(br#"{"anthropic_version":"bedrock-2023-05-31","#));
        }
        value
    }

    async fn stats(&self) -> Value {
        let reply = self
            .http
            .get(format!("{}/stats", self.url))
            .header(AUTH, TOKEN)
            .send()
            .await
            .unwrap();
        serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap()
    }
}

fn request(model: &str, stream: bool) -> Value {
    json!({"model":model,"stream":stream,"max_tokens":2048,
        "system":[{"type":"text","text":"brief","cache_control":{"type":"ephemeral"}}],
        "messages":[{"role":"user","content":"hello"}],
        "thinking":{"type":"enabled","budget_tokens":1024,"display":"updates"},
        "tools":[{"name":"read","input_schema":{"type":"object"}},{"name":"x".repeat(65)}],
        "context_management":{"edits":[]},"anthropic_version":"spoofed",
        "endpoint":"https://not-permitted.invalid","api_key":"unused"})
}

fn message() -> Value {
    json!({"type":"message","id":"msg_sample","role":"assistant","model":"provider-name",
        "content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","stop_sequence":null,
        "usage":{"input_tokens":500,"cache_read_input_tokens":4000,"cache_creation_input_tokens":500,"output_tokens":50},
        "amazon-bedrock-invocationMetrics":{"inputTokenCount":5000}})
}

#[tokio::test]
async fn off_by_default_auth_and_model_pins_fail_before_inference() {
    let mut off = Test::start(false, vec![]).await;
    let input = request("ops-local", false);
    assert_eq!(
        off.post(input.clone()).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert!(off.requests.try_recv().is_err());
    let mut t = Test::start(true, vec![]).await;
    for (name, value, status) in [
        (AUTH, TOKEN, StatusCode::UNAUTHORIZED),
        (
            "origin",
            "https://example.invalid",
            StatusCode::UNAUTHORIZED,
        ),
        ("x-headroom-base-url", "https://example.invalid", BAD),
        (
            "content-encoding",
            "gzip",
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ] {
        assert_eq!(
            t.post(input.clone())
                .header(name, value)
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
    let missing = t
        .http
        .post(format!("{}/v1/messages", t.url))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    for id in [
        "other.model",
        "claude-disabled",
        "converse-only",
        "claude-local",
        "unlisted",
        "eu.anthropic.claude-sonnet-4-6",
        "anthropic.claude-sonnet-4-6",
        "bedrock/../../invoke",
        "ops-local?token=secret",
    ] {
        assert_eq!(
            t.post(request(id, false)).send().await.unwrap().status(),
            BAD
        );
    }
    for (key, value) in [
        ("stream", json!("false")),
        ("max_tokens", json!(-1)),
        ("messages", json!([])),
        ("tools", json!([{"name":null}])),
        ("model", json!(42)),
    ] {
        let mut bad = input.clone();
        bad[key] = value;
        assert_eq!(t.post(bad).send().await.unwrap().status(), BAD);
    }
    let malformed = t.post(input).body("{").send().await.unwrap();
    assert_eq!(malformed.status(), BAD);
    let mantle = t
        .http
        .post(format!("{}/v1/messages/count_tokens", t.url))
        .header(AUTH, TOKEN)
        .body(request("claude-disabled", false).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(mantle.status(), BAD);
    assert!(t.requests.try_recv().is_err());
}

#[tokio::test]
async fn signed_invoke_matches_alias_and_count_contract_without_double_counting() {
    let mut t = Test::start(
        true,
        vec![
            Json(message()).into_response(),
            Json(json!({"inputTokens":42})).into_response(),
        ],
    )
    .await;
    let mut input = request("claude-haiku-4-5[1m]", false);
    let response = t.post(input.clone()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
    assert_eq!(result["model"], "claude-haiku-4-5");
    assert_eq!(result["content"], message()["content"]);
    assert_eq!(result["usage"], message()["usage"]);
    assert!(result.get("amazon-bedrock-invocationMetrics").is_none());
    let wire = t.signed_request(&format!("/model/{LATEST}/invoke"), false);
    assert_eq!(
        wire,
        json!({"anthropic_version":"bedrock-2023-05-31",
        "messages":input["messages"],"system":input["system"],"tools":[input["tools"][0]],
        "max_tokens":2048,"thinking":{"type":"enabled","budget_tokens":1024}})
    );
    let stats = t.stats().await;
    assert_eq!(stats["input_tokens"], 500);
    assert_eq!(stats["cache_read_input_tokens"], 4000);
    assert_eq!(stats["cache_creation_input_tokens"], 500);
    assert_eq!(stats["output_tokens"], 50);
    input["tools"] = wire["tools"].clone();
    let count = t
        .http
        .post(format!("{}/v1/messages/count_tokens", t.url))
        .header(AUTH, TOKEN)
        .body(input.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(count.status(), StatusCode::OK);
    let (parts, body) = t.requests.try_recv().unwrap();
    assert_eq!(
        parts.uri.path(),
        "/model/anthropic.claude-haiku-4-5-20251001-v1:0/count-tokens"
    );
    let envelope: Value = serde_json::from_slice(&body).unwrap();
    let raw = STANDARD
        .decode(envelope["input"]["invokeModel"]["body"].as_str().unwrap())
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), wire);
}

fn chunk(value: Value) -> Vec<u8> {
    let wrapper = json!({"bytes":STANDARD.encode(value.to_string())});
    encode("chunk", wrapper.to_string().as_bytes())
}

fn start() -> Vec<u8> {
    let mut first = message();
    first["content"] = json!([]);
    first["stop_reason"] = Value::Null;
    first["usage"]["output_tokens"] = json!(1);
    chunk(
        json!({"type":"message_start","message":first, "metadata":{"usage":{"inputTokens":5000}},
        "diagnostic":"private diagnostic"}),
    )
}

fn streaming(bytes: Vec<u8>) -> Response {
    let chunks = bytes
        .chunks(7)
        .map(|b| Ok::<_, std::io::Error>(Bytes::copy_from_slice(b)))
        .collect::<Vec<_>>();
    (
        [("content-type", eventstream::BINARY)],
        Body::from_stream(stream::iter(chunks)),
    )
        .into_response()
}

#[tokio::test]
async fn fragmented_eventstream_has_one_start_and_terminal_disjoint_usage() {
    let mut bytes = start();
    for value in [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK\nevent: forged"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":50}}),
        json!({"type":"message_stop","amazon-bedrock-invocationMetrics":{"inputTokenCount":5000}}),
    ] {
        bytes.extend(chunk(value));
    }
    let mut t = Test::start(true, vec![streaming(bytes)]).await;
    let r = t
        .post(request("ops-local", true))
        .header("accept", eventstream::BINARY)
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    let text = r.text().await.unwrap();
    let events = text
        .split("\n\n")
        .filter(|s| !s.is_empty())
        .map(|s| {
            let (name, data) = s.split_once("\ndata: ").unwrap();
            let v: Value = serde_json::from_str(data).unwrap();
            assert_eq!(name, format!("event: {}", v["type"].as_str().unwrap()));
            v
        })
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 6);
    assert_eq!(events[0]["message"]["model"], "ops-local");
    assert_eq!(events[0]["message"]["usage"]["input_tokens"], 500);
    assert_eq!(events[4]["usage"], message()["usage"]);
    assert_eq!(events[5], json!({"type":"message_stop"}));
    assert!(!text.contains("invocationMetrics") && !text.contains("\nevent: forged"));
    let wire = t.signed_request(
        &format!("/model/{SONNET}/invoke-with-response-stream"),
        true,
    );
    assert!(wire.get("stream").is_none());
    let stats = t.stats().await;
    assert_eq!(stats["completed"], 1);
    assert_eq!(stats["failed"], 0);
    assert_eq!(stats["input_tokens"], 500);
    assert_eq!(stats["cache_read_input_tokens"], 4000);
    assert_eq!(stats["cache_creation_input_tokens"], 500);
    assert_eq!(stats["output_tokens"], 50);
    assert_eq!(stats["last_stop_reason"], "end_turn");
}

#[tokio::test]
async fn invalid_or_incomplete_streams_never_report_a_successful_turn() {
    let mut crc = start();
    *crc.last_mut().unwrap() ^= 1;
    let mut partial = start();
    partial.pop();
    let bad = [
        vec![],
        crc,
        partial,
        start(),
        [start(), start()].concat(),
        encode("chunk", br#"{"bytes":"not base64!"}"#),
        encode("exception", b"private diagnostic"),
        chunk(json!({"type":"error","error":{"message":"private diagnostic"}})),
        chunk(json!({"type":"message_stop"})),
        chunk(json!({"type":"message_start","message":42})),
    ];
    let n = bad.len();
    let mut t = Test::start(true, bad.into_iter().map(streaming).collect()).await;
    for _ in 0..n {
        let reply = t
            .post(request("ops-local", true))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(reply.matches("event: error\n").count(), 1);
        assert!(!reply.contains("private diagnostic") && !reply.contains("event: message_stop"));
        t.signed_request(
            &format!("/model/{SONNET}/invoke-with-response-stream"),
            true,
        );
    }
    let stats = t.stats().await;
    assert_eq!(stats["failed"], n);
    assert_eq!(stats["input_tokens"], 0);
}

#[tokio::test]
async fn provider_errors_redirects_and_wrong_media_are_sanitized() {
    let mut t = Test::start(
        true,
        vec![
            (StatusCode::TEMPORARY_REDIRECT, [("location", "/no-replay")]).into_response(),
            (StatusCode::FORBIDDEN, "private diagnostic").into_response(),
            (StatusCode::TOO_MANY_REQUESTS, "private diagnostic").into_response(),
            Json(json!({"type":"error","message":"private diagnostic"})).into_response(),
            "private diagnostic".into_response(),
            Json(message()).into_response(),
        ],
    )
    .await;
    for (stream, status, kind) in [
        (false, UPSTREAM, "api_error"),
        (false, StatusCode::FORBIDDEN, "permission_error"),
        (false, StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
        (false, UPSTREAM, "api_error"),
        (false, UPSTREAM, "api_error"),
        (true, UPSTREAM, "api_error"),
    ] {
        let reply = t
            .post(request(&format!("bedrock/{SONNET}"), stream))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), status);
        assert!(!reply.headers().contains_key("location"));
        let value: Value = serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap();
        assert_eq!(value["error"]["type"], kind);
        assert!(!value.to_string().contains("private diagnostic"));
        let action = if stream {
            "invoke-with-response-stream"
        } else {
            "invoke"
        };
        t.signed_request(&format!("/model/{SONNET}/{action}"), stream);
    }
    assert!(t.requests.try_recv().is_err());
    assert_eq!(t.stats().await["failed"], 6);
}

#[tokio::test]
async fn messages_only_uses_local_pins_without_enabling_counting_or_falling_back() {
    let signer = configure(|key| match key {
        "HEADROOM_BEDROCK_NATIVE_MESSAGES" => Some("true".into()),
        "HEADROOM_BEDROCK_NATIVE_MODELS" => Some(format!("{LATEST},{PRIOR},{SONNET}")),
        "HEADROOM_BEDROCK_MODEL_MAP" => Some(format!(
            "ops={SONNET},claude-haiku-4-5-20251001=bedrock/mantle/anthropic.claude-other,restricted=not-allowed"
        )),
        _ => fixture(key),
    }).await.unwrap();
    let resolve = |name: &'static str| {
        signer
            .metadata
            .claude_target(&signer, name, metadata::ClaudeOp::Messages)
    };
    assert_eq!(resolve("ops").await.unwrap().id, SONNET);
    assert_eq!(resolve("claude-haiku-4-5").await, Err(BAD));
    assert_eq!(resolve("restricted").await, Err(BAD));
    assert_eq!(
        resolve("claude-haiku-4-5-20250601").await.unwrap().id,
        PRIOR
    );

    use tower::ServiceExt;
    let mut signer = signer;
    signer.endpoint = "http://127.0.0.1:1/".parse().unwrap();
    let req = Request::post("/v1/messages/count_tokens")
        .header(AUTH, TOKEN)
        .body(Body::from(request("ops", false).to_string()))
        .unwrap();
    assert_eq!(
        router(signer).oneshot(req).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

struct Proxy(std::process::Child);
impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn launch_proxy(t: &Test) -> (Proxy, std::net::SocketAddr, &'static str) {
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let listener = "test-cli-listener-not-the-gateway-token";
    let mut proxy = Proxy(
        std::process::Command::new(std::env::var_os("HEADROOM_TEST_PROXY_BINARY").unwrap())
            .env_clear()
            .env("HEADROOM_STATELESS", "true")
            .env("HEADROOM_PROXY_TOKEN", listener)
            .env("HEADROOM_BEDROCK_MESSAGES_PROXY", "1")
            .env("BEDROCK_TARGET_API_URL", &t.url)
            .env("ANTHROPIC_TARGET_API_URL", "http://127.0.0.1:1")
            .env("OPENAI_TARGET_API_URL", "http://127.0.0.1:1")
            .args([
                "proxy",
                "--host",
                "127.0.0.1",
                "--port",
                &addr.port().to_string(),
                "--mode",
                "token",
                "--lossless",
            ])
            .spawn()
            .unwrap(),
    );
    for _ in 0..150 {
        if t.http
            .get(format!("http://{addr}/livez"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        assert!(proxy.0.try_wait().unwrap().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (proxy, addr, listener)
}

#[tokio::test]
#[ignore = "set HEADROOM_TEST_PROXY_BINARY to a trusted local headroom CLI"]
async fn proxy_messages_needs_explicit_selection_and_two_independent_tokens() {
    let mut bytes = start();
    for event in [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":50}}),
        json!({"type":"message_stop"}),
    ] {
        bytes.extend(chunk(event));
    }
    let mut t = Test::start(
        true,
        vec![Json(message()).into_response(), streaming(bytes)],
    )
    .await;
    let (_proxy, addr, listener) = launch_proxy(&t).await;
    let data = serde_json::to_string(&vec![json!({"id":123,"value":"ordinary data"}); 80]).unwrap();
    let mut input = json!({"model":"ops-local","max_tokens":128,"messages":[
        {"role":"assistant","content":[{"type":"tool_use","id":"t","name":"list","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":data}]},
        {"role":"assistant","content":"okay"},{"role":"user","content":"next"},
        {"role":"assistant","content":"okay"},{"role":"user","content":"done"}
    ]});
    let http = t.http.clone();
    let post = |path: &str, body: &Value| {
        http.post(format!("http://{addr}{path}"))
            .header("content-type", "application/json")
            .header("x-headroom-token", listener)
            .header("authorization", "Bearer unused")
            .header("cookie", "ignored")
            .header("x-api-key", "unused")
            .body(body.to_string())
    };
    let select =
        |path: &str, body: &Value| post(path, body).header("x-headroom-bedrock", "messages");
    // No opt-in selector: regular Anthropic path, not the signer.
    let ordinary = post("/v1/messages", &input)
        .header(AUTH, TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(ordinary.status(), StatusCode::BAD_GATEWAY);
    let query = select("/v1/messages?foo=bar", &input)
        .header(AUTH, TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(query.status(), StatusCode::BAD_REQUEST);
    for denied in [
        select("/v1/messages", &input),
        select("/v1/messages", &input).header(AUTH, listener),
        select("/v1/messages", &input).header(AUTH, "independent-but-invalid-synthetic-token"),
        select("/v1/messages", &input)
            .header(AUTH, TOKEN)
            .header(AUTH, TOKEN),
    ] {
        assert_eq!(
            denied.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(t.requests.try_recv().is_err());

    let reply = select("/v1/messages", &input)
        .header(AUTH, TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let json: Value = serde_json::from_slice(&reply.bytes().await.unwrap()).unwrap();
    assert_eq!(json["model"], "ops-local");
    let signed = t.signed_request(&format!("/model/{SONNET}/invoke"), false);
    let content = signed["messages"][1]["content"][0]["content"]
        .as_str()
        .unwrap();
    assert!(content.len() < data.len() && !content.contains("ccr:"));
    assert_eq!(content.matches("ordinary data").count(), 80);

    input["stream"] = json!(true);
    let reply = select("/p/demo/v1/messages", &input)
        .header(AUTH, TOKEN)
        .header("x-headroom-bypass", "true")
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let sse = reply.text().await.unwrap();
    assert!(sse.contains("event: message_start\n") && sse.contains("event: message_stop\n"));
    let signed = t.signed_request(
        &format!("/model/{SONNET}/invoke-with-response-stream"),
        true,
    );
    assert_eq!(signed["messages"], input["messages"]);
    assert!(t.requests.try_recv().is_err());
}
