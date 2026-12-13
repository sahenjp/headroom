//! The official SDK's subscriptions are unbounded. Bound total IPC below
//! the SDK and pause its reader across every downstream write. We observe
//! only the root message; no reasoning, tools or raw diagnostics are sent.
use super::*;
use copilot_sdk::{
    session::Session as SdkSession,
    session_events::{AssistantMessageDeltaData, SessionIdleData, SessionMode},
    SessionEvent,
};
use std::{
    io,
    pin::Pin,
    sync::Mutex as SyncMutex,
    task::{Context, Poll, Waker},
};
use tokio::io::{AsyncReadExt, ReadBuf};
use zeroize::Zeroizing;

const IPC_CAP: u64 = 16 * 1024 * 1024;
const TEXT_CAP: usize = 4 * 1024 * 1024;
const DELTA_CAP: usize = 64 * 1024;
const EVENT_CAP: usize = 16_384;
const CLEANUP: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Flow {
    blocked: bool,
    reader: Option<Waker>,
}

type Control = Arc<SyncMutex<Flow>>;

struct Controlled<R>(R, Control);

impl<R: AsyncRead + Unpin> AsyncRead for Controlled<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        {
            let mut flow = self.1.lock().map_err(|_| io::Error::other("closed"))?;
            if flow.blocked {
                flow.reader = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

struct Pause<'a>(&'a Control);

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        let wake = self.0.lock().ok().and_then(|mut state| {
            state.blocked = false;
            state.reader.take()
        });
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

// Covers external cancellation during session creation, send, and teardown.
// The pinned process separately has kill_on_drop and an isolated temporary home.
struct Guard(Client);

impl Drop for Guard {
    fn drop(&mut self) {
        self.0.force_stop();
    }
}

impl Runner {
    pub(crate) async fn live(
        &mut self,
        model: &str,
        input: &str,
        emit: impl AsyncFnMut(&str) -> Result<()>,
    ) -> Result<()> {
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
        let result = Self::invoke_live(
            &self.session,
            reader,
            writer,
            work.path(),
            model,
            input,
            emit,
        )
        .await;
        if !matches!(timeout(CLEANUP, process.wait()).await, Ok(Ok(status)) if status.success()) {
            let _ = process.kill().await;
            return Err(Error::Transport);
        }
        result
    }

    pub(super) async fn invoke_live(
        active: &Arc<Mutex<Session>>,
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
        cwd: &Path,
        model: &str,
        input: &str,
        emit: impl AsyncFnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let flow = Control::default();
        let reader = Controlled(reader.take(IPC_CAP), Arc::clone(&flow));
        let client = Guard(
            Client::from_streams(ClientMode::Empty, reader, writer, cwd.to_owned())
                .map_err(|_| Error::Transport)?,
        );
        let session = Self::open(active, &client.0, cwd, model, true).await?;
        let result = timeout(Duration::from_secs(120), async {
            let account = active.lock().await;
            let grant = account.0.grant.as_ref().ok_or(Error::Reauthorize)?;
            collect(&session, grant, input, &flow, emit).await
        })
        .await
        .unwrap_or(Err(Error::Transport));
        if result.is_err() {
            let _ = timeout(CLEANUP, session.abort()).await;
        }
        let detached = timeout(CLEANUP, session.disconnect()).await;
        let stopped = timeout(CLEANUP, client.0.stop()).await;
        if !matches!(detached, Ok(Ok(_))) || !matches!(stopped, Ok(Ok(_))) {
            return Err(Error::Transport);
        }
        result
    }
}

#[derive(Default)]
struct Answer {
    message: Option<String>,
    text: Zeroizing<String>,
    final_id: Option<String>,
}

impl Answer {
    fn bind(&mut self, event: &SessionEvent) -> Result<()> {
        let data = &event.data;
        let id = data["messageId"]
            .as_str()
            .filter(|id| id.len() <= 256 && crate::valid_ascii(id))
            .ok_or(Error::InvalidResponse)?;
        if self
            .message
            .as_deref()
            .is_some_and(|expected| expected != id)
            || !data["fusion"].is_null()
            || (!data["phase"].is_null() && data["phase"] != "final_answer")
            || (!data["toolRequests"].is_null()
                && !data["toolRequests"].as_array().is_some_and(Vec::is_empty))
        {
            return Err(Error::InvalidResponse);
        }
        self.message.get_or_insert_with(|| id.to_owned());
        Ok(())
    }

