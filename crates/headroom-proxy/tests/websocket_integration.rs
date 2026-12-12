//! Both sockets are loopback mocks. No external service, real bearer or
//! user workspace is involved, including on failed proxy handshakes.
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use headroom_proxy::server::{build_router_with_body_limits, ProxyConfig, ProxyState, SharedState};
use headroom_store::{ccr::CompressionStore, ledger::SavingsLedger};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    handshake::server::{Request, Response},
    protocol::frame::coding::CloseCode,
    protocol::CloseFrame,
    Error, Message,
};
use tokio_tungstenite::{
    accept_async, accept_hdr_async, connect_async, MaybeTlsStream, WebSocketStream,
};

static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const WAIT: Duration = Duration::from_secs(5);

struct Mock {
    addr: SocketAddr,
    upstream: TcpListener,
    state: SharedState,
    task: tokio::task::JoinHandle<()>,
    _env: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(self.state.ledger.path());
        std::env::remove_var("HEADROOM_PROXY_TOKEN");
        std::env::remove_var("HEADROOM_WS_ORIGINS");
        std::env::remove_var("HEADROOM_OPENAI_WS_FLATTEN_RESPONSE_CREATE");
        std::env::remove_var("HEADROOM_RESPONSES_NATIVE_WIRE");
        std::env::remove_var("HEADROOM_PROXY_UPSTREAM");
    }
}

impl Mock {
    async fn new(limit: usize) -> Self {
        Self::with_trusted_upstream(limit, None).await
    }

    async fn with_trusted_upstream(limit: usize, trusted: Option<&str>) -> Self {
        let env = ENV.lock().await;
        std::env::set_var("HEADROOM_PROXY_TOKEN", "proxy-only");
        std::env::set_var("HEADROOM_WS_ORIGINS", "https://allowed.example");
        std::env::remove_var("HEADROOM_OPENAI_WS_FLATTEN_RESPONSE_CREATE");
        std::env::remove_var("HEADROOM_RESPONSES_NATIVE_WIRE");
        std::env::remove_var("HEADROOM_PROXY_UPSTREAM");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/vendor/v4", upstream.local_addr().unwrap());
        let ledger = SavingsLedger::open(std::env::temp_dir().join(format!(
            "hr-ws-{}-{}.jsonl",
            std::process::id(),
            addr.port()
        )));
        let state = Arc::new(ProxyState::new_with_shared(
            ProxyConfig {
                openai_base: base.clone(),
                anthropic_base: base,
                stateless: true,
                ..Default::default()
            },
            Some(Arc::new(CompressionStore::open_memory().unwrap())),
            Some(Arc::new(ledger)),
        ));
        if let Some(endpoint) = trusted {
            std::env::set_var("HEADROOM_PROXY_UPSTREAM", endpoint);
        }
        let app = build_router_with_body_limits(Arc::clone(&state), 2048, limit);
        // Configuration belongs to this router, not to a later request.
        std::env::remove_var("HEADROOM_PROXY_UPSTREAM");
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            addr,
            upstream,
            state,
            task,
            _env: env,
        }
    }

    fn request(&self, path: &str) -> Request {
        let mut req = format!("ws://{}{path}", self.addr)
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("x-headroom-token", "proxy-only".parse().unwrap());
        req.headers_mut()
            .insert("authorization", "Bearer fake-provider".parse().unwrap());
        req
    }

    async fn connect(
        &self,
        req: Request,
    ) -> (
        WebSocketStream<MaybeTlsStream<TcpStream>>,
        WebSocketStream<TcpStream>,
    ) {
        let (client, provider) = tokio::join!(connect_async(req), async {
            let (stream, _) = self.upstream.accept().await.unwrap();
            accept_async(stream).await.unwrap()
        });
        (client.unwrap().0, provider)
    }
}

