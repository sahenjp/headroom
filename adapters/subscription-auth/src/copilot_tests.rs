use super::*;
use crate::tests::{reply, Mock};
use serde_json::{json, Value};

const TOKEN: &str = "/login/oauth/access_token";
const CLIENT: &str = "synthetic-test-app";

fn device() -> Value {
    json!({"device_code":"not-a-real-code","user_code":"AB12-CD34","verification_uri":VERIFY,"expires_in":900,"interval":1})
}

fn grant() -> Value {
    json!({"access_token":"ghu_fixture","refresh_token":"ghr_fixture","token_type":"bearer","expires_in":30,"scope":""})
}

#[tokio::test]
async fn device_poll_slow_down_and_sdk_token_rotation() {
    let mut mock = Mock::new(vec![
        reply(device()),
        reply(json!({"error":"authorization_pending"})),
        reply(json!({"error":"slow_down"})),
        reply(grant()),
        reply(json!({"access_token":"ghu_next","refresh_token":"ghr_next",
            "token_type":"bearer","expires_in":28000,"scope":""})),
    ])
    .await;
    let login = Login::begin(mock.wire(), CLIENT).await.unwrap();
    let device = mock.next("/login/device/code").form();
    assert_eq!(device.len(), 2);
    assert_eq!(device["client_id"], CLIENT);
    assert_eq!(device["scope"], "offline_access");
    assert_eq!(login.verification(), (VERIFY, "AB12-CD34"));
    let start = Instant::now();
    let mut session = login.finish().await.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(8));
    for _ in 0..3 {
        let poll = mock.next(TOKEN).form();
        assert_eq!(poll.len(), 3);
        assert_eq!(poll["client_id"], CLIENT);
        assert_eq!(poll["device_code"], "not-a-real-code");
        assert_eq!(poll["grant_type"], DEVICE_GRANT);
    }
    let cred = session.credential().await.unwrap();
    assert_eq!(cred.github_token, "ghu_next");
    assert_eq!(cred.expires_in, 28000);
    let refresh = mock.next(TOKEN).form();
    assert_eq!(refresh.len(), 3);
    assert_eq!(refresh["grant_type"], "refresh_token");
    assert_eq!(refresh["client_id"], CLIENT);
    assert_eq!(refresh["refresh_token"], "ghr_fixture");
    assert_eq!(session.credential().await.unwrap().github_token, "ghu_next");
    assert!(mock.requests.try_recv().is_err());
}

#[tokio::test]
async fn device_auth_denied_expired_and_invalid_origins() {
    for (k, v) in [
        (
            "verification_uri",
            json!("https://example.invalid/login/device"),
        ),
        ("interval", json!(0)),
        ("expires_in", json!(9999)),
        ("user_code", json!("a\nbcd1234")),
    ] {
        let mut d = device();
        d[k] = v;
        let mock = Mock::new(vec![reply(d)]).await;
        assert_eq!(
            Login::begin(mock.wire(), CLIENT).await.err(),
            Some(Error::InvalidResponse)
        );
    }
    let mock = Mock::new(vec![
        reply(device()),
        reply(json!({"error":"access_denied"})),
    ])
    .await;
    let login = Login::begin(mock.wire(), CLIENT).await.unwrap();
    assert_eq!(login.finish().await.err(), Some(Error::Denied));
    let mut d = device();
    d["expires_in"] = 1.into();
    let mock = Mock::new(vec![reply(d)]).await;
    let login = Login::begin(mock.wire(), CLIENT).await.unwrap();
    assert_eq!(login.finish().await.err(), Some(Error::Expired));
}

#[test]
fn reject_over_scoped_and_non_user_grants() {
    for (key, value) in [
        ("scope", "repo"),
        ("access_token", "ghp_disabled"),
        ("access_token", "ghs_fixture"),
        ("refresh_token", "other"),
    ] {
        let mut tokens = grant();
        tokens[key] = value.into();
        let result = Grant::validate(
            Provider::Copilot,
            serde_json::from_value(tokens).unwrap(),
            now().unwrap(),
        );
        assert_eq!(result.err(), Some(Error::MissingGrant));
    }
}

#[tokio::test]
async fn never_forward_a_token_as_an_app_identifier() {
    let mut mock = Mock::new(vec![]).await;
    for not_an_app in [
        "ghu_example",
        "github_pat_example",
        "ghr_example",
        "sk-example",
    ] {
        assert_eq!(
            Login::begin(mock.wire(), not_an_app).await.err(),
            Some(Error::InvalidConfiguration)
        );
    }
    assert!(mock.requests.try_recv().is_err());
}
