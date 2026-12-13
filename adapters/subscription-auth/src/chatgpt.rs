//! ChatGPT plan access for an operator's open-source app, **not** Codex's private protocol.
use std::{
    collections::HashMap,
    net::{Ipv4Addr, TcpListener},
    time::{Duration, Instant},
};

use reqwest::Response;
use serde_json::Value;
use subtle::ConstantTimeEq;
use url::Url;
use zeroize::Zeroizing;

use crate::{
    client_id, json, now, oidc, valid_ascii, Error, Grant, Provider, Result, Tokens, Wire,
};

const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const RESPONSES: &str = "https://api.openai.com/v1/responses";
const MODELS: &str = "https://api.openai.com/v1/models";
const DYNAMIC: &str = "dynamic_agent_client";
pub(super) const RESOURCE: &str = "https://api.openai.com/v1";
pub(super) const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

/// Save one mapping per account/workspace in the embedding application's protected
/// storage; never accept this from the callback or an inbound proxy request.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    client: String,
    subject_binding: String,
}

impl Registration {
    /// Displayable, stable account/workspace discriminator without the email,
    /// subject, issued client ID, access token or installation UUID.
    pub fn label(&self) -> String {
        format!(
            "ChatGPT profile {}",
            &oidc::digest(self.client.as_bytes())[..12]
        )
    }
}

pub struct Login {
    wire: Wire,
    registration: Option<Registration>,
    host_id: String,
    callback: String,
    verifier: Zeroizing<String>,
    nonce: String,
    state: String,
    deadline: Instant,
}

fn valid_host_id(id: &str) -> bool {
    let Some(uuid) = id.strip_prefix("urn:uuid:") else {
        return false;
    };
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
        && uuid.as_bytes()[14] == b'4'
        && matches!(
            uuid.as_bytes()[19].to_ascii_lowercase(),
            b'8' | b'9' | b'a' | b'b'
        )
}

impl Login {
    /// Supply the installation's stable UUID URN and a listener already bound to
    /// 127.0.0.1. Keep that listener open and serve only GET /auth/callback.
    pub fn start(
        listener: &TcpListener,
        host_id: &str,
        registration: Option<Registration>,
    ) -> Result<Self> {
        let addr = listener
            .local_addr()
            .map_err(|_| Error::InvalidConfiguration)?;
        if addr.ip() != Ipv4Addr::LOCALHOST
            || !valid_host_id(host_id)
            || registration.as_ref().is_some_and(|r| {
                !client_id(&r.client) || r.client == DYNAMIC || r.subject_binding.len() != 43
            })
        {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self {
            wire: Wire::new()?,
            registration,
            host_id: host_id.to_owned(),
            callback: format!("http://{addr}/auth/callback"),
            verifier: Zeroizing::new(oidc::random()?),
            nonce: oidc::random()?,
            state: oidc::random()?,
            deadline: Instant::now() + Duration::from_secs(300),
        })
    }

    /// Open in the system browser only upon the operator's explicit request.
    /// Do not print authorization URLs to logs.
    pub fn authorization_url(&self) -> Url {
        let mut url = Url::parse(AUTHORIZE).expect("constant URL");
        let mut q = url.query_pairs_mut();
        if let Some(saved) = &self.registration {
            q.append_pair("client_id", &saved.client);
        } else {
            q.append_pair("client_id", DYNAMIC)
                .append_pair("agent_name_hint", "Headroom");
        }
        q.append_pair("ext_agent_host_id", &self.host_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &self.callback)
            .append_pair("scope", SCOPES)
            .append_pair("resource", RESOURCE)
            .append_pair("state", &self.state)
            .append_pair("nonce", &self.nonce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &oidc::digest(self.verifier.as_bytes()));
        drop(q);
        url
    }

