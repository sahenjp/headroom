//! Explicit single-text Copilot sessions, not a general Chat API upstream.
use super::*;
use serde_json::json;
use tokio::net::tcp::OwnedWriteHalf;

const WIRE_CAP: usize = 8 * 1024 * 1024;

impl Plan {
    /// One pinned SDK process per one-use local ticket. The operator must
    /// opt in separately; no fallback to a buffered or non-SDK provider.
    pub async fn copilot_chat_sse(
        &self,
        session: crate::copilot::Session,
        runtime: crate::copilot::Runtime,
        display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
    ) -> Result<u8> {
        let mut runner = crate::copilot::Runner::new(session, runtime);
        self.chat_sse(display, stop, async |text, stream| {
            runner
                .live(&self.model, text, async |delta| stream.delta(delta).await)
                .await
        })
        .await
    }

    pub(crate) async fn chat_sse(
        &self,
        mut display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
        mut turn: impl AsyncFnMut(&str, &mut ChatStream) -> Result<()>,
    ) -> Result<u8> {
        let mut gate = Gate::open(self.attempts).await?;
        tokio::pin!(stop);
        while let Some((socket, body)) = gate.next(CHAT, &mut display, stop.as_mut()).await? {
            let (mut peer, write) = socket.into_split();
            let mut stream = ChatStream {
                sink: Sink::new(write),
                id: format!("chatcmpl-{}", oidc::random()?),
                created: crate::now()?,
                model: self.model.clone(),
                bytes: 0,
                end: gate.wall_end,
            };
            let mut byte = [0u8; 1];
            let deadline = gate.deadline.min(Instant::now() + TURN_TIMEOUT);
            let result = tokio::select! {
                biased;
                _ = &mut stop => Err(Error::Denied),
                _ = sleep_until(deadline) => Err(Error::Expired),
                _ = peer.read(&mut byte) => Err(Error::Transport),
                result = async {
                    let text = chat_request(&body, &self.model, true)?;
                    turn(&text, &mut stream).await?;
                    stream.complete().await
                } => result,
            };
            if let Err(error) = result {
                stream.fail(error).await;
                return Err(error);
            }
        }
        Ok(self.attempts - gate.remaining)
    }
}

pub(crate) struct ChatStream {
    sink: Sink<OwnedWriteHalf>,
    id: String,
    created: u64,
    model: String,
    bytes: usize,
    end: u64,
}

impl ChatStream {
    pub(crate) async fn delta(&mut self, text: &str) -> Result<()> {
        let mut delta = json!({"content":text});
        if self.bytes == 0 {
            delta["role"] = "assistant".into();
        }
        self.chunk(delta, false).await
    }

    async fn complete(&mut self) -> Result<()> {
        if self.bytes == 0 {
            return Err(Error::InvalidResponse);
        }
        self.chunk(json!({}), true).await
    }

    async fn chunk(&mut self, delta: Value, terminal: bool) -> Result<()> {
        if crate::now()? >= self.end {
            return Err(Error::Expired);
        }
        let payload = json!({
            "id":self.id, "object":"chat.completion.chunk",
            "created":self.created, "model":self.model, "choices":[{
                "index":0, "delta":delta,
                "finish_reason":terminal.then_some("stop")
            }]
        });
        let mut frame = format!("data: {payload}\n\n");
        if terminal {
            frame.push_str("data: [DONE]\n\n");
        }
        self.bytes += frame.len();
        if self.bytes > WIRE_CAP {
            return Err(Error::InvalidResponse);
        }
        self.sink.frame(frame.as_bytes(), 0, terminal).await
    }

    async fn fail(&mut self, error: Error) {
        if matches!(self.sink.phase, Phase::Open(_)) {
            // An error closes HTTP framing but never emits a successful finish.
            let frame = b"data: {\"error\":{\"code\":\"incomplete_stream\",\"type\":\"stream_error\",\"message\":\"No verified completion.\"}}\n\n";
            let _ = self.sink.frame(frame, 0, true).await;
        } else {
            self.sink.abort(error).await;
        }
    }
}
