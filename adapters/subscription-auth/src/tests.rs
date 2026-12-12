//! No credentials or real services: all HTTP goes to an ephemeral loopback server.
//! fixtures.json contains a one-off synthetic RS256 signature + public key only.
//! The signing key was generated in memory, then discarded.
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddrV4,
    sync::{Arc, Mutex},
};

use axum::{
    body::Bytes,
    http::{HeaderMap, Method, Uri},
    response::{IntoResponse, Response},
    Router,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{oidc, Error, Wire};

pub(super) struct Request {
    pub method: Method,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Request {
    pub fn form(&self) -> HashMap<String, String> {
        assert_eq!(self.method, Method::POST);
        assert_eq!(
            self.headers["content-type"],
            "application/x-www-form-urlencoded"
        );
        assert!(!self.headers.contains_key("authorization"));
        url::form_urlencoded::parse(&self.body)
            .into_owned()
            .collect()
    }
}

pub(super) struct Mock {
    pub addr: SocketAddrV4,
    pub requests: mpsc::UnboundedReceiver<Request>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort()
    }
}

pub(super) fn reply(v: Value) -> Response {
    ([("content-type", "application/json")], v.to_string()).into_response()
}

impl Mock {
    pub async fn new(plan: Vec<Response>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let std::net::SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let responses = Arc::new(Mutex::new(VecDeque::from(plan)));
        let (tx, requests) = mpsc::unbounded_channel();
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let tx = tx.clone();
                let responses = responses.clone();
                async move {
                    tx.send(Request {
                        method,
                        path: uri.to_string(),
                        headers,
                        body,
                    })
                    .unwrap();
                    responses
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected extra request")
                }
            },
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            addr,
            requests,
            task,
        }
    }
    pub fn wire(&self) -> Wire {
        let mut wire = Wire::new().unwrap();
        wire.local = Some(self.addr);
        wire
    }
    pub fn next(&mut self, path: &str) -> Request {
        let request = self.requests.try_recv().unwrap();
        assert_eq!(request.path, path);
        request
    }
}

pub(super) fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures.json")).unwrap()
}

#[test]
fn verify_only_exact_signed_identity_and_fresh_claims() {
    let data = fixture();
    let jwt = data["id_token"].as_str().unwrap();
    let check = |token: &str, keys: Value, client: &str, nonce: &str, t: u64| {
        oidc::verify(
            token,
            serde_json::from_value(keys).unwrap(),
            client,
            nonce,
            t,
        )
    };
    let keys = || data["jwks"].clone();
    let now = crate::now().unwrap();
    let client = "oaiapp_test";
    let nonce = "fixture-nonce";
    let denied = Err(Error::InvalidIdentity);
    assert!(check(jwt, keys(), client, nonce, now).is_ok());
    assert_eq!(check(jwt, keys(), "other", nonce, now), denied);
    assert_eq!(check(jwt, keys(), client, "other", now), denied);
    assert_eq!(check(jwt, keys(), client, nonce, now - 100), denied);
    assert_eq!(check(jwt, keys(), client, nonce, now + 3600), denied);
    let signed = jwt.rsplit_once('.').unwrap().0;
    assert_eq!(
        check(&format!("{signed}.AAAA"), keys(), client, nonce, now),
        denied
    );
    let mut dup = keys();
    dup["keys"]
        .as_array_mut()
        .unwrap()
        .push(data["jwks"]["keys"][0].clone());
    assert_eq!(check(jwt, dup, client, nonce, now), denied);
    for (field, value) in [
        ("alg", "HS256"),
        ("use", "enc"),
        ("kty", "EC"),
        ("kid", "ignored"),
    ] {
        let mut invalid = keys();
        invalid["keys"][0][field] = value.into();
        assert_eq!(check(jwt, invalid, client, nonce, now), denied);
    }
}

#[tokio::test]
async fn redirect_or_excess_data_does_not_escape_auth_boundary() {
    use axum::http::StatusCode;
    let mut mock = Mock::new(vec![
        (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "/must-not-follow")],
            "do-not-echo",
        )
            .into_response(),
        "a".repeat(128 * 1024 + 1).into_response(),
        r#"{"error":"sensitive detail"}"#.into_response(),
    ])
    .await;
    let wire = mock.wire();
    for expected in [
        Error::Denied,
        Error::InvalidResponse,
        Error::InvalidResponse,
    ] {
        let call = wire.form(
            crate::Provider::Copilot.endpoint(),
            &[("client_id", "test")],
        );
        assert_eq!(
            crate::json::<crate::Tokens>(call).await.err(),
            Some(expected)
        );
        mock.next("/login/oauth/access_token");
    }
    assert!(mock.requests.try_recv().is_err());
}