    fn validate_callback(&self, callback_url: &str) -> Result<(String, Zeroizing<String>)> {
        if Instant::now() >= self.deadline {
            return Err(Error::Expired);
        }
        let (base, query) = callback_url.split_once('?').ok_or(Error::InvalidCallback)?;
        if base != self.callback || query.len() > 8192 || query.contains('#') {
            return Err(Error::InvalidCallback);
        }
        let mut fields = HashMap::new();
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            if fields.insert(k, v).is_some() {
                return Err(Error::InvalidCallback);
            }
        }
        let state = fields.get("state").ok_or(Error::InvalidCallback)?;
        if !bool::from(state.as_bytes().ct_eq(self.state.as_bytes()))
            || fields.get("iss").is_some_and(|i| i != oidc::ISSUER)
        {
            return Err(Error::InvalidCallback);
        }
        if fields.contains_key("error") {
            return Err(Error::Denied);
        }
        let issued = fields.remove("client_id");
        let issued = issued.as_deref();
        let client = match &self.registration {
            Some(r) if issued.is_none_or(|c| c == r.client) => r.client.as_str(),
            None => issued
                .filter(|c| client_id(c) && *c != DYNAMIC)
                .ok_or(Error::InvalidCallback)?,
            _ => return Err(Error::InvalidCallback),
        };
        let code = fields
            .remove("code")
            .filter(|v| valid_ascii(v))
            .ok_or(Error::InvalidCallback)?;
        Ok((client.to_owned(), Zeroizing::new(code.into_owned())))
    }

    /// Supply the exact callback URL received on the same listener. The attempt
    /// is consumed whether accepted or rejected, so codes cannot be replayed.
    pub async fn finish(self, callback_url: &str) -> Result<Session> {
        let (client, code) = self.validate_callback(callback_url)?;
        let started = now()?;
        let mut tokens: Tokens = json(self.wire.form(
            Provider::ChatGpt.endpoint(),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client),
                ("code", &code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.callback),
                ("resource", RESOURCE),
            ],
        ))
        .await?;
        let id = Zeroizing::new(tokens.id_token.take().ok_or(Error::InvalidIdentity)?);
        let grant = Grant::validate(Provider::ChatGpt, tokens, started)?;
        let jwks = json(self.wire.http.get(self.wire.url(oidc::JWKS))).await?;
        let binding = oidc::verify(&id, jwks, &client, &self.nonce, now()?)?;
        if self
            .registration
            .is_some_and(|r| r.subject_binding != binding)
        {
            return Err(Error::InvalidIdentity);
        }
        Ok(Session {
            registration: Registration {
                client: client.clone(),
                subject_binding: binding,
            },
            inner: crate::Session {
                wire: self.wire,
                provider: Provider::ChatGpt,
                client,
                grant: Some(grant),
            },
        })
    }
}

/// Non-clonable, process-local session. No raw access-token accessor.
pub struct Session {
    inner: crate::Session,
    registration: Registration,
}

impl Session {
    pub fn registration(&self) -> Registration {
        self.registration.clone()
    }

    /// Discard all tokens and attempt to revoke the renewable session.
    /// On error, report that remote revocation was not confirmed and refer
    /// the user to ChatGPT Settings. This call always consumes the session.
    pub async fn sign_out(mut self) -> Result<()> {
        #[derive(serde::Deserialize)]
        struct Discovery {
            issuer: String,
            revocation_endpoint: String,
        }
        const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
        let wire = &self.inner.wire;
        let grant = self.inner.grant.take().ok_or(Error::Reauthorize)?;
        for attempt in 0..2 {
            if attempt != 0 {
                tokio::time::sleep(Duration::from_secs(1)).await
            }
            let discovery: Discovery = match json(wire.http.get(wire.url(DISCOVERY))).await {
                Ok(v) => v,
                Err(Error::Transport) => continue,
                Err(error) => return Err(error),
            };
            // Only trust the issuer's own HTTPS origin. Never follow redirects
            // or send the grant to a URL supplied by a token or caller.
            let endpoint =
                Url::parse(&discovery.revocation_endpoint).map_err(|_| Error::InvalidResponse)?;
            if discovery.issuer != oidc::ISSUER
                || endpoint.origin().ascii_serialization() != oidc::ISSUER
                || !endpoint.username().is_empty()
                || endpoint.password().is_some()
                || endpoint.query().is_some()
                || endpoint.fragment().is_some()
                || endpoint.path() == "/"
            {
                return Err(Error::InvalidResponse);
            }
            let response = wire
                .http
                .post(wire.url(endpoint.as_str()))
                .form(&[
                    ("client_id", self.inner.client.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("token", grant.refresh.as_str()),
                ])
                .timeout(Duration::from_secs(20))
                .send()
                .await;
            match response {
                Ok(r) if r.status() == reqwest::StatusCode::OK => return Ok(()),
                Ok(r) if !r.status().is_server_error() => return Err(Error::Denied),
                _ => continue,
            }
        }
        Err(Error::Transport)
    }

    /// Use this account's model catalog; no inherited model or fallback credentials.
    pub async fn models(&mut self) -> Result<Value> {
        let req = self.inner.wire.http.get(self.inner.wire.url(MODELS));
        let grant = self.inner.current().await?;
        crate::json_limited(req.bearer_auth(grant.access.as_str()), 4 * 1024 * 1024).await
    }

    /// Exactly one public Responses request. This can consume plan usage.
    /// The embedding client must consume the SSE stream through response.completed.
    pub async fn responses(&mut self, body: &Value) -> Result<Response> {
        if body["store"] != false
            || body["stream"] != true
            || !body["model"].as_str().is_some_and(valid_ascii)
            || body["input"].is_null()
        {
            return Err(Error::InvalidRequest);
        }
        let req = self
            .inner
            .wire
            .http
            .post(self.inner.wire.url(RESPONSES))
            .json(body);
        let grant = self.inner.current().await?;
        let result = req
            .bearer_auth(grant.access.as_str())
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        if result.status() != reqwest::StatusCode::OK {
            return Err(Error::Denied);
        }
        let content_type = result
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.split(';').next())
            .unwrap_or("");
        if !content_type
            .trim()
            .eq_ignore_ascii_case("text/event-stream")
        {
            return Err(Error::InvalidResponse);
        }
        Ok(result)
    }
}

#[cfg(test)]
#[path = "chatgpt_tests.rs"]
mod tests;

#[path = "browser.rs"]
mod browser;
#[path = "responses.rs"]
mod responses;
pub use responses::Model;
