use super::*;
use crate::tests::{fixture, reply, Mock};
use axum::{http::Method, response::IntoResponse};
use serde_json::json;

const HOST: &str = "urn:uuid:8f31bba3-7bb6-431d-948a-daa2356d9a17";
const PUBLIC_TOKEN: &str = "/api/accounts/oauth/token";
const KEYS: &str = "/.well-known/jwks.json";
const SSE: &str = "data: {\"type\":\"response.completed\"}\n\n";

fn fresh(reg: Option<Registration>) -> (TcpListener, Login) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let login = Login::start(&listener, HOST, reg).unwrap();
    (listener, login)
}

fn callback(login: &Login) -> String {
    format!(
        "{}?state={}&code=fixture%2Bcode&client_id=oaiapp_test",
        login.callback, login.state
    )
}

fn initial() -> Value {
    json!({"access_token":"mock-first","refresh_token":"mock-refresh","id_token":fixture()["id_token"],
        "token_type":"Bearer","expires_in":30,"scope":SCOPES})
}
fn refreshed() -> Value {
    json!({"access_token":"mock-next","refresh_token":"mock-next-refresh",
        "token_type":"Bearer","expires_in":3600,"scope":SCOPES})
}
fn body() -> Value {
    json!({"model":"fixture","input":"test","store":false,"stream":true})
}

async fn finish(mock: &Mock, reg: Option<Registration>) -> Result<Session> {
    let (_listener, mut login) = fresh(reg);
    login.wire = mock.wire();
    login.nonce = "fixture-nonce".into();
    let uri = callback(&login);
    login.finish(&uri).await
}

#[test]
fn authorization_request_uses_bound_loopback_and_fresh_pkce_state_nonce() {
    let (listener, login) = fresh(None);
    let url = login.authorization_url();
    assert_eq!(url.as_str().split('?').next(), Some(AUTHORIZE));
    let q: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(q["client_id"], DYNAMIC);
    assert_eq!(q["agent_name_hint"], "Headroom");
    assert_eq!(q["ext_agent_host_id"], HOST);
    assert_eq!(q["resource"], RESOURCE);
    assert_eq!(q["scope"], SCOPES);
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["code_challenge"], oidc::digest(login.verifier.as_bytes()));
    assert_eq!(
        q["redirect_uri"],
        format!("http://{}/auth/callback", listener.local_addr().unwrap())
    );
    assert!(!url.as_str().contains(login.verifier.as_str()));
    assert_ne!(login.state, login.nonce);
    let (_, second) = fresh(None);
    assert_ne!(login.state, second.state);
    assert_ne!(login.nonce, second.nonce);
    assert_ne!(login.verifier, second.verifier);
    assert!(Login::start(&listener, "not-a-stable-host", None).is_err());
}

#[test]
fn rejected_callbacks_do_not_exchange_codes() {
    let (_listener, mut login) = fresh(None);
    let good = callback(&login);
    for bad in [
        good.replace(&login.state, "wrong"),
        good.replace("127.0.0.1", "localhost"),
        good.replace("/auth/callback", "/callback"),
        good.replace("&client_id=oaiapp_test", ""),
        good.replace("oaiapp_test", DYNAMIC),
        format!("{good}&client_id=oaiapp_test"),
        format!("{good}&code=second"),
        format!("{good}&%73tate=second"),
        format!("{good}&iss=https://example.invalid"),
        format!("{good}#fragment"),
    ] {
        assert_eq!(
            login.validate_callback(&bad).err(),
            Some(Error::InvalidCallback)
        );
    }
    assert_eq!(
        login
            .validate_callback(&format!("{good}&error=access_denied"))
            .err(),
        Some(Error::Denied)
    );
    login.deadline = Instant::now();
    assert_eq!(login.validate_callback(&good).err(), Some(Error::Expired));
}

