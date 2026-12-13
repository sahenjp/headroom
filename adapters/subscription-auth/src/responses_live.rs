//! Incremental, bounded decoding of public Responses SSE. No channels or
//! detached producer: the next read awaits the current event's local write.

use super::*;
use ring::digest;

const EVENT_LIMIT: usize = 1024 * 1024;
const STREAM_LIMIT: usize = 16 * 1024 * 1024;
const MAX_SEQUENCE: u64 = 32_768;

impl Session {
    pub(crate) async fn relay_live(
        &mut self,
        request: &Value,
        emit: impl AsyncFnMut(&[u8], u64, bool) -> Result<()>,
    ) -> Result<()> {
        let response = self.responses(request).await?;
        check_headers(&response)?;
        let grant = self.inner.grant.as_ref().ok_or(Error::Reauthorize)?;
        // Do not keep reading or writing a silent stream on an expired grant.
        // Check wall time at each event too; never rotate or replay mid-turn.
        let ttl = grant.expires.saturating_sub(crate::now()?);
        if ttl == 0 {
            return Err(Error::Expired);
        }
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_secs(ttl)) => Err(Error::Expired),
            result = relay(response, grant, emit) => result,
        }
    }
}

async fn relay(
    mut response: Response,
    grant: &Grant,
    mut emit: impl AsyncFnMut(&[u8], u64, bool) -> Result<()>,
) -> Result<()> {
    let mut stream = Stream::default();
    let mut order = Order::new();
    let mut pending = 0;
    let mut encoded = 0;
    let mut event = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
        // Feed at most one line into the existing CR/LF-aware decoder.
        // Even many records in one network read never build an event queue.
        for line in chunk.split_inclusive(|c| matches!(c, b'\n' | b'\r')) {
            pending += line.len();
            if pending > EVENT_LIMIT {
                return Err(Error::InvalidResponse);
            }
            let mut sequence = None;
            let done = stream.feed(line, |data| {
                sequence = Some(order.accept(data, grant)?);
                encode_event(data, grant, &mut event)
            })?;
            let Some(sequence) = sequence else { continue };
            pending = 0;
            encoded += event.len();
            if event.len() > EVENT_LIMIT || encoded > STREAM_LIMIT {
                return Err(Error::InvalidResponse);
            }
            if grant.expires <= crate::now()? {
                return Err(Error::Expired);
            }
            if let Some(text) = done {
                if grant.reflected_text(&text) || !order.matches(&text) {
                    return Err(Error::InvalidResponse);
                }
                return emit(&event, sequence, true).await;
            }
            emit(&event, sequence, false).await?;
            event.clear();
        }
    }
    Err(Error::InvalidResponse)
}

fn check_headers(response: &Response) -> Result<()> {
    let headers = response.headers();
    let mut media = headers.get_all("content-type").iter();
    let value = media
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(Error::InvalidResponse)?;
    let mut parts = value.split(';').map(str::trim);
    if media.next().is_some()
        || !parts
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("text/event-stream"))
        || parts.next().is_some_and(|s| {
            !s.eq_ignore_ascii_case("charset=utf-8") && !s.eq_ignore_ascii_case("charset=\"utf-8\"")
        })
        || parts.next().is_some()
        || headers.contains_key("content-encoding")
        || response
            .content_length()
            .is_some_and(|len| len > STREAM_LIMIT as u64)
    {
        return Err(Error::InvalidResponse);
    }
    Ok(())
}

// Bind all events to one response, require contiguous sequence numbers,
// and compare terminal text with the ordered deltas without retaining them.
struct Order {
    response_id: Option<String>,
    next: Option<u64>,
    digest: Option<digest::Context>,
    text_tail: Zeroizing<String>,
    summary_tail: Zeroizing<String>,
}

impl Order {
    fn new() -> Self {
        Self {
            response_id: None,
            next: None,
            digest: None,
            text_tail: Zeroizing::new(String::new()),
            summary_tail: Zeroizing::new(String::new()),
        }
    }

    fn accept(&mut self, event: &Value, grant: &Grant) -> Result<u64> {
        let sequence = event["sequence_number"]
            .as_u64()
            .filter(|n| *n <= MAX_SEQUENCE)
            .ok_or(Error::InvalidResponse)?;
        let kind = event["type"].as_str().ok_or(Error::InvalidResponse)?;
        if self.next.map_or(sequence > 1, |next| next != sequence)
            || (kind == "response.created") != self.response_id.is_none()
        {
            return Err(Error::InvalidResponse);
        }
        self.next = Some(sequence + 1);
        match kind {
            "response.created"
            | "response.queued"
            | "response.in_progress"
            | "response.completed" => {
                let resource = &event["response"];
                let id = resource["id"]
                    .as_str()
                    .filter(|id| id.len() <= 256 && valid_ascii(id))
                    .ok_or(Error::InvalidResponse)?;
                if self.response_id.as_deref().is_some_and(|seen| seen != id)
                    || (kind != "response.completed"
                        && !matches!(resource["status"].as_str(), Some("queued" | "in_progress")))
                {
                    return Err(Error::InvalidResponse);
                }
                self.response_id.get_or_insert_with(|| id.to_owned());
            }
            "response.output_text.delta" | "response.reasoning_summary_text.delta" => {
                let delta = event["delta"].as_str().ok_or(Error::InvalidResponse)?;
                // Keep independent bounded suffixes for split reflections across
                // deltas. Interleaved summaries do not change the answer digest.
                let tail = if kind == "response.output_text.delta" {
                    self.digest
                        .get_or_insert_with(|| digest::Context::new(&digest::SHA256))
                        .update(delta.as_bytes());
                    &mut self.text_tail
                } else {
                    &mut self.summary_tail
                };
                tail.push_str(delta);
                if grant.reflected_text(tail) {
                    return Err(Error::InvalidResponse);
                }
                let keep = grant
                    .access
                    .len()
                    .max(grant.refresh.len())
                    .saturating_sub(1);
                let mut remove = tail.len().saturating_sub(keep);
                while !tail.is_char_boundary(remove) {
                    remove += 1;
                }
                tail.drain(..remove);
            }
            "response.output_item.added"
            | "response.output_item.done"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.done"
            | "response.output_text.annotation.added"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.done" => (),
            _ => return Err(Error::InvalidResponse),
        }
        Ok(sequence)
    }

    fn matches(self, text: &str) -> bool {
        self.digest.is_none_or(|hash| {
            hash.finish().as_ref() == digest::digest(&digest::SHA256, text.as_bytes()).as_ref()
        })
    }
}
