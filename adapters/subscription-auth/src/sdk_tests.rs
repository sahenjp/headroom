//! Real SDK and synthetic IPC peer. No platform runtime, account, or network
//! beyond the loopback GitHub App grant fixture.
use super::*;
use crate::{
    copilot::Login,
    tests::{reply, Mock},
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

async fn receive(io: &mut DuplexStream) -> Value {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        assert!(header.len() < 1024);
        header.push(io.read_u8().await.unwrap());
    }
    let len = std::str::from_utf8(&header)
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix("Content-Length: ")
                .map(|n| n.parse::<usize>().unwrap())
        })
        .unwrap();
    let mut bytes = vec![0; len];
    io.read_exact(&mut bytes).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn send(io: &mut DuplexStream, v: Value) {
    let payload = v.to_string();
    io.write_all(format!("Content-Length: {}\r\n\r\n{payload}", payload.len()).as_bytes())
        .await
        .unwrap();
}

async fn result(io: &mut DuplexStream, request: &Value, v: Value) {
    send(io, json!({"jsonrpc":"2.0","id":request["id"],"result":v})).await;
}

async fn prepare(io: &mut DuplexStream, authorize: bool, streaming: bool) -> String {
    let hello = receive(io).await;
    assert_eq!(hello["method"], "connect");
    assert!(!hello.to_string().contains("ghu_fixture"));
    result(
        io,
        &hello,
        json!({"ok":true,"protocolVersion":4,"version":"fixture"}),
    )
    .await;
    let create = receive(io).await;
    assert_eq!(create["method"], "session.create");
    let options = &create["params"];
    assert_eq!(options["model"], "test-model");
    assert_eq!(options["tools"]["availableTools"], json!([]));
    assert_eq!(options["enableConfigDiscovery"], false);
    assert_eq!(options["github"]["telemetryEnabled"], false);
    assert!(!options.to_string().contains("ghu_fixture"));
    if streaming {
        assert_eq!(options["events"]["streaming"], true);
    } else {
        assert_ne!(options["events"]["streaming"], true);
    }
    let registration = &options["github"]["tokenProviderRegistrationId"];
    let id = options["sessionId"].as_str().unwrap();
    assert!(registration.is_string());
    if authorize {
        for (host, session, reason, ok) in [
            ("other.invalid", id, "initial", false),
            ("github.com", "wrong-session", "initial", false),
            ("github.com", id, "refresh", false),
            ("github.com", id, "initial", true),
            ("github.com", id, "initial", false),
        ] {
            send(io,json!({
                "jsonrpc":"2.0","id":500,"method":"gitHubToken.getToken",
                "params":{"registrationId":registration,"host":host,"sessionId":session,"reason":reason}
            })).await;
            let token = receive(io).await;
            assert!(!token.to_string().contains("ghr_fixture"));
            if ok {
                assert_eq!(token["result"]["accessToken"], "ghu_fixture");
                assert_eq!(token["result"]["expiresIn"], 28800);
            } else {
                assert_eq!(token["result"]["kind"], "cancelled");
                assert!(!token.to_string().contains("ghu_fixture"));
            }
        }
    }
    result(io, &create, json!({"sessionId":id})).await;
    let patch = receive(io).await;
    assert_eq!(patch["method"], "session.options.update");
    result(io, &patch, json!({"success":true})).await;
    id.to_owned()
}

async fn fake_runtime(mut io: DuplexStream, authorize: bool) {
    let id = prepare(&mut io, authorize, false).await;
    if authorize {
        let prompt = receive(&mut io).await;
        assert_eq!(prompt["method"], "session.sendAndWait");
        assert_eq!(prompt["params"]["prompt"], "synthetic input");
        assert!(!prompt.to_string().contains("ghu_fixture"));
        result(&mut io,&prompt,json!({
            "messageId":"request","aborted":false,"completionEventId":"idle",
            "response":{"id":"answer","timestamp":"2026-01-01T00:00:00Z",
                        "type":"assistant.message","data":{"messageId":"answer","content":"synthetic answer"}}
        })).await;
        send(&mut io,json!({"jsonrpc":"2.0","method":"session.event","params":{
            "sessionId":id,"event":{"id":"idle","timestamp":"2026-01-01T00:00:00Z","type":"session.idle","data":{}}
        }})).await;
    }
    let detach = receive(&mut io).await;
    assert_eq!(detach["method"], "session.detach");
    result(&mut io, &detach, json!({"success":true})).await;
}

