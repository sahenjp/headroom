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

impl Session {
    /// Run one inference with the caller-supplied verified runtime. A fresh
    /// grant and process are required for every invocation. No credential is
    /// placed in a command line, environment variable, profile, or HTTP proxy.
    pub async fn prompt(self, runtime: Runtime, model: &str, input: &str) -> Result<String> {
        if !crate::valid_prompt(model, input) {
            return Err(Error::InvalidRequest);
        }
        let mut process = runtime
            .command()
            .spawn()
            .map_err(|_| Error::InvalidConfiguration)?;
        let reader = process.stdout.take().ok_or(Error::Transport)?;
        let writer = process.stdin.take().ok_or(Error::Transport)?;
        let answer = timeout(
            Duration::from_secs(180),
            self.invoke(reader, writer, runtime.dir(), model, input),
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
        self,
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        cwd: &Path,
        model: &str,
        input: &str,
    ) -> Result<String> {
        let client = Client::from_streams(ClientMode::Empty, reader, writer, cwd.to_owned())
            .map_err(|_| Error::Transport)?;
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
            let grant = Arc::new(Mutex::new(Some(self)));
            Arc::new(move |args: GitHubTokenProviderArgs| {
                let id = id.clone();
                let grant = Arc::clone(&grant);
                let issued = Arc::clone(&issued);
                async move {
                    let cancel = GitHubTokenProviderResult::Cancelled;
                    if args.host != "github.com"
                        || args.session_id.as_deref() != Some(id.as_str())
                        || args.reason != GitHubTokenRequestReason::Initial
                    {
                        return Ok(cancel);
                    }
                    let Some(mut session) = grant.lock().await.take() else {
                        return Ok(cancel);
                    };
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
        let options = CreateSessionOptions::default()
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
        let session = client
            .create_session(options)
            .await
            .map_err(|_| Error::Denied)?;
        let outcome = async {
            if session.id().as_str() != id || !issued.load(Ordering::Acquire) {
                return Err(Error::Denied);
            }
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
            event.data["content"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 4 * 1024 * 1024)
                .map(str::to_owned)
                .ok_or(Error::InvalidResponse)
        }
        .await;
        // Do not return backend diagnostics or replay an ambiguous request.
        let _ = session.disconnect().await;
        let _ = client.stop().await;
        outcome
    }
}

#[cfg(test)]
#[path = "sdk_tests.rs"]
mod tests;