#[tokio::test]
async fn websocket_admission_rejects_before_contacting_provider() {
    let m = Mock::new(65536).await;
    for (credential, origin, status) in [
        (None, None, 401),
        (Some("wrong"), None, 401),
        (Some("proxy-only"), Some("https://unlisted.example"), 403),
        (Some("proxy-only"), Some("http://localhost"), 403),
    ] {
        let mut req = m.request("/v1/responses");
        req.headers_mut().remove("x-headroom-token");
        if let Some(v) = credential {
            req.headers_mut()
                .insert("x-headroom-token", v.parse().unwrap());
        }
        if let Some(v) = origin {
            req.headers_mut().insert("origin", v.parse().unwrap());
        }
        let err = timeout(WAIT, connect_async(req))
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(err, Error::Http(ref r) if r.status()==status),
            "{err:?}"
        );
    }
    assert!(timeout(Duration::from_millis(50), m.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
#[allow(clippy::result_large_err)] // tungstenite server callback fixes the error type.
async fn websocket_handshake_frames_and_close_are_end_to_end() {
    let m = Mock::new(4 << 20).await;
    timeout(WAIT, async {
        let mut req = m.request("/p/demo/v1/codex/responses?mode=a%2Bb");
        for (name, value) in [
            ("sec-websocket-protocol", "other, responses"),
            ("origin", "https://allowed.example"),
            ("openai-beta", "foo, foo"),
            ("x-headroom-base-url", "http://127.0.0.1:9"),
            ("x-headroom-secret", "must_not_leave_proxy"),
            ("x-openai-internal-codex-responses-lite", "true"),
            ("x-codex-turn-metadata", "private"),
            ("openai-organization", "test-org"),
        ] {
            req.headers_mut().insert(name, value.parse().unwrap());
        }
        let key = req.headers()["sec-websocket-key"].clone();
        let (connected, accepted) = tokio::join!(connect_async(req), async {
            let (stream, _) = m.upstream.accept().await.unwrap();
            accept_hdr_async(stream, |req: &Request, mut resp: Response| {
                assert_eq!(req.uri().to_string(), "/vendor/v4/responses?mode=a%2Bb");
                let h = req.headers();
                assert_eq!(h["authorization"], "Bearer fake-provider");
                assert_eq!(h["openai-organization"], "test-org");
                assert_eq!(h["openai-beta"], "foo, responses_websockets=2026-02-06");
                assert_eq!(h["sec-websocket-protocol"], "other, responses");
                assert_ne!(h["sec-websocket-key"], key);
                assert!(!h.keys().any(|k| k.as_str().starts_with("x-headroom-")));
                assert!(!h.contains_key("x-codex-turn-metadata"));
                assert!(!h.contains_key("x-openai-internal-codex-responses-lite"));
                resp.headers_mut()
                    .insert("sec-websocket-protocol", "responses".parse().unwrap());
                resp.headers_mut()
                    .insert("x-codex-window", "123".parse().unwrap());
                resp.headers_mut()
                    .insert("set-cookie", "nope".parse().unwrap());
                Ok(resp)
            })
            .await
            .unwrap()
        });
        let (mut client, response) = connected.unwrap();
        let mut provider = accepted;
        assert_eq!(response.headers()["sec-websocket-protocol"], "responses");
        assert_eq!(response.headers()["x-codex-window"], "123");
        assert!(!response.headers().contains_key("set-cookie"));
        for frame in [
            Message::text("  { \"type\": \"response.cancel\" } "),
            Message::text("not JSON"),
            Message::binary(vec![0, 1, 255, 3]),
            Message::binary(vec![5; 1024 * 1024 + 3]),
        ] {
            client.send(frame.clone()).await.unwrap();
            assert_eq!(provider.next().await.unwrap().unwrap(), frame);
            provider.send(frame.clone()).await.unwrap();
            assert_eq!(client.next().await.unwrap().unwrap(), frame);
        }
        client
            .send(Message::Ping(b"hello".to_vec().into()))
            .await
            .unwrap();
        assert_eq!(
            provider.next().await.unwrap().unwrap(),
            Message::Ping(b"hello".to_vec().into())
        );
        provider.flush().await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::Pong(b"hello".to_vec().into())
        );
        provider
            .send(Message::Pong(b"other".to_vec().into()))
            .await
            .unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::Pong(b"other".to_vec().into())
        );
        let close = Message::Close(Some(CloseFrame {
            code: CloseCode::Library(4002),
            reason: "complete".into(),
        }));
        provider.send(close.clone()).await.unwrap();
        assert_eq!(client.next().await.unwrap().unwrap(), close);
    })
    .await
    .unwrap();
}

