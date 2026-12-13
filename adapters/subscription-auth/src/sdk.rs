//! Official session token provider over private stdio; not a generic HTTP proxy.
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use copilot_sdk::{
    Client, ClientMode, CreateSessionOptions, GitHubToken, GitHubTokenProviderArgs,
    GitHubTokenProviderResult, GitHubTokenRequestReason, InfiniteSessionConfig, MessageOptions,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Mutex,
    time::timeout,
};

use super::{Runtime, Session};
use crate::{oidc, Error, Result};

#[path = "sdk_live.rs"]
mod live;

impl Session {
    /// Run one inference with the caller-supplied verified runtime.
    /// The session is consumed by this one-shot method. No credential is
    /// placed in a command line, environment variable, profile, or HTTP proxy.
    pub async fn prompt(self, runtime: Runtime, model: &str, input: &str) -> Result<String> {
        Runner::new(self, runtime).turn(model, input).await
    }
}

// Only an explicitly bounded proxy plan can reuse a grant across turns.
// The SDK callback gets a weak reference, never the renewable credential.
pub(crate) struct Runner {
    session: Arc<Mutex<Session>>,
    runtime: Runtime,
}

impl Runner {
    pub(crate) fn new(session: Session, runtime: Runtime) -> Self {
        Self {
            session: Arc::new(Mutex::new(session)),
            runtime,
        }
    }

    pub(crate) async fn turn(&mut self, model: &str, input: &str) -> Result<String> {
        if !crate::valid_prompt(model, input) {
            return Err(Error::InvalidRequest);
        }
        let work =
            tempfile::tempdir_in(self.runtime.dir()).map_err(|_| Error::InvalidConfiguration)?;
        let mut process = self
            .runtime
            .command(work.path())
            .spawn()
            .map_err(|_| Error::InvalidConfiguration)?;
        let reader = process.stdout.take().ok_or(Error::Transport)?;
        let writer = process.stdin.take().ok_or(Error::Transport)?;
        let answer = timeout(
            Duration::from_secs(180),
            Self::invoke(&self.session, reader, writer, work.path(), model, input),
        )
        .await
        .unwrap_or(Err(Error::Transport));
        if !matches!(
            timeout(Duration::from_secs(2), process.wait()).await,
            Ok(Ok(_))
        ) {
            let _ = process.kill().await;
        }
        answer
    }

    async fn invoke(
        active: &Arc<Mutex<Session>>,
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        cwd: &Path,
        model: &str,
        input: &str,
    ) -> Result<String> {
        let client = Client::from_streams(ClientMode::Empty, reader, writer, cwd.to_owned())
            .map_err(|_| Error::Transport)?;
        let session = Self::open(active, &client, cwd, model, false).await?;
        let outcome = async {
            let event = session
                .send_and_wait(
                    MessageOptions::new(input).with_wait_timeout(Duration::from_secs(120)),
                )
                .await
                .map_err(|_| Error::Transport)?
                .ok_or(Error::InvalidResponse)?;
            if event.event_type != "assistant.message" {
                return Err(Error::InvalidResponse);
            }
            let account = active.lock().await;
            let grant = account.0.grant.as_ref().ok_or(Error::Reauthorize)?;
            event.data["content"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 4 * 1024 * 1024 && !grant.reflected_text(s))
                .map(str::to_owned)
                .ok_or(Error::InvalidResponse)
        }
        .await;
        // Do not return backend diagnostics or replay an ambiguous request.
        let _ = session.disconnect().await;
        let _ = client.stop().await;
        outcome
    }

    async fn open(
        active: &Arc<Mutex<Session>>,
        client: &Client,
        cwd: &Path,
        model: &str,
        streaming: bool,
    ) -> Result<copilot_sdk::session::Session> {
        client
            .verify_protocol_version()
            .await
            .map_err(|_| Error::Transport)?;
        if client.protocol_version() != Some(copilot_sdk::SDK_PROTOCOL_VERSION) {
            return Err(Error::InvalidResponse);
        }
        let id = oidc::random()?;
        let issued = Arc::new(AtomicBool::new(false));
        let provider = {
            let id = id.clone();
            let issued = Arc::clone(&issued);
            let grant = Arc::downgrade(active);
            Arc::new(move |args: GitHubTokenProviderArgs| {
                let id = id.clone();
                let grant = grant.clone();
                let issued = Arc::clone(&issued);
                async move {
                    let cancel = GitHubTokenProviderResult::Cancelled;
                    if issued.load(Ordering::Acquire)
                        || args.host != "github.com"
                        || args.session_id.as_deref() != Some(id.as_str())
                        || args.reason != GitHubTokenRequestReason::Initial
                    {
                        return Ok(cancel);
                    }
                    let Some(grant) = grant.upgrade() else {
                        return Ok(cancel);
                    };
                    let mut session = grant.lock().await;
                    if issued.load(Ordering::Acquire) {
                        return Ok(cancel);
                    }
                    let Ok(credential) = session.credential().await else {
                        return Ok(cancel);
                    };
                    // SDK 2 requires > 3600 s left at runtime validation. A
                    // one-shot turn expires well before any legitimate refresh.
                    if credential.expires_in <= 3660 {
                        return Ok(cancel);
                    }
                    issued.store(true, Ordering::Release);
                    Ok(GitHubTokenProviderResult::Token(GitHubToken::new(
                        credential.github_token,
                        credential.expires_in as i64,
                    )))
                }
            })
        };
        let mut options = CreateSessionOptions::default()
            .with_session_id(id.as_str())
            .with_client_name("headroom")
            .with_model(model)
            .with_working_directory(cwd)
            .with_enable_config_discovery(false)
            .with_github(|g| {
                g.with_token_provider(provider)
                    .with_telemetry_enabled(false)
                    .with_interactive_user(true)
            })
            .with_state(|s| {
                s.with_infinite_sessions(InfiniteSessionConfig::new().with_enabled(false))
            })
            .with_tools(|t| t.with_available_tools(Vec::<String>::new()))
            .with_permissions(|p| p.deny_all_permissions());
        if streaming {
            options.events.streaming = Some(true);
        }
        let session = client
            .create_session(options)
            .await
            .map_err(|_| Error::Denied)?;
        if session.id().as_str() != id || !issued.load(Ordering::Acquire) {
            let _ = session.disconnect().await;
            let _ = client.stop().await;
            return Err(Error::Denied);
        }
        Ok(session)
    }
}

#[cfg(test)]
#[path = "sdk_tests.rs"]
mod tests;