    fn append(&mut self, delta: &str, grant: &crate::Grant) -> Result<()> {
        if delta.is_empty() || delta.len() > DELTA_CAP || self.text.len() + delta.len() > TEXT_CAP {
            return Err(Error::InvalidResponse);
        }
        // Check the newly appended text and any secret split on a UTF-8 boundary.
        let keep = grant.access.len().max(grant.refresh.len());
        let mut at = self.text.len().saturating_sub(keep);
        while !self.text.is_char_boundary(at) {
            at += 1;
        }
        self.text.push_str(delta);
        if grant.reflected_text(&self.text[at..]) {
            return Err(Error::InvalidResponse);
        }
        Ok(())
    }

    fn verify(&mut self, event: &SessionEvent) -> Result<()> {
        self.bind(event)?;
        if self.text.is_empty()
            || event.event_type != "assistant.message"
            || event.agent_id.as_deref().is_some_and(|id| !id.is_empty())
            || !crate::valid_ascii(&event.id)
            || event.data["content"].as_str() != Some(self.text.as_str())
            || self.final_id.as_ref().is_some_and(|id| id != &event.id)
        {
            return Err(Error::InvalidResponse);
        }
        self.final_id = Some(event.id.clone());
        Ok(())
    }
}

async fn collect(
    session: &SdkSession,
    grant: &crate::Grant,
    input: &str,
    flow: &Control,
    mut emit: impl AsyncFnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut events = session.subscribe();
    let request = session
        .send_and_wait(MessageOptions::new(input).with_wait_timeout(Duration::from_secs(120)));
    tokio::pin!(request);
    let mut response = None;
    let mut answer = Answer::default();
    let mut idle = false;
    let mut count = 0;
    while !idle || response.is_none() {
        let event = tokio::select! {
            result = &mut request, if response.is_none() => {
                response = Some(result.map_err(|_| Error::Denied)?.ok_or(Error::InvalidResponse)?);
                continue;
            }
            event = events.recv(), if !idle => event.map_err(|_| Error::Transport)?,
        };
        count += 1;
        if count > EVENT_CAP {
            return Err(Error::InvalidResponse);
        }
        if grant.expires <= crate::now()? {
            return Err(Error::Expired);
        }
        if event.agent_id.as_deref().is_some_and(|id| !id.is_empty()) {
            continue;
        }
        match event.event_type.as_str() {
            "assistant.message_start" if answer.message.is_none() => answer.bind(&event)?,
            "assistant.message_delta" if answer.final_id.is_none() => {
                answer.bind(&event)?;
                // Use the generated 2.0.12 schema's deltaContent, not the
                // README's illustrative `delta` field or any reasoning events.
                let delta = event
                    .typed_data::<AssistantMessageDeltaData>()
                    .ok_or(Error::InvalidResponse)?;
                answer.append(&delta.delta_content, grant)?;
                flow.lock().map_err(|_| Error::Transport)?.blocked = true;
                let _pause = Pause(flow);
                emit(&delta.delta_content).await?;
            }
            "assistant.message" if answer.final_id.is_none() => answer.verify(&event)?,
            "session.idle" if answer.final_id.is_some() => {
                let status = event
                    .typed_data::<SessionIdleData>()
                    .ok_or(Error::InvalidResponse)?;
                if status.aborted == Some(true)
                    || !matches!(status.mode, None | Some(SessionMode::Interactive))
                {
                    return Err(Error::Denied);
                }
                idle = true;
            }
            "assistant.idle" if event.data["aborted"] == true => return Err(Error::Denied),
            "session.error"
            | "session.shutdown"
            | "session.autopilot_stopped"
            | "session.idle"
            | "assistant.message"
            | "assistant.message_delta"
            | "assistant.message_start" => return Err(Error::InvalidResponse),
            _ => (),
        }
    }
    if grant.expires <= crate::now()? {
        return Err(Error::Expired);
    }
    answer.verify(&response.ok_or(Error::InvalidResponse)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn sdk_chat_reader_pauses_before_sdk_queue_and_bounds_total_bytes() {
        let (mut peer, raw) = tokio::io::duplex(32);
        peer.write_all(b"abcdef").await.unwrap();
        let flow = Control::default();
        let mut reader = Controlled(raw.take(3), Arc::clone(&flow));
        flow.lock().unwrap().blocked = true;
        let pause = Pause(&flow);
        tokio::select! {
            biased;
            _ = reader.read_u8() => panic!("unexpected SDK read during a stalled write"),
            _ = std::future::ready(()) => (),
        }
        assert!(flow.lock().unwrap().reader.is_some());
        drop(pause);
        let mut output = vec![];
        reader.read_to_end(&mut output).await.unwrap();
        assert_eq!(output, b"abc");
        assert!(!flow.lock().unwrap().blocked);
    }
}