fn turn(tool: &str) -> Value {
    let rows: Vec<_> = (0..70)
        .map(|i| json!({"id":i,"name":"abcdefghijklmnop","price":i*3}))
        .collect();
    json!({"model":"test","input":[
        {"type":"function_call","call_id":"id-a","name":tool,"arguments":"{}"},
        {"type":"function_call_output","call_id":"id-a","output":serde_json::to_string_pretty(&rows).unwrap()},
        {"type":"message","role":"user","content":"a"},
        {"type":"message","role":"assistant","content":"b"},
        {"type":"message","role":"user","content":"c"},
        {"type":"message","role":"assistant","content":"d"}
    ]})
}

#[tokio::test]
async fn websocket_multi_turn_create_gates_and_passthrough() {
    let m = Mock::new(131072).await;
    timeout(WAIT,async {
        let (mut c,mut p)=m.connect(m.request("/backend-api/codex/responses")).await;
        let raw = json!({"type":"response.create","response":turn("inventory"),"event_id":"one"});
        c.send(Message::text(raw.to_string())).await.unwrap();
        let got:Value=serde_json::from_str(&p.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(got["event_id"],"one");
        let compact=got["response"]["input"][1]["output"].as_str().unwrap();
        let decoded=headroom_core::compaction::expand_compacted(compact).unwrap();
        assert_eq!(decoded.len(),70);
        let mut second=turn("products");
        second["type"]=json!("response.create");
        c.send(Message::text(second.to_string())).await.unwrap();
        let got:Value=serde_json::from_str(&p.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_ne!(got["input"][1]["output"],second["input"][1]["output"]);
        assert_eq!(got["type"],"response.create");
        for v in [json!({"type":"response.create","response":turn("Read")}),
                  json!({"type":"session.update","response":turn("inventory")}),
                  json!({"type":"response.create","response":{"previous_response_id":"prev","input":turn("inventory")["input"].as_array().unwrap()[1..].to_vec()}})] {
            let msg=Message::text(serde_json::to_string_pretty(&v).unwrap());
            c.send(msg.clone()).await.unwrap();
            assert_eq!(p.next().await.unwrap().unwrap(),msg);
        }
        let close = Message::Close(Some(CloseFrame{code:CloseCode::Normal,reason:"done".into()}));
        c.send(close.clone()).await.unwrap();
        assert_eq!(p.next().await.unwrap().unwrap(),close);
        assert_eq!(m.state.ledger.read_all().len(),2);
        let mut req=m.request("/v1/responses");
        req.headers_mut().insert("x-headroom-bypass","true".parse().unwrap());
        let (mut c,mut p)=m.connect(req).await;
        let msg=Message::text(serde_json::to_string_pretty(&raw).unwrap());
        c.send(msg.clone()).await.unwrap();
        assert_eq!(p.next().await.unwrap().unwrap(),msg);
        assert_eq!(m.state.ledger.read_all().len(),2);
    }).await.unwrap();
}

#[tokio::test]
#[allow(clippy::result_large_err)] // tungstenite server callback fixes the error type.
async fn websocket_upstream_rejection_does_not_echo_secrets() {
    let m = Mock::new(16384).await;
    timeout(WAIT, async {
        let req = m.request("/v1/responses");
        let (client, ()) = tokio::join!(connect_async(req), async {
            let (stream, _) = m.upstream.accept().await.unwrap();
            let rejected = accept_hdr_async(stream, |req: &Request, _: Response| {
                assert_eq!(req.headers()["authorization"], "Bearer fake-provider");
                assert!(!req.headers().contains_key("x-headroom-token"));
                Err(axum::http::Response::builder()
                    .status(401)
                    .header("set-cookie", "private")
                    .body(Some("sensitive".into()))
                    .unwrap())
            })
            .await;
            assert!(rejected.is_err());
        });
        let Err(Error::Http(response)) = client else {
            panic!("provider rejection not propagated")
        };
        assert_eq!(response.status(), 401);
        assert!(!response.headers().contains_key("set-cookie"));
        assert!(
            !String::from_utf8_lossy(response.body().as_deref().unwrap_or_default())
                .contains("sensitive")
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn websocket_limits_apply_to_both_directions() {
    let m = Mock::new(2048).await;
    timeout(WAIT, async {
        for client_first in [true, false] {
            let (mut c, mut p) = m.connect(m.request("/v1/codex/responses")).await;
            let large = Message::binary(vec![0; 2049]);
            let result = if client_first {
                c.send(large).await.unwrap();
                p.next().await
            } else {
                p.send(large).await.unwrap();
                c.next().await
            };
            assert!(matches!(
                result,
                Some(Ok(Message::Close(Some(CloseFrame {
                    code: CloseCode::Size,
                    ..
                }))))
            ));
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn websocket_never_sends_listener_token_or_missing_provider_auth() {
    let m = Mock::new(65536).await;
    for auth in [
        None,
        Some("Bearer proxy-only"),
        Some("Bearer"),
        Some("Basic invalid"),
        Some("Bearer too many"),
    ] {
        let mut req = m.request("/v1/responses");
        req.headers_mut().remove("authorization");
        if let Some(value) = auth {
            req.headers_mut()
                .insert("authorization", value.parse().unwrap());
        }
        let result = timeout(WAIT, connect_async(req)).await.unwrap();
        assert!(matches!(result, Err(Error::Http(ref r)) if r.status()==401));
    }
    assert!(timeout(Duration::from_millis(50), m.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn websocket_gateway_flattening_is_opt_in_and_bypass_wins() {
    let m = Mock::new(65536).await;
    std::env::set_var("HEADROOM_OPENAI_WS_FLATTEN_RESPONSE_CREATE", "yes");
    let raw = json!({"type":"response.create","response":{"model":"inner","input":"東京"},"model":"outer","event_id":"one"});
    timeout(WAIT, async {
        for bypass in [false, true] {
            let mut req = m.request("/backend-api/responses");
            if bypass {
                req.headers_mut().insert("x-headroom-bypass","true".parse().unwrap());
            }
            let (mut c, mut p) = m.connect(req).await;
            c.send(Message::text(raw.to_string())).await.unwrap();
            let got: Value = serde_json::from_str(&p.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
            if bypass {
                assert_eq!(got,raw);
            } else {
                assert_eq!(got,json!({"type":"response.create","model":"inner","event_id":"one","input":"東京"}));
            }
        }
    }).await.unwrap();
}

#[tokio::test]
async fn websocket_server_tool_context_is_bounded_and_protected_across_turns() {
    let m = Mock::new(131072).await;
    timeout(WAIT, async {
        let (mut c, mut p) = m.connect(m.request("/v1/responses")).await;
        let turn = turn("products");
        let mut results = turn["input"].as_array().unwrap()[1..].to_vec();
        for (id, name, compress) in [("read", "Read", false), ("plain", "inventory", true)] {
            let item = json!({"type":"function_call","call_id":id,"name":name,"arguments":"{}"});
            let event = Message::text(json!({"type":"response.output_item.done","item":item}).to_string());
            p.send(event.clone()).await.unwrap();
            assert_eq!(c.next().await.unwrap().unwrap(),event);
            results[0]["call_id"]=json!(id);
            let raw = json!({"type":"response.create","previous_response_id":"prev","input":results});
            c.send(Message::text(raw.to_string())).await.unwrap();
            let got: Value = serde_json::from_str(&p.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
            assert_eq!(got["input"][0]["output"] != raw["input"][0]["output"],compress);
        }
        let calls:Vec<_> = (0..513).map(|i|json!({"call_id":format!("r{i}"),"name":"Read","type":"function_call"})).collect();
        let terminal = Message::text(json!({"type":"response.completed","response":{"output":calls,"usage":{"input_tokens":18,"input_tokens_details":{"cached_tokens":11},"output_tokens":3}}}).to_string());
        p.send(terminal.clone()).await.unwrap();
        assert_eq!(c.next().await.unwrap().unwrap(),terminal);
        let raw = Message::text(json!({"type":"response.create","previous_response_id":"next","input":results}).to_string());
        c.send(raw.clone()).await.unwrap();
        assert_eq!(p.next().await.unwrap().unwrap(),raw);
        assert_eq!(m.state.metrics.get("headroom_new_input_tokens"),7);
        assert_eq!(m.state.metrics.get("headroom_output_tokens"),3);
    }).await.unwrap();
}

#[tokio::test]
#[allow(clippy::result_large_err)] // tungstenite handshake's callback uses an unboxed HTTP response.
async fn raw_ws_and_realtime_relay_only_the_configured_api_routes() {
    let m = Mock::new(131072).await;
    timeout(WAIT, async {
        for (path, expected) in [
            ("/ws?id=%2B", "/vendor/v4/ws?id=%2B"),
            ("/p/echo/ws?one=1&one=2", "/vendor/v4/ws?one=1&one=2"),
            (
                "/v1/realtime?model=audio",
                "/vendor/v4/realtime?model=audio",
            ),
            ("/p/foo/v1/realtime", "/vendor/v4/realtime"),
        ] {
            let mut req = m.request(path);
            req.headers_mut().insert(
                "x-headroom-base-url",
                "https://rejected.invalid".parse().unwrap(),
            );
            req.headers_mut()
                .insert("openai-beta", "realtime=v1".parse().unwrap());
            req.headers_mut()
                .insert("sec-websocket-protocol", "realtime".parse().unwrap());
            let (opened, mut peer) = tokio::join!(connect_async(req), async {
                let (tcp, _) = m.upstream.accept().await.unwrap();
                accept_hdr_async(tcp, |request: &Request, mut reply: Response| {
                    assert_eq!(request.uri().to_string(), expected);
                    assert_eq!(request.headers()["openai-beta"], "realtime=v1");
                    assert_eq!(request.headers()["authorization"], "Bearer fake-provider");
                    assert!(!request.headers().contains_key("x-headroom-base-url"));
                    reply
                        .headers_mut()
                        .insert("sec-websocket-protocol", "realtime".parse().unwrap());
                    Ok(reply)
                })
                .await
                .unwrap()
            });
            let (mut client, response) = opened.unwrap();
            assert_eq!(response.headers()["sec-websocket-protocol"], "realtime");
            let payload = serde_json::to_string_pretty(
                &json!({"type":"response.create","response":turn("inventory")}),
            )
            .unwrap();
            for frame in [
                Message::text(payload),
                Message::Binary(vec![0, 255, 8].into()),
                Message::Close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "done".into(),
                })),
            ] {
                client.send(frame.clone()).await.unwrap();
                assert_eq!(peer.next().await.unwrap().unwrap(), frame);
                if !frame.is_close() {
                    peer.send(frame.clone()).await.unwrap();
                    assert_eq!(client.next().await.unwrap().unwrap(), frame);
                }
            }
        }
        assert!(m.state.ledger.read_all().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn raw_ws_unknown_path_origin_or_invalid_auth_never_connect() {
    let m = Mock::new(65536).await;
    for (path, unauthorized, foreign, status) in [
        ("/arbitrary", false, false, 404),
        ("/ws/extra", false, false, 404),
        ("/v1/realtime", true, false, 401),
        ("/ws", false, true, 403),
    ] {
        let mut req = m.request(path);
        if unauthorized {
            req.headers_mut().remove("authorization");
        }
        if foreign {
            req.headers_mut()
                .insert("origin", "https://not-allowed.invalid".parse().unwrap());
        }
        let result = timeout(WAIT, connect_async(req)).await.unwrap();
        assert!(matches!(result, Err(Error::Http(ref r)) if r.status()==status));
    }
    assert!(timeout(Duration::from_millis(50), m.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn native_ws_splices_only_output_bytes_in_flat_and_wrapped_frames() {
    let m = Mock::new(131072).await;
    std::env::set_var("HEADROOM_RESPONSES_NATIVE_WIRE", "1");
    timeout(WAIT, async {
        let (mut c, mut p) = m.connect(m.request("/v1/responses")).await;
        let input = turn("inventory");
        let raw = format!(
            "  {{ \"type\": \"response.create\", \"messages\" : {}, \"extra\" : 1.000e+00 }} \n",
            input["input"]
        );
        c.send(Message::text(raw.clone())).await.unwrap();
        let result = p.next().await.unwrap().unwrap().into_text().unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_ne!(v["messages"][1]["output"], input["input"][1]["output"]);
        let want = raw.replacen(
            &input["input"][1]["output"].to_string(),
            &v["messages"][1]["output"].to_string(),
            1,
        );
        assert_eq!(result.as_str(), want);
        let turn = turn("new");
        let wrapped = format!(
            " {{ \"type\" : \"response.create\", \"res\\u0070onse\" : {turn}, \"id\" : \"\\u2603\", \"num\":1.000e+00 }}\r\n"
        );
        c.send(Message::text(wrapped.clone())).await.unwrap();
        let wire = p.next().await.unwrap().unwrap().into_text().unwrap();
        let result: Value = serde_json::from_str(&wire).unwrap();
        let replaced = &result["response"]["input"][1]["output"];
        assert!(replaced.is_string());
        assert_ne!(replaced, &turn["input"][1]["output"]);
        let want = wrapped.replacen(&turn["input"][1]["output"].to_string(), &replaced.to_string(), 1);
        assert_eq!(wire.as_str(),want);

        let mut request = m.request("/v1/responses");
        request.headers_mut().insert("x-headroom-bypass", "true".parse().unwrap());
        let (mut c,mut p) = m.connect(request).await;
        let untouched = Message::text(wrapped);
        c.send(untouched.clone()).await.unwrap();
        assert_eq!(p.next().await.unwrap().unwrap(), untouched);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_ws_preserves_ambiguous_and_untrusted_continuations() {
    let m = Mock::new(131072).await;
    std::env::set_var("HEADROOM_RESPONSES_NATIVE_WIRE", "1");
    std::env::set_var("HEADROOM_OPENAI_WS_FLATTEN_RESPONSE_CREATE", "1");
    timeout(WAIT, async {
        let (mut c,mut p) = m.connect(m.request("/v1/responses")).await;
        let bare = json!({"messages":turn("inventory")["input"]});
        c.send(Message::text(bare.to_string())).await.unwrap();
        let wire = p.next().await.unwrap().unwrap().into_text().unwrap();
        let got:Value = serde_json::from_str(&wire).unwrap();
        assert_ne!(got["messages"][1]["output"], bare["messages"][1]["output"]);
        assert!(got["messages"][1]["output"].is_string());
        assert!(got.get("type").is_none());

        let protected = json!({"type":"response.output_item.done","item":{
            "type":"function_call","call_id":"protected","name":"any__headroom_retrieve","arguments":"{}"
        }});
        let event = Message::text(protected.to_string());
        p.send(event.clone()).await.unwrap();
        assert_eq!(c.next().await.unwrap().unwrap(),event);

        let mut results = turn("new")["input"].as_array().unwrap()[1..].to_vec();
        let mut frames = vec![
            bare,
            json!({"type":"response.create","input":[],"response":turn("flat")}),
            json!({"type":"response.create","response":{"response":turn("double")}}),
            json!({"type":"response.create","response":{"input":turn("mixed")["input"],"messages":[]}}),
        ];
        for id in ["unknown","protected"] {
            results[0]["call_id"] = json!(id);
            frames.push(json!({"type":"response.create","response":{"previous_response_id":"prev","input":results}}));
        }
        for raw in frames {
            let wire = Message::text(serde_json::to_string_pretty(&raw).unwrap());
            c.send(wire.clone()).await.unwrap();
            assert_eq!(p.next().await.unwrap().unwrap(),wire);
        }
    }).await.unwrap();
}

#[tokio::test]
#[allow(clippy::result_large_err)] // tungstenite's callback response is unboxed.
async fn catch_all_preserves_upstream_prefix_escapes_and_bidirectional_frames() {
    let trusted = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trusted_addr = trusted.local_addr().unwrap();
    let configured = format!("ws://{trusted_addr}/tenant/v1/");
    let m = Mock::with_trusted_upstream(65536, Some(&configured)).await;
    timeout(WAIT, async {
        for (path, target) in [
            ("/", "/tenant/v1"),
            ("/ws?token=mock%2Bentry", "/tenant/v1/ws?token=mock%2Bentry"),
            ("/v1/realtime", "/tenant/v1/v1/realtime"),
            (
                "/p/demo/vendor/a%2Fb%3Fc?x=1&x=2&empty=",
                "/tenant/v1/vendor/a%2Fb%3Fc?x=1&x=2&empty=",
            ),
            (
                "/events/stream?target=https%3A%2F%2Fnot-a-destination.invalid",
                "/tenant/v1/events/stream?target=https%3A%2F%2Fnot-a-destination.invalid",
            ),
        ] {
            let mut req = m.request(path);
            for (name, value) in [
                ("x-headroom-base-url", "http://127.0.0.1:1/other"),
                ("x-forwarded-host", "not-a-destination.invalid"),
                ("x-bedrock-gateway-token", "private"),
                ("cookie", "must-not-leave"),
                ("origin", "https://allowed.example"),
                ("sec-websocket-protocol", "first, binary"),
                ("x-request-id", "roundtrip"),
            ] {
                req.headers_mut().insert(name, value.parse().unwrap());
            }
            let (connected, mut upstream) = tokio::join!(connect_async(req), async {
                let (tcp, _) = trusted.accept().await.unwrap();
                accept_hdr_async(tcp, |request: &Request, mut reply: Response| {
                    assert_eq!(request.uri().to_string(), target);
                    let h = request.headers();
                    assert_eq!(h["host"], trusted_addr.to_string());
                    assert_eq!(h["x-request-id"], "roundtrip");
                    assert_eq!(h["authorization"], "Bearer fake-provider");
                    assert_eq!(h["sec-websocket-protocol"], "first, binary");
                    for name in [
                        "x-headroom-base-url",
                        "x-headroom-token",
                        "x-forwarded-host",
                        "x-bedrock-gateway-token",
                        "cookie",
                        "openai-beta",
                    ] {
                        assert!(!h.contains_key(name));
                    }
                    reply
                        .headers_mut()
                        .insert("sec-websocket-protocol", "binary".parse().unwrap());
                    Ok(reply)
                })
                .await
                .unwrap()
            });
            let (mut client, reply) = connected.unwrap();
            assert_eq!(reply.headers()["sec-websocket-protocol"], "binary");
            for message in [
                Message::text(
                    serde_json::to_string_pretty(
                        &json!({"type":"response.create","response":turn("inventory")}),
                    )
                    .unwrap(),
                ),
                Message::binary(vec![0xff; 65536]),
            ] {
                client.send(message.clone()).await.unwrap();
                assert_eq!(upstream.next().await.unwrap().unwrap(), message);
                upstream.send(message.clone()).await.unwrap();
                assert_eq!(client.next().await.unwrap().unwrap(), message);
            }
            let close = Message::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "完了".into(),
            }));
            upstream.send(close.clone()).await.unwrap();
            assert_eq!(client.next().await.unwrap().unwrap(), close);
        }
        assert!(m.state.ledger.read_all().is_empty());
        assert!(timeout(Duration::from_millis(30), m.upstream.accept())
            .await
            .is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn catch_all_rejects_unsafe_paths_and_bad_auth_before_dialing() {
    let trusted = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let configured = format!("http://{}/tenant", trusted.local_addr().unwrap());
    let m = Mock::with_trusted_upstream(2048, Some(&configured)).await;
    for (path, status) in [
        ("/../other", 400),
        ("/events/./other", 400),
        ("/events/%2e", 400),
        ("/events/.%2E/other", 400),
        ("/events/%2e./other", 400),
        ("/events/%2e%2E/other", 400),
        ("//untrusted.invalid/path", 400),
        ("/events/%5cname", 400),
        ("/events/%00", 400),
        ("/events/no-bearer", 401),
        ("/events/foreign", 403),
    ] {
        let mut req = m.request(path);
        if status == 401 {
            req.headers_mut().remove("authorization");
        }
        if status == 403 {
            req.headers_mut()
                .insert("origin", "https://denied.invalid".parse().unwrap());
        }
        let result = timeout(WAIT, connect_async(req)).await.unwrap();
        assert!(
            matches!(result,Err(Error::Http(ref response)) if response.status()==status),
            "{path}: {result:?}"
        );
    }
    assert!(timeout(Duration::from_millis(30), trusted.accept())
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(30), m.upstream.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn catch_all_bad_configuration_never_uses_a_default() {
    for configured in [
        "",
        "not a URL",
        "http://example.invalid",
        "ws://u:p@127.0.0.1:1/",
        "ws://127.0.0.1:1/?key=secret",
        "ws://127.0.0.1:1/#frag",
    ] {
        let m = Mock::with_trusted_upstream(2048, Some(configured)).await;
        let result = timeout(WAIT, connect_async(m.request("/events/live")))
            .await
            .unwrap();
        assert!(matches!(result,Err(Error::Http(ref response)) if response.status()==502));
        assert!(timeout(Duration::from_millis(20), m.upstream.accept())
            .await
            .is_err());
    }
}

#[tokio::test]
async fn catch_all_uses_the_same_caps_and_leaves_plain_http_on_its_own_route() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let trusted = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let configured = format!("http://{}/prefix", trusted.local_addr().unwrap());
    let m = Mock::with_trusted_upstream(2048, Some(&configured)).await;
    timeout(WAIT, async {
        let (client, mut server) = tokio::join!(connect_async(m.request("/events")), async {
            let (tcp, _) = trusted.accept().await.unwrap();
            accept_async(tcp).await.unwrap()
        });
        let (mut client, _) = client.unwrap();
        client.send(Message::binary(vec![0; 2049])).await.unwrap();
        assert!(matches!(
            server.next().await,
            Some(Ok(Message::Close(Some(CloseFrame {
                code: CloseCode::Size,
                ..
            }))))
        ));

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = http
            .get(format!("http://{}/events", m.addr))
            .header("x-headroom-token", "proxy-only")
            .send();
        let (wire, ()) = tokio::join!(request, async {
            let (mut fallback, _) = m.upstream.accept().await.unwrap();
            let mut buf = [0; 1024];
            let n = fallback.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"GET /vendor/v4/events "));
            fallback
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let wire = wire.unwrap();
        assert_eq!(wire.status(), 200);
        assert_eq!(wire.bytes().await.unwrap().as_ref(), b"ok");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn catch_all_does_not_follow_a_redirect_or_leak_its_headers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let trusted = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let configured = format!("http://{}/prefix", trusted.local_addr().unwrap());
    let m = Mock::with_trusted_upstream(2048, Some(&configured)).await;
    let redirect = TcpListener::bind("127.0.0.1:0").await.unwrap();
    timeout(WAIT, async {
        let (result, ()) = tokio::join!(connect_async(m.request("/events")), async {
            let (mut socket, _) = trusted.accept().await.unwrap();
            let mut buf = [0;1024];
            socket.read_exact(&mut buf[..4]).await.unwrap();
            assert_eq!(&buf[..4], b"GET ");
            let target = format!("ws://{}/elsewhere",redirect.local_addr().unwrap());
            let response = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}\r\nContent-Length: 0\r\nSet-Cookie: private=value\r\n\r\n");
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        let Err(Error::Http(reply)) = result else { panic!("unexpected connection") };
        assert_eq!(reply.status(), 502);
        assert!(!reply.headers().contains_key("location"));
        assert!(!reply.headers().contains_key("set-cookie"));
        assert!(timeout(Duration::from_millis(30), redirect.accept()).await.is_err());
    })
    .await
    .unwrap();
}
