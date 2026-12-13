//! The production acceptance function against the signed loopback fixture.
//! No authorization pages, accounts, real providers or user text.
use super::*;
use crate::acceptance::{Failure, Probe, PROMPT};
use axum::http::StatusCode;

const DISCOVERY: &str = "/.well-known/openid-configuration";

fn discovery() -> axum::response::Response {
    reply(json!({"issuer":oidc::ISSUER,"revocation_endpoint":"https://auth.openai.com/revoke"}))
}

fn answer(text: &str) -> axum::response::Response {
    let event = json!({
        "type":"response.completed",
        "response":{"status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
        ]}
    });
    (
        [("content-type", "text/event-stream")],
        format!("data: {event}\n\n"),
    )
        .into_response()
}

#[tokio::test]
async fn acceptance_requires_the_fixed_answer_and_confirmed_revocation() {
    for (text, status, expected) in [
        ("HEADROOM_OK", StatusCode::OK, Ok(())),
        (
            "unexpected private text",
            StatusCode::OK,
            Err(Failure::UnexpectedReply),
        ),
        (
            "HEADROOM_OK",
            StatusCode::BAD_REQUEST,
            Err(Failure::RevocationUnconfirmed),
        ),
    ] {
        let mut mock = Mock::new(vec![
            reply(initial()),
            reply(fixture()["jwks"].clone()),
            reply(refreshed()),
            reply(
                json!({"models":[{"slug":"fixture","visibility":"list","display_name":"Fixture"}]}),
            ),
            answer(text),
            discovery(),
            status.into_response(),
        ])
        .await;
        let session = finish(&mock, None).await.unwrap();
        let result = Probe::new("fixture")
            .unwrap()
            .chatgpt(session, std::future::pending())
            .await;
        assert_eq!(result, expected);
        assert!(!format!("{result:?}").contains("private"));
        mock.next(PUBLIC_TOKEN);
        mock.next(KEYS);
        mock.next(PUBLIC_TOKEN);
        mock.next("/v1/models");
        let sent = mock.next("/v1/responses");
        assert_eq!(sent.headers["authorization"], "Bearer mock-next");
        assert_eq!(
            serde_json::from_slice::<Value>(&sent.body).unwrap(),
            json!({
                "model":"fixture", "store":false, "stream":true,
                "input":[{"role":"user","content":PROMPT}]
            })
        );
        mock.next(DISCOVERY);
        let revoke = mock.next("/revoke").form();
        assert_eq!(revoke["token"], "mock-next-refresh");
        assert!(mock.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn acceptance_hidden_model_and_cancellation_are_not_inference() {
    for cancelled in [false, true] {
        let mut plan = vec![reply(initial()), reply(fixture()["jwks"].clone())];
        if !cancelled {
            plan.push(reply(refreshed()));
            plan.push(reply(
                json!({"models":[{"slug":"fixture","visibility":"hidden"}]}),
            ));
        }
        plan.push(discovery());
        plan.push(().into_response());
        let mut mock = Mock::new(plan).await;
        let session = finish(&mock, None).await.unwrap();
        let result = Probe::new("fixture")
            .unwrap()
            .chatgpt(session, async {
                if !cancelled {
                    std::future::pending::<()>().await;
                }
            })
            .await;
        mock.next(PUBLIC_TOKEN);
        mock.next(KEYS);
        if cancelled {
            assert_eq!(result, Err(Failure::Cancelled));
        } else {
            assert_eq!(result, Err(Failure::NotCompleted));
            mock.next(PUBLIC_TOKEN);
            mock.next("/v1/models");
        }
        mock.next(DISCOVERY);
        assert_eq!(
            mock.next("/revoke").form()["token"],
            if cancelled {
                "mock-refresh"
            } else {
                "mock-next-refresh"
            }
        );
        assert!(mock.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn acceptance_rejects_broad_scopes_on_sign_in_and_rotation() {
    let (_, login) = fresh(None);
    let url = login.authorization_url();
    let scope = url.query_pairs().find(|(k, _)| k == "scope").unwrap().1;
    // Pin the documented request independently from the production constant.
    assert_eq!(
        scope,
        "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
    );
    let mut overbroad = initial();
    overbroad["scope"] = format!("{scope} repository.write").into();
    let mut mock = Mock::new(vec![reply(overbroad.clone())]).await;
    assert_eq!(finish(&mock, None).await.err(), Some(Error::MissingGrant));
    mock.next(PUBLIC_TOKEN);
    assert!(mock.requests.try_recv().is_err());

    let mut mock = Mock::new(vec![
        reply(initial()),
        reply(fixture()["jwks"].clone()),
        reply(overbroad),
    ])
    .await;
    let session = finish(&mock, None).await.unwrap();
    let outcome = Probe::new("fixture")
        .unwrap()
        .chatgpt(session, std::future::pending())
        .await;
    // Rotation consumed the old grant; the newly rejected one must never be used.
    assert_eq!(outcome, Err(Failure::RevocationUnconfirmed));
    mock.next(PUBLIC_TOKEN);
    mock.next(KEYS);
    mock.next(PUBLIC_TOKEN);
    assert!(mock.requests.try_recv().is_err());
}
