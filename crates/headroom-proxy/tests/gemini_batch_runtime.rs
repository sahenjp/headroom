//! Full two-hop loopback contract derived from af9f752's handlers/batch.py,
//! ccr/batch_processor.py and test_proxy_handlers_batch.py. Tests serialize changes
//! to this binary's operator settings. All keys and requests are synthetic.

use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::IntoResponse,
    routing::any,
    Router,
};
use headroom_core::ccr::{ccr_hash, contains_ccr_marker};
use headroom_proxy::{server::build_router, ProxyConfig, ProxyState, SharedState};
use headroom_store::{ccr::CompressionStore, ledger::SavingsLedger};
use serde_json::{json, Value};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

#[path = "gemini_batch_runtime/rounds.rs"]
mod rounds;

static SETTINGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const MODEL: &str = "gemini-2.5-flash";
const CREATE: &str = "/p/team/v1beta/models/gemini-2.5-flash:batchGenerateContent";
const POLL: &str = "/p/team/v1beta/batches/run-1";
const NAME: &str = "batches/run-1";
const KEY: &str = "synthetic-key";
const ACCEPTED: &str = r#"{ "name" : "batches/run-1", "metadata":{"model":"models/gemini-2.5-flash","state":"PENDING"} }"#;
const FINAL: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Restored."}]},"finishReason":"STOP"}],"modelVersion":"gemini-2.5-flash"}"#;

struct Seen {
    method: Method,
    uri: String,
    headers: HeaderMap,
    data: Bytes,
}

struct Mock {
    accepted: String,
    result: String,
    answer: (StatusCode, String),
    calls: Vec<Seen>,
    answers: std::collections::VecDeque<(StatusCode, String)>,
    pause: Option<(Arc<Notify>, Arc<Notify>)>,
    changed: Arc<Notify>,
}

type Provider = Arc<Mutex<Mock>>;

