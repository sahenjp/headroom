//! Public SDK 2.0.12 plus a synthetic stdio peer and the optional stock proxy.
use super::*;
use crate::proxy::{
    tests::{client, Stock},
    Plan,
};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Complete,
    Eof,
    Cancel,
    Disconnect,
    Aborted,
    Failure,
    WrongId,
    WrongText,
    WrongReceipt,
    WrongField,
    SplitGrant,
    Oversize,
    NoAuth,
}

fn event(id: &str, kind: &str, data: Value) -> Value {
    json!({"id":id, "timestamp":"2026-01-01T00:00:00Z","type":kind,"data":data})
}

fn delta(id: &str, text: &str) -> Value {
    event(
        id,
        "assistant.message_delta",
        json!({"messageId":"a","deltaContent":text}),
    )
}

async fn notify(io: &mut DuplexStream, session: &str, event: Value) {
    send(
        io,
        json!({"jsonrpc":"2.0","method":"session.event","params":{
            "sessionId":session,"event":event
        }}),
    )
    .await;
}

async fn finish(io: &mut DuplexStream, name: &str) {
    let mut rpc = receive(io).await;
    // Dropping an active send_and_wait first cancels the RPC. A request
    // already answered no longer needs that cancellation notice.
    if name == "session.abort" && rpc["method"] == "$/cancelRequest" {
        assert!(rpc["params"]["id"].is_number());
        assert!(!rpc.to_string().contains("ghu_fixture"));
        rpc = receive(io).await;
    }
    assert_eq!(rpc["method"], name);
    assert!(!rpc.to_string().contains("ghu_fixture"));
    result(io, &rpc, json!({"success":true})).await;
}

async fn runtime(mut peer: DuplexStream, end: End, release: oneshot::Receiver<()>) {
    let id = prepare(&mut peer, end != End::NoAuth, true).await;
    if end == End::NoAuth {
        finish(&mut peer, "session.detach").await;
        return;
    }
    let prompt = receive(&mut peer).await;
    assert_eq!(prompt["method"], "session.sendAndWait");
    assert_eq!(prompt["params"]["sessionId"], id);
    assert_eq!(prompt["params"]["prompt"], "synthetic input");
    assert!(!prompt.to_string().contains("ghu_fixture"));
    let mut child = delta("child", "private child text");
    child["agentId"] = "child".into();
    notify(&mut peer, &id, child).await;
    notify(
        &mut peer,
        &id,
        event(
            "internal",
            "assistant.reasoning_delta",
            json!({"deltaContent":"private reasoning"}),
        ),
    )
    .await;
    notify(
        &mut peer,
        &id,
        event("start", "assistant.message_start", json!({"messageId":"a"})),
    )
    .await;
    notify(&mut peer, &id, delta("first", "前半")).await;
    // No terminal event or response until the HTTP reader sees the first delta.
    release.await.unwrap();
    match end {
        End::Eof => return,
        End::Cancel | End::Disconnect => {
            let mut remaining = vec![];
            peer.read_to_end(&mut remaining).await.unwrap();
            assert!(!String::from_utf8_lossy(&remaining).contains("ghu_fixture"));
            return;
        }
        End::Complete | End::Aborted | End::WrongText | End::WrongReceipt => {
            notify(&mut peer, &id, delta("second", "後半")).await;
            let text = if end == End::WrongText {
                "different"
            } else {
                "前半後半"
            };
            let mut answer = event(
                "answer",
                "assistant.message",
                json!({
                    "messageId":"a","content":text, "reasoningText":"private",
                    "originatingMessageId":"request"
                }),
            );
            notify(&mut peer, &id, answer.clone()).await;
            if end == End::WrongReceipt {
                answer["id"] = "unrelated".into();
            }
            result(
                &mut peer,
                &prompt,
                json!({
                    "messageId":"request", "aborted":false,"completionEventId":"idle",
                    "response":answer
                }),
            )
            .await;
            notify(
                &mut peer,
                &id,
                event(
                    "idle",
                    "session.idle",
                    json!({"aborted":end == End::Aborted}),
                ),
            )
            .await;
        }
        End::Failure => {
            notify(
                &mut peer,
                &id,
                event(
                    "failure",
                    "session.error",
                    json!({"message":"private diagnostic ghu_fixture"}),
                ),
            )
            .await
        }
        End::WrongId => {
            let mut other = delta("other", "private");
            other["data"]["messageId"] = "b".into();
            notify(&mut peer, &id, other).await;
        }
        End::WrongField => {
            notify(
                &mut peer,
                &id,
                event(
                    "legacy",
                    "assistant.message_delta",
                    json!({"messageId":"a","delta":"private"}),
                ),
            )
            .await
        }
        End::SplitGrant => {
            notify(&mut peer, &id, delta("left", "ghu_")).await;
            notify(&mut peer, &id, delta("right", "fixture")).await;
        }
        End::Oversize => notify(&mut peer, &id, delta("big", &"x".repeat(65537))).await,
        End::NoAuth => unreachable!(),
    }
    if end != End::Complete {
        finish(&mut peer, "session.abort").await;
    }
    finish(&mut peer, "session.detach").await;
}

