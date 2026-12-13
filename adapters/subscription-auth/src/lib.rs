//! Explicit, in-memory authorization for the public ChatGPT OSS and Copilot SDK flows.
//! No credential discovery, implicit login, token printing, or generic proxy hooks.
#![forbid(unsafe_code)]

use std::time::Duration;
#[cfg(not(test))]
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{de::DeserializeOwned, Deserialize};
use zeroize::Zeroizing;

#[cfg(unix)]
pub mod acceptance;
pub mod chatgpt;
pub mod copilot;
mod oidc;
#[cfg(unix)]
pub mod proxy;

#[cfg(test)]
mod tests;

/// Deliberately excludes response text, URLs, client metadata and credentials.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Error {
    InvalidConfiguration,
    InvalidCallback,
    Denied,
    Expired,
    InvalidResponse,
    InvalidIdentity,
    MissingGrant,
    Transport,
    Reauthorize,
    InvalidRequest,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "subscription authorization: {self:?}")
    }
}
impl std::error::Error for Error {}
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
fn now() -> Result<u64> {
    Ok(1_760_000_000)
}

#[cfg(not(test))]
fn now() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| Error::InvalidConfiguration)
}

fn valid_ascii(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32768 && s.bytes().all(|b| b.is_ascii_graphic())
}

fn looks_like_credential(s: &str) -> bool {
    ["ghu_", "ghr_", "ghp_", "gho_", "ghs_", "github_pat_", "sk-"]
        .iter()
        .any(|prefix| s.starts_with(prefix))
}

fn client_id(s: &str) -> bool {
    (4..=128).contains(&s.len())
        && !looks_like_credential(s)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// The production client has no host, transport or CA override. Test code can only
// substitute the origin with an explicitly bound IPv4 loopback mock.
struct Wire {
    http: Client,
    #[cfg(test)]
    local: Option<std::net::SocketAddrV4>,
}

impl Wire {
    fn new() -> Result<Self> {
        let http = Client::builder()
            .https_only(!cfg!(test))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(90))
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            http,
            #[cfg(test)]
            local: None,
        })
    }

    fn url(&self, endpoint: &str) -> String {
        #[cfg(test)]
        {
            let addr = self.local.expect("real services disabled in tests");
            assert_eq!(*addr.ip(), std::net::Ipv4Addr::LOCALHOST);
            format!("http://{addr}{}", url::Url::parse(endpoint).unwrap().path())
        }
        #[cfg(not(test))]
        endpoint.to_owned()
    }

    fn form(&self, endpoint: &'static str, pairs: &[(&str, &str)]) -> RequestBuilder {
        self.http.post(self.url(endpoint)).form(pairs)
    }
}

async fn json<T: DeserializeOwned>(req: RequestBuilder) -> Result<T> {
    json_limited(req, 128 * 1024).await
}