#[tokio::test]
async fn mock_callback_signed_identity_rotating_refresh_and_sse() {
    let mut mock = Mock::new(vec![
        reply(initial()),
        reply(fixture()["jwks"].clone()),
        reply(refreshed()),
        reply(json!({"models":[{"slug":"fixture"}]})),
        ([("content-type", "text/event-stream; charset=utf-8")], SSE).into_response(),
    ])
    .await;
    let (_listener, mut login) = fresh(None);
    login.wire = mock.wire();
    login.nonce = "fixture-nonce".into();
    let callback_url = callback(&login);
    let verifier = login.verifier.to_string();
    let local_uri = login.callback.clone();
    let mut session = login.finish(&callback_url).await.unwrap();
    let exchange = mock.next(PUBLIC_TOKEN).form();
    assert_eq!(exchange.len(), 6);
    assert_eq!(exchange["grant_type"], "authorization_code");
    assert_eq!(exchange["code_verifier"], verifier);
    assert_eq!(exchange["code"], "fixture+code");
    assert_eq!(exchange["redirect_uri"], local_uri);
    assert_eq!(exchange["client_id"], "oaiapp_test");
    assert_eq!(exchange["resource"], RESOURCE);
    assert_eq!(mock.next(KEYS).method, Method::GET);
    for (key, value) in [("store", true), ("stream", false)] {
        let mut invalid = body();
        invalid[key] = value.into();
        assert_eq!(
            session.responses(&invalid).await.err(),
            Some(Error::InvalidRequest)
        );
    }
    assert!(mock.requests.try_recv().is_err());
    assert_eq!(
        session.models().await.unwrap()["models"][0]["slug"],
        "fixture"
    );
    let exchange = mock.next(PUBLIC_TOKEN).form();
    assert_eq!(exchange.len(), 4);
    assert_eq!(exchange["client_id"], "oaiapp_test");
    assert_eq!(exchange["grant_type"], "refresh_token");
    assert_eq!(exchange["refresh_token"], "mock-refresh");
    assert_eq!(exchange["resource"], RESOURCE);
    assert_eq!(
        mock.next("/v1/models").headers["authorization"],
        "Bearer mock-next"
    );
    assert_eq!(
        session
            .responses(&body())
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        SSE
    );
    let posted = mock.next("/v1/responses");
    assert_eq!(posted.headers["authorization"], "Bearer mock-next");
    assert_eq!(
        serde_json::from_slice::<Value>(&posted.body).unwrap(),
        body()
    );
    assert!(mock.requests.try_recv().is_err());
    let reg = session.registration();
    let (_listener, login) = fresh(Some(reg));
    assert!(!login
        .authorization_url()
        .as_str()
        .contains("agent_name_hint"));
    let ok = callback(&login);
    assert!(login
        .validate_callback(&ok.replace("&client_id=oaiapp_test", ""))
        .is_ok());
    assert_eq!(
        login
            .validate_callback(&ok.replace("oaiapp_test", "other"))
            .err(),
        Some(Error::InvalidCallback)
    );
}

#[tokio::test]
async fn deny_incomplete_grants_and_mismatched_registration() {
    let mut denied = initial();
    denied["scope"] = "openid email profile".into();
    let mut mock = Mock::new(vec![reply(denied)]).await;
    assert_eq!(finish(&mock, None).await.err(), Some(Error::MissingGrant));
    mock.next(PUBLIC_TOKEN);
    assert!(mock.requests.try_recv().is_err());
    let mock = Mock::new(vec![reply(initial()), reply(fixture()["jwks"].clone())]).await;
    let other = Registration {
        client: "oaiapp_test".to_owned(),
        subject_binding: "x".repeat(43),
    };
    assert_eq!(
        finish(&mock, Some(other)).await.err(),
        Some(Error::InvalidIdentity)
    );
}

#[tokio::test]
async fn no_reusing_a_rotating_secret_after_refresh_error() {
    let mut mock = Mock::new(vec![
        reply(initial()),
        reply(fixture()["jwks"].clone()),
        reply(json!({"error":"invalid_grant"})),
    ])
    .await;
    let mut session = finish(&mock, None).await.unwrap();
    assert!(session.models().await.is_err());
    assert_eq!(session.models().await.err(), Some(Error::Reauthorize));
    mock.next(PUBLIC_TOKEN);
    mock.next(KEYS);
    mock.next(PUBLIC_TOKEN);
    assert!(mock.requests.try_recv().is_err());
}