async fn exercise(end: End) {
    let mut mock = Mock::new(vec![
        reply(json!({"device_code":"synthetic","user_code":"UNIT-TEST","verification_uri":"https://github.com/login/device","expires_in":30,"interval":1})),
        reply(json!({"access_token":"ghu_fixture","refresh_token":"ghr_fixture","expires_in":28800,"token_type":"bearer","scope":""})),
    ]).await;
    let login = Login::begin(mock.wire(), "unit-test-app").await.unwrap();
    let active = Arc::new(Mutex::new(login.finish().await.unwrap()));
    assert_eq!(
        mock.next("/login/device/code").form()["scope"],
        "offline_access"
    );
    mock.next("/login/oauth/access_token");
    let plan = Plan::new("test-model", 1).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (cancel, stop) = oneshot::channel::<()>();
    let (release, gate) = oneshot::channel();
    let (app, peer) = tokio::io::duplex(96 * 1024);
    let mut io = Some(app);
    let proxy = plan.chat_sse(
        |addr, ticket, _| {
            tx.send((addr, ticket.to_owned())).unwrap();
            Ok(())
        },
        async {
            let _ = stop.await;
        },
        async |text, stream| {
            let (read, write) = tokio::io::split(io.take().expect("unexpected replay"));
            let cwd = tempfile::tempdir().unwrap();
            Runner::invoke_live(
                &active,
                read,
                write,
                cwd.path(),
                "test-model",
                text,
                async |delta| stream.delta(delta).await,
            )
            .await
        },
    );
    let caller = async {
        let (addr, ticket) = rx.recv().await.unwrap();
        let mut stock = Stock::start(addr).await;
        let payload = json!({"model":"test-model","stream":true,
            "messages":[{"role":"user","content":"synthetic input"}]});
        let mut response = client()
            .post(format!("http://{}/v1/chat/completions", stock.addr))
            .bearer_auth(&ticket)
            .json(&payload)
            .send()
            .await
            .unwrap();
        if end == End::NoAuth {
            assert_eq!(response.status(), 502);
            assert!(!response.text().await.unwrap().contains("ghu_fixture"));
            stock.finish(&[&ticket]);
            return;
        }
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let mut raw = vec![];
        while !raw.windows("前半".len()).any(|s| s == "前半".as_bytes()) {
            raw.extend_from_slice(
                &response
                    .chunk()
                    .await
                    .unwrap()
                    .expect("first delta missing"),
            );
        }
        assert!(!String::from_utf8_lossy(&raw).contains("[DONE]"));
        release.send(()).unwrap();
        if end == End::Cancel {
            cancel.send(()).unwrap();
        }
        if end == End::Disconnect {
            drop(response);
            stock.finish(&[&ticket]);
            return;
        }
        while let Some(bytes) = response.chunk().await.unwrap() {
            raw.extend_from_slice(&bytes);
        }
        let wire = String::from_utf8(raw).unwrap();
        for secret in [
            "private",
            "different",
            "unrelated",
            "ghu_fixture",
            "ghr_fixture",
            "synthetic input",
            &ticket,
        ] {
            assert!(!wire.contains(secret));
        }
        let mut text = String::new();
        let mut id = None;
        let mut done = false;
        let mut error = false;
        let mut stop = false;
        for line in wire.lines().filter_map(|s| s.strip_prefix("data: ")) {
            assert!(!done && !error);
            if line == "[DONE]" {
                assert!(stop);
                done = true;
                continue;
            }
            let event: Value = serde_json::from_str(line).unwrap();
            if !event["error"].is_null() {
                error = true;
                assert_eq!(event["error"]["code"], "incomplete_stream");
                continue;
            }
            assert_eq!(event["object"], "chat.completion.chunk");
            assert_eq!(event["model"], "test-model");
            assert!(event.get("usage").is_none());
            let actual = event["id"].as_str().unwrap();
            assert_eq!(id.get_or_insert_with(|| actual.to_owned()), actual);
            let choice = &event["choices"][0];
            if text.is_empty() {
                assert_eq!(choice["delta"]["role"], "assistant");
            }
            if let Some(part) = choice["delta"]["content"].as_str() {
                text.push_str(part);
            }
            assert!(!stop);
            stop = choice["finish_reason"] == "stop";
        }
        assert!(!text.contains("ghu_fixture"));
        if end == End::Complete {
            assert_eq!(text, "前半後半");
            assert!(done && stop && !error);
        } else {
            assert!(!done && !stop && error);
        }
        stock.finish(&[&ticket]);
    };
    let (result, (), ()) = timeout(Duration::from_secs(20), async {
        tokio::join!(proxy, caller, runtime(peer, end, gate))
    })
    .await
    .unwrap_or_else(|_| panic!("stock/SDK stalled for {end:?}"));
    if end == End::Complete {
        assert_eq!(result, Ok(1));
    } else {
        assert!(result.is_err());
    }
    assert!(mock.requests.try_recv().is_err());
    let weak = Arc::downgrade(&active);
    drop(active);
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn sdk_chat_first_delta_precedes_root_message_and_receipt() {
    exercise(End::Complete).await;
}

#[tokio::test]
async fn sdk_chat_disconnect_cancel_error_and_orphaned_stream_have_no_done() {
    for end in [
        End::Eof,
        End::Cancel,
        End::Disconnect,
        End::Failure,
        End::Aborted,
    ] {
        exercise(end).await;
    }
}

#[tokio::test]
async fn sdk_chat_no_implicit_auth_invalid_message_receipt_or_grant_reflection() {
    for end in [
        End::NoAuth,
        End::WrongId,
        End::WrongText,
        End::WrongReceipt,
        End::WrongField,
        End::SplitGrant,
        End::Oversize,
    ] {
        exercise(end).await;
    }
}