async fn start_mock(status: &str) -> (String, Provider, JoinHandle<()>) {
    let provider = Arc::new(Mutex::new(Mock {
        accepted: ACCEPTED.into(),
        result: status.into(),
        answer: (StatusCode::OK, FINAL.into()),
        calls: Vec::new(),
        answers: Default::default(),
        pause: None,
        changed: Arc::new(Notify::new()),
    }));
    let observed = provider.clone();
    let app = Router::new().fallback(any(
        move |method: Method, uri: Uri, headers: HeaderMap, data: Bytes| {
            let observed = observed.clone();
            async move {
                let ((status, content), pause) = {
                    let mut m = observed.lock().unwrap();
                    m.calls.push(Seen {
                        method,
                        uri: uri.to_string(),
                        headers,
                        data,
                    });
                    m.changed.notify_one();
                    if uri.path().ends_with(":batchGenerateContent") {
                        ((StatusCode::OK, m.accepted.clone()), None)
                    } else if uri.path().ends_with(":generateContent") {
                        (
                            m.answers.pop_front().unwrap_or_else(|| m.answer.clone()),
                            m.pause.take(),
                        )
                    } else {
                        ((StatusCode::OK, m.result.clone()), None)
                    }
                };
                if let Some((started, release)) = pause {
                    started.notify_one();
                    release.notified().await;
                }
                // Chunked input: no Content-Length to trust when buffering a poll.
                let body = Body::from_stream(futures_util::stream::iter(
                    content
                        .as_bytes()
                        .chunks(9000)
                        .map(|c| Ok::<_, std::io::Error>(Bytes::copy_from_slice(c)))
                        .collect::<Vec<_>>(),
                ));
                (
                    status,
                    [
                        ("content-type", "application/json"),
                        ("etag", "stale"),
                        ("x-trace", "kept"),
                        ("location", "/not-a-replay-target"),
                    ],
                    body,
                )
                    .into_response()
            }
        },
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/operator/v1beta", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, provider, server)
}

struct Proxy {
    url: String,
    client: reqwest::Client,
    server: JoinHandle<()>,
    state: SharedState,
}

impl Proxy {
    async fn start(stateless: bool, lossless: bool, rpm: Option<u32>) -> Self {
        Self::with_limits(stateless, lossless, rpm, None, Default::default()).await
    }
    async fn with_limits(
        stateless: bool,
        lossless: bool,
        rpm: Option<u32>,
        budget: Option<headroom_proxy::budget::Budget>,
        ledger: std::path::PathBuf,
    ) -> Self {
        let mut config = ProxyConfig {
            stateless,
            rpm,
            budget,
            ..Default::default()
        };
        config.compression.lossless = lossless;
        let state = Arc::new(ProxyState::new_with_shared(
            config,
            (!stateless).then(|| Arc::new(CompressionStore::open_memory().unwrap())),
            Some(Arc::new(SavingsLedger::open(ledger))),
        ));
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            server,
            state,
        }
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.url))
            .header("x-headroom-token", "fake-listener-token")
            .header("content-type", "application/json")
            .header("x-goog-user-project", "billing-project")
            .header("x-headroom-project", "portal")
            .header("x-client-only", "must-not-replay")
    }

    async fn create(&self, body: &str) -> String {
        self.request(Method::POST, CREATE)
            .header("x-goog-api-key", KEY)
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
    }

    fn poll(&self) -> reqwest::RequestBuilder {
        self.request(Method::GET, POLL)
            .header("x-goog-api-key", KEY)
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn take(provider: &Provider) -> Vec<Seen> {
    std::mem::take(&mut provider.lock().unwrap().calls)
}

fn source(text: &str) -> String {
    (0..38).map(|i|format!("The {text} record number {i} is from a historical warehouse archive for old operations. ")).collect()
}
fn row(key: &str, first: &str, second: &str) -> Value {
    json!({"metadata":{"key":key,"extra":"keep"},"request":{
        "contents":[
            {"role":"user","parts":[{"text":"Begin"}]},
            {"role":"model","parts":[{"text":first}]},
            {"role":"user","parts":[{"text":"Continue"}]},
            {"role":"model","parts":[{"text":second}]},
            {"role":"user","parts":[{"text":"Question"}]},
            {"role":"model","parts":[{"text":"Answer"}]},
            {"role":"user","parts":[{"text":"Another question"}]},
            {"role":"model","parts":[{"text":"Another answer"}]},
            {"role":"user","parts":[{"text":"Check historical warehouse records"}]}
        ],
        "tools":[{"googleSearch":{}},{"functionDeclarations":[{"name":"lookup"}]},{"codeExecution":{}}],
        "systemInstruction":{"parts":[{"text":"One."},{"text":"Two."}]}
    }})
}
fn call(id: &str, text: &str) -> Value {
    json!({"functionCall":{"id":id,"name":"headroom_retrieve","args":{"hash":ccr_hash(text)}},"thoughtSignature":"opaque"})
}
fn poll(parts: Value) -> Value {
    json!({"name":NAME,"done":true,"metadata":{"state":"SUCCEEDED","model":MODEL},
    "response":{"responses":[
        {"metadata":{"key":"target","trace":"keep"},"response":{"modelVersion":MODEL,"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]}},
        {"metadata":{"key":"pass"},"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"unchanged"}]}}]}}
    ]}})
}

async fn verify_passthrough(req: reqwest::RequestBuilder, expected: &str, provider: &Provider) {
    let response = req.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["etag"], "stale");
    assert_eq!(response.text().await.unwrap(), expected);
    assert_eq!(take(provider).len(), 1, "no extra request");
}

#[tokio::test]
async fn proxy_authorizes_only_the_matching_inline_batch_and_one_ordered_round() {
    let _settings = SETTINGS.lock().await;
    let (alpha, beta) = (source("alpha"), source("beta"));
    let original = json!({"batch":{"display_name":"local","input_config":{"requests":{"requests":[row("pass","short","short"),row("target",&alpha,&beta)]}}}});
    let body = original.to_string();
    let calls = json!([call("first", &beta), call("second", &alpha)]);
    let status = poll(calls.clone());
    let wire = serde_json::to_string_pretty(&status)
        .unwrap()
        .replace("unchanged", r#"\u0075nchanged"#);
    let (base, provider, server) = start_mock(&wire).await;
    std::env::set_var("GEMINI_TARGET_API_URL", &base);
    std::env::set_var("HEADROOM_PROXY_TOKEN", "fake-listener-token");
    std::env::set_var("NO_PROXY", "127.0.0.1");
    std::env::remove_var("HEADROOM_ALLOW_PRIVATE_UPSTREAM");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_CONTINUATION");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_USER_ARRAYS");
    std::env::remove_var("HEADROOM_GEMINI_BATCH_WIRE_046");
    let disabled = Proxy::start(false, false, None).await;
    std::env::set_var("HEADROOM_GEMINI_BATCH_CONTINUATION", "1");
    for app in [
        disabled,
        Proxy::start(true, false, None).await,
        Proxy::start(false, true, None).await,
    ] {
        assert_eq!(app.create(&body).await, ACCEPTED);
        assert_eq!(take(&provider)[0].data, body);
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    let app = Proxy::start(false, false, None).await;
    let other = Proxy::start(false, false, None).await;
    for (h, v) in [
        ("x-headroom-bypass", "yes"),
        ("x-headroom-mode", "passthrough"),
        ("signature", "fake"),
        ("authorization", "Bearer ambiguous"),
        ("x-goog-api-key", "duplicate"),
        ("connection", "x-goog-api-key"),
    ] {
        verify_passthrough(
            app.request(Method::POST, CREATE)
                .header("x-goog-api-key", KEY)
                .header(h, v)
                .body(body.clone()),
            ACCEPTED,
            &provider,
        )
        .await;
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    for path in [
        format!("{CREATE}?key=another"),
        CREATE.replace(MODEL, "other-model"),
    ] {
        app.request(Method::POST, &path)
            .header("x-goog-api-key", KEY)
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(take(&provider)[0].data, body);
    }
    // Invalid submission metadata, opt-outs and a client-owned tool cannot
    // authorize replay. Nothing enters the listener-wide retrieval store.
    let mut wrong = original.clone();
    wrong["batch"]["model"] = json!("models/gemini-wrong");
    let mut duplicate = original.clone();
    duplicate["batch"]["input_config"]["requests"]["requests"][0]["metadata"]["key"] =
        json!("target");
    let mut owned = original.clone();
    owned["batch"]["input_config"]["requests"]["requests"][1]["request"]["tools"][1]
        ["functionDeclarations"][0]["name"] = json!("headroom_retrieve");
    let mut opaque = original.clone();
    opaque["batch"]["input_config"]["requests"]["requests"][1]["request"]["contents"][0]["parts"] =
        json!([{"inlineData":"do-not-replay"}]);
    for invalid in [wrong, duplicate, owned, opaque] {
        let raw = invalid.to_string();
        app.create(&raw).await;
        assert_eq!(take(&provider)[0].data, raw);
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    for bad in [
        "not-json",
        r#"{"name":"batches/wrong/name"}"#,
        r#"{"name":"batches/run-1","metadata":{"model":"gemini-other"}}"#,
        r#"{"name":"batches/other","name":"batches/run-1"}"#,
    ] {
        provider.lock().unwrap().accepted = bad.into();
        assert_eq!(app.create(&body).await, bad);
        take(&provider);
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    provider.lock().unwrap().accepted = ACCEPTED.into();
    assert_eq!(app.create(&body).await, ACCEPTED);
    let sent = take(&provider).pop().unwrap();
    assert_eq!(
        sent.uri,
        "/operator/v1beta/models/gemini-2.5-flash:batchGenerateContent"
    );
    let forwarded: Value = serde_json::from_slice(&sent.data).unwrap();
    let rows = &forwarded["batch"]["input_config"]["requests"]["requests"];
    assert_eq!(
        rows[0],
        original["batch"]["input_config"]["requests"]["requests"][0]
    );
    let effective = &rows[1]["request"];
    let tools = &effective["tools"];
    assert_eq!(tools[0], json!({"googleSearch":{}}));
    assert_eq!(tools[1]["functionDeclarations"][0]["name"], "lookup");
    assert_eq!(
        tools[1]["functionDeclarations"][1]["name"],
        "headroom_retrieve"
    );
    assert_eq!(tools[2], json!({"codeExecution":{}}));
    for (index, text) in [(1, &alpha), (3, &beta)] {
        let reduced = effective["contents"][index]["parts"][0]["text"]
            .as_str()
            .unwrap();
        assert!(contains_ccr_marker(reduced) && reduced.contains(&ccr_hash(text)));
    }
    assert!(app.state.store.as_ref().unwrap().is_empty().unwrap());

    verify_passthrough(other.poll(), &wire, &provider).await;
    for req in [
        app.request(Method::GET, POLL),
        app.request(Method::GET, POLL)
            .header("x-goog-api-key", "other"),
        app.request(Method::GET, POLL)
            .header("authorization", format!("Bearer {KEY}")),
        app.request(Method::GET, &POLL.replace("team", "another"))
            .header("x-goog-api-key", KEY),
        app.poll().header("x-headroom-bypass", "1"),
        app.poll().header("x-headroom-mode", "passthrough"),
        app.poll().header("x-goog-user-project", "other"),
        app.poll().header("x-headroom-project", "other"),
        app.poll().header("cookie", "untrusted"),
        app.poll().header("x-goog-authuser", "ambiguous"),
        app.request(Method::GET, &format!("{POLL}?key=other"))
            .header("x-goog-api-key", KEY),
    ] {
        verify_passthrough(req, &wire, &provider).await;
    }
    let res = app
        .poll()
        .header("x-headroom-base-url", &base)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(take(&provider).is_empty());

    let mut invalid = Vec::new();
    for (pointer, value) in [
        ("/name", json!("batches/mismatched")),
        ("/metadata/state", json!("RUNNING")),
        ("/done", json!(false)),
        ("/metadata/model", json!("gemini-other")),
        ("/response/responses/0/metadata/key", json!("pass")),
        ("/response/responses/1/response", json!(null)),
        (
            "/response/responses/0/response/modelVersion",
            json!("gemini-another"),
        ),
        (
            "/response/responses/0/response/candidates/0/finishReason",
            json!("SAFETY"),
        ),
        (
            "/response/responses/0/response/candidates/0/content/parts/1/functionCall/args/hash",
            json!(ccr_hash("unrelated")),
        ),
    ] {
        let mut faulty = status.clone();
        *faulty.pointer_mut(pointer).unwrap() = value;
        invalid.push(faulty.to_string());
    }
    invalid.push("not-json".into());
    invalid.push(wire.replacen("{", r#"{ "name":"batches/forged","#, 1));
    invalid.push("x".repeat(4 * 1024 * 1024 + 1));
    for raw in invalid {
        provider.lock().unwrap().result = raw.clone();
        verify_passthrough(app.poll(), &raw, &provider).await;
    }
    provider.lock().unwrap().result = wire.clone();

    // Two concurrent polls may both complete, but cannot both spend quota.
    let (left, right) = tokio::join!(app.poll().send(), app.poll().send());
    let mut changed = 0;
    for response in [left.unwrap(), right.unwrap()] {
        let headers = response.headers().clone();
        let received = response.text().await.unwrap();
        if received == wire {
            continue;
        }
        changed += 1;
        assert_eq!(headers["cache-control"], "private, no-store");
        assert!(!headers.contains_key("etag"));
        assert_eq!(headers["x-trace"], "kept");
        let mut expected = status.clone();
        expected["response"]["responses"][0]["response"] = serde_json::from_str(FINAL).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&received).unwrap(), expected);
        assert!(received.contains(r#"\u0075nchanged"#));
    }
    assert_eq!(changed, 2);
    let calls_seen = take(&provider);
    assert_eq!(calls_seen.len(), 3);
    let replay = calls_seen
        .iter()
        .find(|s| s.method == Method::POST)
        .unwrap();
    assert_eq!(
        replay.uri,
        "/operator/v1beta/models/gemini-2.5-flash:generateContent"
    );
    assert_eq!(replay.headers["x-goog-api-key"], KEY);
    assert_eq!(replay.headers["x-goog-user-project"], "billing-project");
    for h in [
        "x-headroom-token",
        "authorization",
        "x-headroom-project",
        "x-client-only",
        "cookie",
    ] {
        assert!(!replay.headers.contains_key(h));
    }
    let data: Value = serde_json::from_slice(&replay.data).unwrap();
    assert_eq!(data["tools"], *tools);
    assert_eq!(
        data["systemInstruction"],
        json!({"parts":[{"text":"One.\nTwo."}]})
    );
    assert_eq!(data["contents"][9]["parts"], calls);
    for (index, id, original) in [(0, "first", &beta), (1, "second", &alpha)] {
        let answer = &data["contents"][10]["parts"][index]["functionResponse"];
        assert_eq!(answer["id"], id);
        assert_eq!(answer["response"]["original_content"], *original);
        assert_eq!(answer["response"]["original_item_count"], 0);
    }
    assert!(!data.to_string().contains(KEY));
    let mut expected = status.clone();
    expected["response"]["responses"][0]["response"] = serde_json::from_str(FINAL).unwrap();
    let cached = app.poll().send().await.unwrap();
    assert_eq!(cached.headers()["cache-control"], "private, no-store");
    assert_eq!(
        serde_json::from_str::<Value>(&cached.text().await.unwrap()).unwrap(),
        expected
    );
    assert_eq!(take(&provider).len(), 1);
    assert_eq!(
        app.state
            .metrics
            .get("headroom_gemini_batch_cache_hits_total"),
        2
    );
    verify_passthrough(
        app.request(Method::DELETE, POLL)
            .header("x-goog-api-key", KEY),
        &wire,
        &provider,
    )
    .await;
    verify_passthrough(app.poll(), &wire, &provider).await;
    assert_eq!(
        app.state
            .metrics
            .get("headroom_gemini_batches_continued_total"),
        1
    );

    for (method, path) in [
        (Method::POST, format!("{POLL}:cancel")),
        (Method::DELETE, POLL.into()),
    ] {
        app.create(&body).await;
        take(&provider);
        verify_passthrough(
            app.request(method, &path).header("x-goog-api-key", KEY),
            &wire,
            &provider,
        )
        .await;
        verify_passthrough(app.poll(), &wire, &provider).await;
    }
    // An already complete text-only poll releases the context even when no
    // tool was invoked. A later contradictory upstream result cannot trigger it.
    app.create(&body).await;
    take(&provider);
    let completed = poll(json!([{"text":"already done"}])).to_string();
    provider.lock().unwrap().result = completed.clone();
    verify_passthrough(app.poll(), &completed, &provider).await;
    provider.lock().unwrap().result = wire.clone();
    verify_passthrough(app.poll(), &wire, &provider).await;

    // Same name twice under one principal: neither submission can be trusted.
    app.create(&body).await;
    app.create(&body).await;
    take(&provider);
    verify_passthrough(app.poll(), &wire, &provider).await;

    // Failed/redirected/residual/malformed/foreign-model replies don't rewrite
    // the original poll, follow a redirect, retry or open a second round.
    for (code, answer) in [
        (StatusCode::TOO_MANY_REQUESTS, "quota".into()),
        (StatusCode::TEMPORARY_REDIRECT, "redirect".into()),
        (StatusCode::OK, "bad-json".into()),
        (
            StatusCode::OK,
            status["response"]["responses"][0]["response"].to_string(),
        ),
        (StatusCode::OK, FINAL.replace(MODEL, "gemini-other")),
        (StatusCode::OK, FINAL.replace("Restored.", " ")),
        (
            StatusCode::OK,
            FINAL.replace(r#""text":"Restored.""#, r#""text":"hidden","thought":true"#),
        ),
        (
            StatusCode::OK,
            FINAL.replace(
                r#""text":"Restored.""#,
                r#""text":"malformed","thought":"no""#,
            ),
        ),
    ] {
        provider.lock().unwrap().answer = (code, answer);
        app.create(&body).await;
        take(&provider);
        let result = app.poll().send().await.unwrap();
        assert_eq!(result.headers()["etag"], "stale");
        assert_eq!(result.text().await.unwrap(), wire);
        assert_eq!(take(&provider).len(), 2);
        verify_passthrough(app.poll(), &wire, &provider).await;
    }

    provider.lock().unwrap().answer = (StatusCode::OK, FINAL.into());
    let denied = Proxy::start(false, false, Some(0)).await;
    denied.create(&body).await;
    take(&provider);
    verify_passthrough(denied.poll(), &wire, &provider).await;
    assert_eq!(denied.state.metrics.get("headroom_rate_limited_total"), 1);

    app.request(Method::POST, CREATE)
        .header("authorization", "Bearer test-only")
        .body(body)
        .send()
        .await
        .unwrap();
    take(&provider);
    let answer = app
        .request(Method::GET, POLL)
        .header("authorization", "Bearer test-only")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(answer.contains("Restored."));
    let generated = take(&provider).pop().unwrap();
    assert_eq!(generated.headers["authorization"], "Bearer test-only");
    assert!(!generated.headers.contains_key("x-goog-api-key"));
    server.abort();
}