#[tokio::test]
async fn sign_out_is_bound_to_issuer_and_uses_only_refresh_token() {
    const DISCOVERY: &str = "/.well-known/openid-configuration";
    for endpoint in [
        "https://auth.openai.com.fake.invalid/revoke",
        "https://auth.openai.com@fake.invalid/revoke",
        "http://auth.openai.com/revoke",
        "https://auth.openai.com/revoke",
    ] {
        let mut mock = Mock::new(vec![
            reply(initial()),
            reply(fixture()["jwks"].clone()),
            reply(json!({"issuer":oidc::ISSUER,"revocation_endpoint":endpoint})),
            ().into_response(),
        ])
        .await;
        let result = finish(&mock, None).await.unwrap().sign_out().await;
        mock.next(PUBLIC_TOKEN);
        mock.next(KEYS);
        let discovery = mock.next(DISCOVERY);
        assert!(!discovery.headers.contains_key("authorization"));
        if endpoint == "https://auth.openai.com/revoke" {
            assert_eq!(result, Ok(()));
            let call = mock.next("/revoke").form();
            assert_eq!(call.len(), 3);
            assert_eq!(call["token"], "mock-refresh");
            assert_eq!(call["token_type_hint"], "refresh_token");
            assert_eq!(call["client_id"], "oaiapp_test");
        } else {
            assert_eq!(result, Err(Error::InvalidResponse))
        }
        assert!(mock.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn browser_to_public_response_and_revocation() {
    use tokio::sync::oneshot;
    let mut token = initial();
    token["expires_in"] = 3600.into();
    let final_event = json!({
        "type":"response.completed",
        "response":{"status":"completed","output":[
            {"role":"assistant","type":"message","content":[{"type":"output_text","text":"fixture answer"}]}
        ]}
    });
    let mut mock = Mock::new(vec![
        reply(token),
        reply(fixture()["jwks"].clone()),
        reply(json!({"models":[
            {"slug":"restricted","display_name":"Other","visibility":"hidden"},
            {"slug":"fixture","display_name":"Fixture","visibility":"list"}
        ]})),
        (
            [("content-type", "text/event-stream")],
            format!("data: {final_event}\n\n"),
        )
            .into_response(),
        reply(
            json!({"issuer":oidc::ISSUER,"revocation_endpoint":"https://auth.openai.com/revoke"}),
        ),
        ().into_response(),
    ])
    .await;
    let (listener, mut login) = fresh(None);
    login.wire = mock.wire();
    login.nonce = "fixture-nonce".into();
    let (tx, rx) = oneshot::channel::<String>();
    let browser = async {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let start = rx.await.unwrap();
        assert!(start.starts_with("http://127.0.0.1:"));
        assert!(!start.contains("client_id"));
        assert_eq!(
            http.get(&start)
                .header("host", "other.invalid")
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        let redirect = http.get(&start).send().await.unwrap();
        assert_eq!(redirect.status(), 302);
        assert_eq!(redirect.headers()["cache-control"], "no-store");
        let url = Url::parse(redirect.headers()["location"].to_str().unwrap()).unwrap();
        assert_eq!(url.origin().ascii_serialization(), oidc::ISSUER);
        let q: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(http.get(&start).send().await.unwrap().status(), 400);
        let callback = format!(
            "{}?state={}&code=fake-browser-code&client_id=oaiapp_test",
            q["redirect_uri"], q["state"]
        );
        let invalid = callback.replace(q["state"].as_ref(), "wrong-state");
        assert_eq!(http.get(invalid).send().await.unwrap().status(), 400);
        let page = http.get(callback).send().await.unwrap();
        assert_eq!(page.status(), 200);
        assert_eq!(page.headers()["referrer-policy"], "no-referrer");
        assert!(!page.text().await.unwrap().contains("fake-browser-code"));
        q["code_challenge"].to_string()
    };
    let (session, challenge) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            login.continue_in_browser(listener, |url| {
                tx.send(url.to_owned()).unwrap();
                Ok(())
            }),
            browser
        )
    })
    .await
    .unwrap();
    let mut session = session.unwrap();
    let exchange = mock.next(PUBLIC_TOKEN).form();
    assert_eq!(exchange["code"], "fake-browser-code");
    assert_eq!(
        oidc::digest(exchange["code_verifier"].as_bytes()),
        challenge
    );
    mock.next(KEYS);
    let answer = session.prompt("fixture", "short input").await.unwrap();
    assert_eq!(answer, "fixture answer");
    assert_eq!(
        mock.next("/v1/models").headers["authorization"],
        "Bearer mock-first"
    );
    let post = mock.next("/v1/responses");
    assert_eq!(post.headers["authorization"], "Bearer mock-first");
    assert_eq!(
        serde_json::from_slice::<Value>(&post.body).unwrap(),
        json!({"model":"fixture","input":[{"role":"user","content":"short input"}],"stream":true,"store":false})
    );
    session.sign_out().await.unwrap();
    mock.next("/.well-known/openid-configuration");
    assert_eq!(mock.next("/revoke").form()["token"], "mock-refresh");
    assert!(mock.requests.try_recv().is_err());
}

#[tokio::test]
async fn hidden_model_never_invoked_and_eof_is_not_success() {
    let mut token = initial();
    token["expires_in"] = 3600.into();
    let mut mock = Mock::new(vec![
        reply(token),
        reply(fixture()["jwks"].clone()),
        reply(json!({"models":[{"slug":"hidden","visibility":"hide"}]})),
        reply(json!({"models":[{"slug":"fx","display_name":"Fixture","visibility":"list"}]})),
        (
            [("content-type", "text/event-stream")],
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"unfinished\"}\n\n",
        )
            .into_response(),
    ])
    .await;
    let mut session = finish(&mock, None).await.unwrap();
    mock.next(PUBLIC_TOKEN);
    mock.next(KEYS);
    assert_eq!(
        session.prompt("hidden", "text").await,
        Err(Error::InvalidRequest)
    );
    mock.next("/v1/models");
    assert!(mock.requests.try_recv().is_err());
    assert_eq!(
        session.prompt("fx", "text").await,
        Err(Error::InvalidResponse)
    );
    mock.next("/v1/models");
    mock.next("/v1/responses");
    assert!(mock.requests.try_recv().is_err());
}

#[tokio::test]
async fn browser_link_only_uses_original_listener() {
    let (_first, login) = fresh(None);
    let (other, _) = fresh(None);
    let result = login
        .continue_in_browser(other, |_| panic!("must not display a link"))
        .await;
    assert!(matches!(result, Err(Error::InvalidConfiguration)));
}
