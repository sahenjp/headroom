//! Byte-oriented SSE framing with the public v0.46 API. Offsets advance
//! monotonically, even when a producer writes one byte per read.
use bytes::{Bytes, BytesMut};

pub(crate) const MAX_BUFFER: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event_name: Option<String>,
    pub data: Bytes,
}

impl SseEvent {
    pub fn data_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.data)
    }

    pub fn is_done_sentinel(&self) -> bool {
        self.data.as_ref() == b"[DONE]"
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("event field is not valid UTF-8: {0}")]
    EventNameNotUtf8(std::str::Utf8Error),
}

/// Buffer at most 4 MiB of undrained frames. Drain after each push.
/// This is a telemetry parser, not a replacement for the client byte path.
#[derive(Debug, Default)]
pub struct SseFramer {
    buf: BytesMut,
    scanned: usize,
    skip_lf: bool,
    done: bool,
    started: bool,
    native_frames: bool,
}

impl SseFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The pinned Vertex tee accepts only complete LF/LF or CRLF/CRLF
    /// frames. Keep the more permissive public and legacy observer defaults.
    pub(crate) fn native_frames() -> Self {
        Self {
            native_frames: true,
            ..Self::default()
        }
    }

    pub fn done_seen(&self) -> bool {
        self.done
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    pub fn take_remaining(&mut self) -> Bytes {
        self.scanned = 0;
        self.skip_lf = false;
        std::mem::take(&mut self.buf).freeze()
    }

    pub fn push(&mut self, mut chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if std::mem::take(&mut self.skip_lf) {
            chunk = chunk.strip_prefix(b"\n").unwrap_or(chunk);
        }
        if chunk.len() > MAX_BUFFER - self.buf.len() {
            self.buf.clear();
            self.scanned = 0;
            self.started = true;
            return;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Yield one complete event. CR, LF and CRLF are each a single
    /// line break. A CR ending a frame can precede LF in a later chunk.
    pub fn next_event(&mut self) -> Option<Result<SseEvent, FramingError>> {
        loop {
            let mut i = self.scanned.max(1);
            while i < self.buf.len() {
                let pair = (self.buf[i - 1], self.buf[i]);
                let boundary = if self.native_frames {
                    pair == (b'\n', b'\n') || (i >= 3 && &self.buf[i - 3..=i] == b"\r\n\r\n")
                } else {
                    matches!(pair, (b'\n', b'\n' | b'\r') | (b'\r', b'\r'))
                };
                if boundary {
                    break;
                }
                i += 1;
            }
            if i >= self.buf.len() {
                self.scanned = self.buf.len();
                return None;
            }
            let mut end = i + 1;
            if self.buf[i] == b'\r' {
                if self.buf.get(end) == Some(&b'\n') {
                    end += 1;
                } else if end == self.buf.len() {
                    self.skip_lf = true;
                }
            }
            self.scanned = 0;
            let frame = self.buf.split_to(end);
            let first = !std::mem::replace(&mut self.started, true);
            match parse_block(&frame, first, self.native_frames) {
                Ok(None) => continue,
                Ok(Some(event)) => {
                    self.done |= event.is_done_sentinel();
                    return Some(Ok(event));
                }
                Err(err) => return Some(Err(err)),
            }
        }
    }

    pub(crate) fn take_tail(&mut self) -> Result<Option<SseEvent>, FramingError> {
        let first = !std::mem::replace(&mut self.started, true);
        if self.native_frames {
            self.take_remaining();
            return Ok(None);
        }
        parse_block(&self.take_remaining(), first, false)
    }
}

fn parse_block(
    mut bytes: &[u8],
    first: bool,
    native: bool,
) -> Result<Option<SseEvent>, FramingError> {
    if first && !native {
        bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    }
    let mut event_name = None;
    let mut data = BytesMut::new();
    let mut any = false;
    for line in bytes.split(|&c| c == b'\n' || (!native && c == b'\r')) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line[0] == b':' {
            continue;
        }
        let (field, value) = match line.iter().position(|b| *b == b':') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, &line[line.len()..]),
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match field {
            b"data" => {
                if any {
                    data.extend_from_slice(b"\n");
                }
                any = true;
                data.extend_from_slice(value);
            }
            b"event" => {
                event_name = Some(
                    std::str::from_utf8(value)
                        .map_err(FramingError::EventNameNotUtf8)?
                        .to_owned(),
                );
            }
            _ => {}
        }
    }
    Ok(any.then(|| SseEvent {
        event_name,
        data: data.freeze(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_order_and_field_bytes_survive_split_crlf_and_bom() {
        for sep in ["\n", "\r", "\r\n"] {
            let input = [
                "\u{feff}: ignore",
                "event: replaced",
                "event: useful",
                "id: 7",
                "data: 日本語",
                "data:  space",
                "data",
                "",
                "data:[DONE]",
                "",
                "",
            ]
            .join(sep);
            for at in 0..=input.len() {
                let mut events = Vec::new();
                let mut f = SseFramer::new();
                for chunk in [&input.as_bytes()[..at], &input.as_bytes()[at..]] {
                    f.push(chunk);
                    while let Some(ev) = f.next_event() {
                        events.push(ev.unwrap());
                    }
                }
                assert_eq!(events.len(), 2, "split {at} / {sep:?}");
                assert_eq!(events[0].event_name.as_deref(), Some("useful"));
                assert_eq!(events[0].data_str().unwrap(), "日本語\n space\n");
                assert!(events[1].is_done_sentinel() && f.done_seen());
                assert_eq!(f.buffered_len(), 0);
            }
        }
    }

    #[test]
    fn native_tee_only_accounts_for_complete_native_frames() {
        for end in ["\n", "\r\n", "\r"] {
            let input = format!("event: x{end}data: one{end}{end}data: tail");
            for split in 0..=input.len() {
                let mut f = SseFramer::native_frames();
                let mut values = Vec::new();
                for chunk in [&input.as_bytes()[..split], &input.as_bytes()[split..]] {
                    f.push(chunk);
                    while let Some(frame) = f.next_event() {
                        values.push(frame.unwrap().data);
                    }
                }
                if end == "\r" {
                    assert!(values.is_empty());
                } else {
                    assert_eq!(values, [Bytes::from_static(b"one")]);
                }
                assert!(f.take_tail().unwrap().is_none());
            }
        }
    }

    #[test]
    fn errors_are_local_to_the_frame_and_never_decode_partial_bytes() {
        let mut f = SseFramer::new();
        f.push(b"event:\xff\ndata:1\n\ndata:\xff\n\ndata:x\n\ntail");
        assert!(matches!(
            f.next_event(),
            Some(Err(FramingError::EventNameNotUtf8(_)))
        ));
        assert!(f.next_event().unwrap().unwrap().data_str().is_err());
        assert_eq!(f.next_event().unwrap().unwrap().data.as_ref(), b"x");
        assert!(f.next_event().is_none());
        assert_eq!(f.take_remaining().as_ref(), b"tail");
        f.push(&vec![0; MAX_BUFFER]);
        f.push(&[1]);
        assert_eq!(f.buffered_len(), 0);
        f.push(b"data:ok\n\n");
        assert_eq!(f.next_event().unwrap().unwrap().data.as_ref(), b"ok");
    }
}
