//! Live Responses only. A terminal chunk is committed iff its provider event
//! has already been verified. Cancellation drops the provider response.

use super::*;

#[cfg(feature = "copilot-sdk")]
#[path = "copilot_live.rs"]
mod copilot;

const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store, no-transform\r\nConnection: close\r\nTransfer-Encoding: chunked\r\nX-Accel-Buffering: no\r\nX-Content-Type-Options: nosniff\r\n\r\n";
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const TURN_TIMEOUT: Duration = Duration::from_secs(180);

impl Plan {
    /// Explicit incremental mode. Text deltas are provisional. A local
    /// disconnect, cancellation or truncated response ends this plan with
    /// an error, never a completed count. Always call Session::sign_out
    /// afterward, including when the result is Err.
    pub async fn chatgpt_live(
        &self,
        session: &mut chatgpt::Session,
        mut display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
    ) -> Result<u8> {
        let mut gate = Gate::open(self.attempts).await?;
        tokio::pin!(stop);
        while let Some((socket, body)) = gate.next(RESPONSES, &mut display, stop.as_mut()).await? {
            let (mut peer, write) = socket.into_split();
            let mut sink = Sink::new(write);
            // No second request or half-close on this dedicated connection.
            // Detect a dropped downstream even if the provider goes quiet.
            let mut byte = [0u8; 1];
            let deadline = gate.deadline.min(Instant::now() + TURN_TIMEOUT);
            let result = tokio::select! {
                biased;
                _ = &mut stop => Err(Error::Denied),
                _ = sleep_until(deadline) => Err(Error::Expired),
                _ = peer.read(&mut byte) => Err(Error::Transport),
                result = async {
                    let request = self.checked_request(session, &body).await?;
                    if gate.expired()? { return Err(Error::Expired); }
                    session.relay_live(&request, async |frame, sequence, complete| {
                        if gate.expired()? { return Err(Error::Expired); }
                        sink.frame(frame, sequence, complete).await
                    }).await
                } => result,
            };
            if let Err(error) = result {
                sink.abort(error).await;
                return Err(error);
            }
            if !matches!(sink.phase, Phase::Finished) {
                sink.abort(Error::InvalidResponse).await;
                return Err(Error::InvalidResponse);
            }
        }
        Ok(self.attempts - gate.remaining)
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Cold,
    // A cancelled write might have partially transmitted an HTTP chunk.
    // Do not append another header, event, or successful end marker to it.
    Writing,
    Open(u64),
    Finished,
}

struct Sink<W> {
    writer: W,
    phase: Phase,
}

impl<W: AsyncWrite + Unpin> Sink<W> {
    fn new(writer: W) -> Self {
        Self {
            writer,
            phase: Phase::Cold,
        }
    }

    async fn frame(&mut self, frame: &[u8], sequence: u64, terminal: bool) -> Result<()> {
        let first = matches!(self.phase, Phase::Cold);
        self.phase = Phase::Writing;
        timeout(WRITE_TIMEOUT, async {
            if first {
                self.writer.write_all(HEAD).await?;
            }
            self.writer
                .write_all(format!("{:x}\r\n", frame.len()).as_bytes())
                .await?;
            self.writer.write_all(frame).await?;
            self.writer.write_all(b"\r\n").await?;
            if terminal {
                self.writer.write_all(b"0\r\n\r\n").await?;
            }
            self.writer.flush().await
        })
        .await
        .map_err(|_| Error::Transport)?
        .map_err(|_| Error::Transport)?;
        self.phase = if terminal {
            Phase::Finished
        } else {
            Phase::Open(sequence + 1)
        };
        Ok(())
    }

    async fn abort(&mut self, error: Error) {
        match self.phase {
            Phase::Cold => reject(&mut self.writer, error).await,
            Phase::Open(next) => {
                // HTTP status was already sent. Emit a local failure without
                // reflecting provider error text, IDs, request data or headers.
                let event = format!(
                    "event: error\ndata: {{\"type\":\"error\",\"code\":\"incomplete_stream\",\"message\":\"Stream ended without a verified answer.\",\"param\":null,\"sequence_number\":{next}}}\n\n"
                );
                let _ = self.frame(event.as_bytes(), next, true).await;
            }
            Phase::Writing | Phase::Finished => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_reader_expires_without_unbounded_queue_or_false_terminator() {
        let (writer, mut reader) = tokio::io::duplex(HEAD.len() + 20);
        let mut sink = Sink::new(writer);
        let start = Instant::now();
        let result = sink.frame(&[b'x'; 256], 0, false).await;
        assert_eq!(result, Err(Error::Transport));
        assert!(Instant::now() >= start + WRITE_TIMEOUT);
        assert!(matches!(sink.phase, Phase::Writing));
        sink.abort(Error::Transport).await;
        drop(sink);
        let mut got = vec![];
        reader.read_to_end(&mut got).await.unwrap();
        assert!(got.starts_with(HEAD));
        assert!(got.len() <= HEAD.len() + 20);
        assert!(!got.ends_with(b"0\r\n\r\n"));
    }
}
