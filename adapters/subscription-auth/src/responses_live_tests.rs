//! The mock refuses to release its terminal event until the HTTP client
//! has already observed an earlier text delta across the adapter/stock hop.
use super::*;
use crate::proxy::{
    tests::{body as input, client, Stock},
    Plan,
};
use axum::{body::Body, http::StatusCode, response::Response as HttpResponse};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_stream::wrappers::ReceiverStream;

const DISCOVERY: &str = "/.well-known/openid-configuration";
const PARTIAL: &str = "前半";

fn created() -> Value {
    json!({"type":"response.created","sequence_number":0,
        "response":{"id":"resp_synthetic","status":"in_progress","model":"fixture"}})
}

fn delta(n: u64, text: &str) -> Value {
    json!({"type":"response.output_text.delta","sequence_number":n,"item_id":"msg_synthetic",
        "content_index":0,"output_index":0,"delta":text})
}

fn completed(n: u64, text: &str) -> Value {
    json!({"type":"response.completed","sequence_number":n,
        "response":{"id":"resp_synthetic","status":"completed","model":"fixture","output":[
            {"id":"msg_synthetic","type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
        ],"usage":{"input_tokens":4,"output_tokens":2}}})
}

fn record(event: &Value) -> String {
    format!(
        "event: {}\r\ndata: {event}\r\n\r\n",
        event["type"].as_str().unwrap()
    )
}

async fn provider(response: HttpResponse, grant: Value) -> Mock {
    Mock::new(vec![
        reply(initial()),
        reply(fixture()["jwks"].clone()),
        reply(grant),
        reply(json!({"models":[{"slug":"fixture","visibility":"list","display_name":"Fixture"}]})),
        response,
        reply(
            json!({"issuer":oidc::ISSUER,"revocation_endpoint":"https://auth.openai.com/revoke"}),
        ),
        ().into_response(),
    ])
    .await
}

async fn check_revoke(mut mock: Mock, session: Session) {
    session.sign_out().await.unwrap();
    mock.next(PUBLIC_TOKEN);
    mock.next(KEYS);
    mock.next(PUBLIC_TOKEN);
    mock.next("/v1/models");
    let post = mock.next("/v1/responses");
    assert_eq!(post.headers["authorization"], "Bearer mock-next");
    assert!(!post.headers.contains_key("x-not-for-provider"));
    assert_eq!(
        serde_json::from_slice::<Value>(&post.body).unwrap(),
        input()
    );
    mock.next(DISCOVERY);
    assert_eq!(mock.next("/revoke").form()["token"], "mock-next-refresh");
    assert!(mock.requests.try_recv().is_err());
}

#[derive(Clone, Copy, Debug)]
enum End {
    Complete,
    Eof,
    IncompleteTerminal,
    Cancel,
    Disconnect,
    Expire,
    Failure,
    GrantEcho,
    SplitGrant,
    SplitSummaryGrant,
    SequenceGap,
    WrongId,
    WrongText,
    TooLarge,
}

async fn exercise(end: End) {
    let (out, incoming) = mpsc::channel::<std::io::Result<Vec<u8>>>(4);
    let mut grant = refreshed();
    if matches!(end, End::Expire) {
        grant["expires_in"] = 8.into();
        grant["earliest_refresh_at"] = (crate::now().unwrap() + 8).into();
    }
    let mock = provider(
        (
            [
                ("content-type", "text/event-stream; charset=UTF-8"),
                ("set-cookie", "private-cookie"),
                ("x-private", "mock-next"),
            ],
            Body::from_stream(ReceiverStream::new(incoming)),
        )
            .into_response(),
        grant,
    )
    .await;
    let mut session = finish(&mock, None).await.unwrap();
    let plan = Plan::new("fixture", 1).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (cancel, stop) = oneshot::channel::<()>();
    let proxy = plan.chatgpt_live(
        &mut session,
        |addr, ticket, _| {
            tx.send((addr, ticket.to_owned())).unwrap();
            Ok(())
        },
        async {
            let _ = stop.await;
        },
    );

    let run = async {
        let (addr, ticket) = rx.recv().await.unwrap();
        let mut stock = Stock::start(addr).await;
        let start = format!(
            "\u{feff}: private-comment\r\n\r\n{}{}",
            record(&created()),
            record(&delta(1, PARTIAL))
        );
        let split = start.find(PARTIAL).unwrap() + 1;
        out.send(Ok(start.as_bytes()[..split].to_owned()))
            .await
            .unwrap();
        out.send(Ok(start.as_bytes()[split..].to_owned()))
            .await
            .unwrap();
        let mut response = client()
            .post(format!("http://{}/v1/responses", stock.addr))
            .header("x-not-for-provider", "private")
            .bearer_auth(&ticket)
            .json(&input())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert!(!response.headers().contains_key("content-length"));
        assert!(!response.headers().contains_key("set-cookie"));
        assert!(!response.headers().contains_key("x-private"));
        let mut bytes = Vec::new();
        while !bytes
            .windows(PARTIAL.len())
            .any(|w| w == PARTIAL.as_bytes())
        {
            let chunk = response
                .chunk()
                .await
                .unwrap()
                .expect("EOF before first delta");
            bytes.extend_from_slice(&chunk);
        }
        // The terminal event does not exist yet. Waiting for full buffering
        // before exposing a delta would deadlock and fail this test's timeout.
        let early = std::str::from_utf8(&bytes).unwrap();
        assert!(early.contains("response.created"));
        assert!(!early.contains("response.completed"));
        let tail = match end {
            End::Complete => format!(
                "{}{}: private-trailer\n\n",
                record(&delta(2, "後半")),
                record(&completed(3, "前半後半"))
            ),
            End::Eof => String::new(),
            // Even valid terminal JSON is only an SSE event once dispatched.
            End::IncompleteTerminal => format!("data: {}\r\n", completed(2, PARTIAL)),
            End::Failure => record(&json!({"type":"response.failed","sequence_number":2,
                "response":{"status":"failed","error":{"message":"private diagnostic mock-next"}}})),
            End::Cancel => {
                cancel.send(()).unwrap();
                String::new()
            }
            End::Disconnect => {
                drop(response);
                out.closed().await;
                stock.finish(&[&ticket]);
                return;
            }
            End::Expire => {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(9)).await;
                tokio::time::resume();
                String::new()
            }
            End::GrantEcho => record(&delta(2, "Bearer mock-next-refresh")),
            End::SplitGrant => format!(
                "{}{}",
                record(&delta(2, "mock-")),
                record(&delta(3, "next"))
            ),
            End::SplitSummaryGrant => format!(
                "{}{}{}",
                record(
                    &json!({"type":"response.reasoning_summary_text.delta","sequence_number":2,"delta":"mock-"})
                ),
                record(&delta(3, "後半")),
                record(
                    &json!({"type":"response.reasoning_summary_text.delta","sequence_number":4,"delta":"next"})
                )
            ),
            End::SequenceGap => record(&completed(7, PARTIAL)),
            End::WrongId => {
                let mut e = completed(2, PARTIAL);
                e["response"]["id"] = "resp_other".into();
                record(&e)
            }
            End::WrongText => record(&completed(2, "different")),
            End::TooLarge => record(&delta(2, &"x".repeat(1024 * 1024))),
        };
        if !tail.is_empty() {
            out.send(Ok(tail.into_bytes())).await.unwrap();
        }
        if matches!(end, End::Eof | End::IncompleteTerminal) {
            drop(out);
        } else {
            // The relay must stop reading after success, cancellation or
            // failure even if the provider has not closed the response.
            out.closed().await;
        }
        while let Some(chunk) = response.chunk().await.unwrap() {
            bytes.extend_from_slice(&chunk);
        }
        let wire = String::from_utf8(bytes).unwrap();
        for secret in [
            "mock-next",
            "private",
            "resp_other",
            "different",
            ticket.as_str(),
        ] {
            assert!(
                !wire.contains(secret),
                "unexpected field returned for {end:?}"
            );
        }
        let events: Vec<Value> = wire
            .lines()
            .filter_map(|s| s.strip_prefix("data: "))
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        for (idx, event) in events.iter().enumerate() {
            assert_eq!(event["sequence_number"], idx as u64);
        }
        for kind in [
            "response.output_text.delta",
            "response.reasoning_summary_text.delta",
        ] {
            let assembled = events
                .iter()
                .filter(|e| e["type"] == kind)
                .map(|e| e["delta"].as_str().unwrap())
                .collect::<String>();
            assert!(!assembled.contains("mock-next"));
        }
        assert_eq!(events[0], created());
        assert_eq!(events[1], delta(1, PARTIAL));
        if matches!(end, End::Complete) {
            assert_eq!(events.len(), 4);
            assert_eq!(events[2], delta(2, "後半"));
            assert_eq!(events[3], completed(3, "前半後半"));
        } else {
            assert!(!wire.contains("response.completed"));
            let last = events.last().unwrap();
            assert_eq!(last["type"], "error");
            assert_eq!(last["code"], "incomplete_stream");
        }
        stock.finish(&[&ticket]);
    };
    let (result, ()) = timeout(Duration::from_secs(25), async { tokio::join!(proxy, run) })
        .await
        .unwrap_or_else(|_| panic!("stream stalled for {end:?}"));
    if matches!(end, End::Complete) {
        assert_eq!(result, Ok(1));
    } else if matches!(end, End::Expire) {
        assert_eq!(result, Err(Error::Expired));
    } else {
        assert!(result.is_err(), "false successful turn for {end:?}");
    }
    check_revoke(mock, session).await;
}