#[tokio::test]
async fn device_grant_to_real_sdk_with_bound_single_use_ipc_and_no_ambient_fallback() {
    for authorize in [true, false] {
        let mut mock = Mock::new(vec![
            reply(json!({"device_code":"synthetic","user_code":"UNIT-TEST","verification_uri":"https://github.com/login/device","expires_in":30,"interval":1})),
            reply(json!({"access_token":"ghu_fixture","refresh_token":"ghr_fixture","expires_in":28800,"token_type":"bearer","scope":""}))
        ]).await;
        let login = Login::begin(mock.wire(), "unit-test-app").await.unwrap();
        assert_eq!(login.verification().1, "UNIT-TEST");
        let session = Arc::new(Mutex::new(login.finish().await.unwrap()));
        assert_eq!(
            mock.next("/login/device/code").form()["client_id"],
            "unit-test-app"
        );
        assert_eq!(
            mock.next("/login/oauth/access_token").form()["device_code"],
            "synthetic"
        );
        let (app, peer) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(app);
        let cwd = tempfile::tempdir().unwrap();
        let (answer, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(
                Runner::invoke(
                    &session,
                    reader,
                    writer,
                    cwd.path(),
                    "test-model",
                    "synthetic input"
                ),
                fake_runtime(peer, authorize)
            )
        })
        .await
        .unwrap();
        if authorize {
            assert_eq!(answer.as_deref(), Ok("synthetic answer"));
        } else {
            assert_eq!(answer, Err(Error::Denied));
        }
        assert!(mock.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn bounded_chat_proxy_uses_separate_real_sdk_sessions_on_one_grant() {
    use crate::proxy::{
        tests::{client, Stock},
        Plan,
    };

    let mut mock = Mock::new(vec![
        reply(json!({"device_code":"synthetic","user_code":"UNIT-TEST","verification_uri":"https://github.com/login/device","expires_in":30,"interval":1})),
        reply(json!({"access_token":"ghu_fixture","refresh_token":"ghr_fixture","expires_in":28800,"token_type":"bearer","scope":""})),
    ]).await;
    let login = Login::begin(mock.wire(), "unit-test-app").await.unwrap();
    let active = Arc::new(Mutex::new(login.finish().await.unwrap()));
    mock.next("/login/device/code");
    mock.next("/login/oauth/access_token");
    let plan = Plan::new("test-model", 2).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut turns = 0;
    let proxy = plan.chat(
        |addr, ticket, _| {
            tx.send((addr, ticket.to_owned())).unwrap();
            Ok(())
        },
        std::future::pending(),
        async |text| {
            turns += 1;
            let (app, peer) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(app);
            let cwd = tempfile::tempdir().unwrap();
            let (answer, ()) = tokio::join!(
                Runner::invoke(&active, reader, writer, cwd.path(), "test-model", text),
                fake_runtime(peer, true)
            );
            answer
        },
    );
    let caller = async {
        let (addr, first) = rx.recv().await.unwrap();
        let mut stock = Stock::start(addr).await;
        let payload = json!({"model":"test-model","messages":[{"role":"user","content":"synthetic input"}],"stream":false});
        let path = format!("http://{}/v1/chat/completions", stock.addr);
        let post = |ticket: &str| {
            client()
                .post(&path)
                .bearer_auth(ticket)
                .json(&payload)
                .send()
        };
        let first_reply = post(&first).await.unwrap();
        assert_eq!(first_reply.status(), 200);
        let first_body = first_reply.json::<Value>().await.unwrap();
        assert_eq!(
            first_body["choices"][0]["message"]["content"],
            "synthetic answer"
        );
        assert_eq!(first_body["model"], "test-model");
        assert!(first_body.get("usage").is_none());
        assert!(!first_body.to_string().contains("ghu_fixture"));
        let (same, second) = rx.recv().await.unwrap();
        assert_eq!(same, addr);
        assert_ne!(first, second);
        assert_eq!(post(&first).await.unwrap().status(), 403);
        let second_reply = post(&second).await.unwrap();
        assert_eq!(second_reply.status(), 200);
        let second_body = second_reply.json::<Value>().await.unwrap();
        assert_ne!(first_body["id"], second_body["id"]);
        stock.finish(&[&first, &second]);
    };
    let (result, ()) = timeout(Duration::from_secs(45), async {
        tokio::join!(proxy, caller)
    })
    .await
    .unwrap();
    assert_eq!(result, Ok(2));
    assert_eq!(turns, 2);
    assert_eq!(Arc::strong_count(&active), 1);
    assert!(mock.requests.try_recv().is_err());
}

#[path = "sdk_live_tests.rs"]
mod live;

#[path = "acceptance_sdk_tests.rs"]
mod acceptance;
