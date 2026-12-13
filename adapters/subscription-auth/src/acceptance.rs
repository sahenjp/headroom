//! One explicit, fixed-input acceptance attempt. No retry, no model fallback,
//! no reusable session and no provider output in the result.
use std::future::Future;

use zeroize::Zeroizing;

use crate::{chatgpt, Error, Result};

pub const PROMPT: &str = "Reply with exactly HEADROOM_OK and nothing else.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    Cancelled,
    NotCompleted,
    UnexpectedReply,
    RevocationUnconfirmed,
}

pub struct Probe<'a>(&'a str);

impl<'a> Probe<'a> {
    /// Validates configuration only. No authentication or inference here.
    pub fn new(model: &'a str) -> Result<Self> {
        if !crate::valid_prompt(model, PROMPT)
            || model.contains("://")
            || model.eq_ignore_ascii_case("auto")
            || matches!(model, "MODEL" | "MODEL_SLUG" | "MODEL_ID")
        {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self(model))
    }

    #[cfg(feature = "copilot-sdk")]
    pub fn validate_app(client_id: &str) -> Result<()> {
        if !crate::client_id(client_id) || client_id == "APP_CLIENT_ID" {
            return Err(Error::InvalidConfiguration);
        }
        Ok(())
    }

    pub(crate) async fn one(
        self,
        stop: impl Future<Output = ()>,
        send: impl AsyncFnOnce(&str, &str) -> Result<String>,
    ) -> std::result::Result<(), Failure> {
        let reply = tokio::select! {
            biased;
            _ = stop => return Err(Failure::Cancelled),
            response = send(self.0, PROMPT) => response.map_err(|_| Failure::NotCompleted)?,
        };
        if Zeroizing::new(reply).as_str() != "HEADROOM_OK" {
            return Err(Failure::UnexpectedReply);
        }
        Ok(())
    }

    /// May consume plan usage. Always attempt revocation, even on cancellation.
    /// A correct answer with unconfirmed revocation is NOT a successful check.
    pub async fn chatgpt(
        self,
        mut session: chatgpt::Session,
        stop: impl Future<Output = ()>,
    ) -> std::result::Result<(), Failure> {
        let outcome = self
            .one(stop, async |model, text| session.prompt(model, text).await)
            .await;
        session
            .sign_out()
            .await
            .map_err(|_| Failure::RevocationUnconfirmed)?;
        outcome
    }

    /// May consume plan usage. Drops the in-memory GitHub grant; disconnect
    /// the GitHub App in Settings if remote revocation is needed.
    #[cfg(feature = "copilot-sdk")]
    pub async fn copilot(
        self,
        session: crate::copilot::Session,
        runtime: crate::copilot::Runtime,
        stop: impl Future<Output = ()>,
    ) -> std::result::Result<(), Failure> {
        self.one(stop, async move |model, text| {
            session.prompt(runtime, model, text).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixed_request_is_single_use_and_never_echoes_an_unexpected_reply() {
        for (reply, expected) in [
            ("HEADROOM_OK", Ok(())),
            ("HEADROOM_OK\n", Err(Failure::UnexpectedReply)),
            ("private response", Err(Failure::UnexpectedReply)),
        ] {
            let mut calls = 0;
            let result = Probe::new("fixture")
                .unwrap()
                .one(std::future::pending(), async |model, input| {
                    calls += 1;
                    assert_eq!(model, "fixture");
                    assert_eq!(input, "Reply with exactly HEADROOM_OK and nothing else.");
                    Ok(reply.into())
                })
                .await;
            assert_eq!(calls, 1);
            assert_eq!(result, expected);
            assert!(!format!("{result:?}").contains("private"));
        }
    }
}
