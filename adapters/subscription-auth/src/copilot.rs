//! GitHub App device grants for an explicitly configured first-party Copilot SDK client.
//! No token exchange through private endpoints; no CLI, keychain or environment discovery.
use std::time::Duration;

use serde::Deserialize;
use tokio::time::{sleep_until, timeout_at, Instant};
use zeroize::Zeroizing;

use crate::{client_id, json, now, valid_ascii, Error, Grant, Provider, Result, Tokens, Wire};

const DEVICE: &str = "https://github.com/login/device/code";
const VERIFY: &str = "https://github.com/login/device";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

#[derive(Deserialize)]
struct Device {
    verification_uri: String,
    user_code: String,
    device_code: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Poll {
    Pending { error: String },
    Success(Tokens),
}

pub struct Login {
    wire: Wire,
    client: String,
    code: Zeroizing<String>,
    display: String,
    interval: Duration,
    deadline: Instant,
}

impl Login {
    /// Use only your own GitHub App with device flow enabled and just the
    /// permissions needed for Copilot. No client secret or broad OAuth scopes.
    pub async fn start(github_app_client_id: &str) -> Result<Self> {
        Self::begin(Wire::new()?, github_app_client_id).await
    }

    async fn begin(wire: Wire, client: &str) -> Result<Self> {
        if !client_id(client) {
            return Err(Error::InvalidConfiguration);
        }
        let start = Instant::now();
        let d: Device = json(wire.form(
            DEVICE,
            &[("client_id", client), ("scope", "offline_access")],
        ))
        .await?;
        if d.verification_uri != VERIFY
            || !valid_ascii(&d.device_code)
            || d.user_code.len() != 9
            || !d.user_code.bytes().enumerate().all(|(i, c)| {
                if i == 4 {
                    c == b'-'
                } else {
                    c.is_ascii_uppercase() || c.is_ascii_digit()
                }
            })
            || !(1..=900).contains(&d.expires_in)
            || !(1..=d.expires_in).contains(&d.interval)
        {
            return Err(Error::InvalidResponse);
        }
        Ok(Self {
            wire,
            client: client.to_string(),
            code: Zeroizing::new(d.device_code),
            display: d.user_code,
            interval: Duration::from_secs(d.interval),
            deadline: start + Duration::from_secs(d.expires_in),
        })
    }

    /// Show only to the user who started this login. Never log the user code.
    pub fn verification(&self) -> (&'static str, &str) {
        (VERIFY, &self.display)
    }

    pub async fn finish(mut self) -> Result<Session> {
        loop {
            let at = Instant::now() + self.interval;
            if at >= self.deadline {
                return Err(Error::Expired);
            }
            sleep_until(at).await;
            if Instant::now() >= self.deadline {
                return Err(Error::Expired);
            }
            let started = now()?;
            let poll = json(self.wire.form(
                Provider::Copilot.endpoint(),
                &[
                    ("grant_type", DEVICE_GRANT),
                    ("client_id", &self.client),
                    ("device_code", &self.code),
                ],
            ));
            match timeout_at(self.deadline, poll)
                .await
                .map_err(|_| Error::Expired)??
            {
                Poll::Pending { error } if error == "authorization_pending" => {}
                Poll::Pending { error } if error == "slow_down" => {
                    self.interval += Duration::from_secs(5)
                }
                Poll::Pending { error } if error == "expired_token" => return Err(Error::Expired),
                Poll::Pending { .. } => return Err(Error::Denied),
                Poll::Success(tokens) => {
                    let grant = Grant::validate(Provider::Copilot, tokens, started)?;
                    return Ok(Session(crate::Session {
                        wire: self.wire,
                        client: self.client,
                        provider: Provider::Copilot,
                        grant: Some(grant),
                    }));
                }
            }
        }
    }
}

pub struct Session(crate::Session);

/// This short-lived borrow is only for the SDK's explicit user-token option.
/// Never send the credential to a generic proxy or put it in a URL or argv.
pub struct SdkCredential<'a> {
    pub github_token: &'a str,
    pub expires_in: u64,
}

impl Session {
    pub async fn credential(&mut self) -> Result<SdkCredential<'_>> {
        let grant = self.0.current().await?;
        let ttl = grant
            .expires
            .checked_sub(now()?)
            .filter(|t| *t > 0)
            .ok_or(Error::Expired)?;
        Ok(SdkCredential {
            github_token: grant.access.as_str(),
            expires_in: ttl,
        })
    }
}

#[cfg(test)]
#[path = "copilot_tests.rs"]
mod tests;

#[cfg(all(unix, feature = "copilot-sdk"))]
#[path = "runtime.rs"]
mod runtime;
#[cfg(all(unix, feature = "copilot-sdk"))]
pub use runtime::Runtime;
#[cfg(all(unix, feature = "copilot-sdk"))]
#[path = "sdk.rs"]
mod sdk;
#[cfg(all(unix, feature = "copilot-sdk"))]
pub(crate) use sdk::Runner;