#[tokio::test]
async fn live_delta_arrives_before_terminal_release_with_order_and_usage() {
    exercise(End::Complete).await;
}

#[tokio::test]
async fn live_eof_provider_failure_and_interrupt_never_report_success() {
    for end in [
        End::Eof,
        End::IncompleteTerminal,
        End::Failure,
        End::Cancel,
        End::Disconnect,
    ] {
        exercise(end).await;
    }
}

#[tokio::test]
async fn live_silent_provider_stops_at_grant_expiry_without_replay() {
    exercise(End::Expire).await;
}

#[tokio::test]
async fn live_rejects_reflected_grants_wrong_sequence_id_text_and_record_size() {
    for end in [
        End::GrantEcho,
        End::SplitGrant,
        End::SplitSummaryGrant,
        End::SequenceGap,
        End::WrongId,
        End::WrongText,
        End::TooLarge,
    ] {
        exercise(end).await;
    }
}

#[tokio::test]
async fn live_rejects_untrusted_or_invalid_content_before_sending_http_success() {
    let start = record(&created());
    let mut duplicate = ([("content-type", "text/event-stream")], start.clone()).into_response();
    duplicate
        .headers_mut()
        .append("content-type", "text/html".parse().unwrap());
    for response in [
        duplicate,
        ([("content-type", "text/html")], start.clone()).into_response(),
        (
            [("content-type", "text/event-stream; charset=latin1")],
            start.clone(),
        )
            .into_response(),
        (
            [
                ("content-type", "text/event-stream"),
                ("content-encoding", "gzip"),
            ],
            start.clone(),
        )
            .into_response(),
        (
            StatusCode::TEMPORARY_REDIRECT,
            [
                ("location", "http://127.0.0.1:1"),
                ("content-type", "text/event-stream"),
            ],
            start,
        )
            .into_response(),
        (
            [("content-type", "text/event-stream")],
            record(&delta(0, "private")),
        )
            .into_response(),
        (
            [("content-type", "text/event-stream")],
            "data: malformed private\n\n",
        )
            .into_response(),
    ] {
        let mock = provider(response, refreshed()).await;
        let mut session = finish(&mock, None).await.unwrap();
        let plan = Plan::new("fixture", 1).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let proxy = plan.chatgpt_live(
            &mut session,
            |addr, ticket, _| {
                tx.send((addr, ticket.to_owned())).unwrap();
                Ok(())
            },
            std::future::pending(),
        );
        let caller = async {
            let (addr, ticket) = rx.recv().await.unwrap();
            let answer = client()
                .post(format!("http://{addr}/v1/responses"))
                .bearer_auth(ticket)
                .json(&input())
                .send()
                .await
                .unwrap();
            assert_eq!(answer.status(), 502);
            assert!(!answer.headers().contains_key("location"));
            assert_eq!(answer.text().await.unwrap(), "");
        };
        let (result, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(proxy, caller)
        })
        .await
        .unwrap();
        assert!(result.is_err());
        check_revoke(mock, session).await;
    }
}