async fn json_limited<T: DeserializeOwned>(req: RequestBuilder, limit: usize) -> Result<T> {
    let mut response = req
        .header("accept", "application/json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|_| Error::Transport)?;
    if response.status().is_server_error() {
        return Err(Error::Transport);
    }
    if response.status() != StatusCode::OK {
        return Err(Error::Denied);
    }
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
        if chunk.len() > limit - bytes.len() {
            return Err(Error::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)
}

// Typed decoding rejects duplicate fields. Never log raw token responses.
#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
    token_type: String,
    scope: String,
    id_token: Option<String>,
    #[serde(default)]
    earliest_refresh_at: Option<u64>,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum Provider {
    ChatGpt,
    Copilot,
}

impl Provider {
    fn endpoint(self) -> &'static str {
        match self {
            Self::ChatGpt => "https://auth.openai.com/api/accounts/oauth/token",
            Self::Copilot => "https://github.com/login/oauth/access_token",
        }
    }
}

struct Grant {
    access: Zeroizing<String>,
    refresh: Zeroizing<String>,
    expires: u64,
    refresh_after: u64,
}

impl Grant {
    #[cfg(unix)]
    fn reflected_text(&self, s: &str) -> bool {
        s.contains(self.access.as_str()) || s.contains(self.refresh.as_str())
    }

    #[cfg(unix)]
    fn reflected(&self, value: &serde_json::Value) -> bool {
        use serde_json::Value;
        match value {
            Value::String(text) => self.reflected_text(text),
            Value::Object(map) => map
                .iter()
                .any(|(k, v)| self.reflected_text(k) || self.reflected(v)),
            Value::Array(items) => items.iter().any(|v| self.reflected(v)),
            _ => false,
        }
    }

    fn validate(provider: Provider, tokens: Tokens, started: u64) -> Result<Self> {
        let access = Zeroizing::new(tokens.access_token);
        let refresh = Zeroizing::new(tokens.refresh_token);
        if tokens.error.is_some()
            || !valid_ascii(&access)
            || !valid_ascii(&refresh)
            || !tokens.token_type.eq_ignore_ascii_case("bearer")
            || access == refresh
            || !(1..=86400).contains(&tokens.expires_in)
        {
            return Err(Error::InvalidResponse);
        }
        match provider {
            Provider::ChatGpt => {
                let scopes: Vec<_> = tokens.scope.split_ascii_whitespace().collect();
                if ![
                    "openid",
                    "offline_access",
                    "resource.invoke",
                    "chatgpt.tokens.use.direct",
                ]
                .iter()
                .all(|s| scopes.contains(s))
                    || scopes
                        .iter()
                        .any(|s| !chatgpt::SCOPES.split_ascii_whitespace().any(|v| v == *s))
                {
                    return Err(Error::MissingGrant);
                }
            }
            Provider::Copilot => {
                // Only expiring GitHub App user grants. The dedicated App, not
                // caller-controlled scopes, determines its Copilot permission.
                if !access.starts_with("ghu_")
                    || !refresh.starts_with("ghr_")
                    || !tokens.scope.is_empty()
                {
                    return Err(Error::MissingGrant);
                }
            }
        }
        let expires = started
            .checked_add(tokens.expires_in)
            .ok_or(Error::InvalidResponse)?;
        let refresh_after = tokens.earliest_refresh_at.unwrap_or(0);
        if refresh_after > expires {
            return Err(Error::InvalidResponse);
        }
        Ok(Self {
            access,
            refresh,
            expires,
            refresh_after,
        })
    }
}

// A grant cannot be cloned or serialized. Exclusive access is required for a
// refresh, and the rotating token is consumed before I/O (including cancellation).
struct Session {
    wire: Wire,
    provider: Provider,
    client: String,
    grant: Option<Grant>,
}

impl Session {
    async fn current(&mut self) -> Result<&Grant> {
        let t = now()?;
        let g = self.grant.as_ref().ok_or(Error::Reauthorize)?;
        if t.saturating_add(60) >= g.expires && t >= g.refresh_after {
            let old = self.grant.take().ok_or(Error::Reauthorize)?;
            let mut form = vec![
                ("grant_type", "refresh_token"),
                ("client_id", self.client.as_str()),
                ("refresh_token", old.refresh.as_str()),
            ];
            if matches!(self.provider, Provider::ChatGpt) {
                form.push(("resource", chatgpt::RESOURCE));
            }
            let tokens: Tokens = json(self.wire.form(self.provider.endpoint(), &form)).await?;
            let new = Grant::validate(self.provider, tokens, t)?;
            if new.refresh == old.refresh || new.access == old.access {
                return Err(Error::Reauthorize);
            }
            self.grant = Some(new);
        }
        let checked = now()?;
        self.grant
            .as_ref()
            .filter(|g| g.expires > checked)
            .ok_or(Error::Expired)
    }
}

fn valid_prompt(model: &str, input: &str) -> bool {
    valid_ascii(model)
        && !looks_like_credential(model)
        && model.len() <= 128
        && !model.starts_with('-')
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        && !input.trim().is_empty()
        && input.len() <= 1024 * 1024
}
