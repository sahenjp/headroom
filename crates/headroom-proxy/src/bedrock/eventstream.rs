// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../../NOTICE and ../../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom v0.46.0 (af9f752). See NOTICE for changes.
//! Bedrock binary EventStream framing. Process bounded chunks, draining
//! complete messages before appending more. The per-message cap is not
//! an aggregate bound on how much data a caller can queue.
//! These helpers do not change the Bedrock gateway's raw forwarding.
use bytes::{Bytes, BytesMut};
use std::collections::HashMap;
use thiserror::Error;

const DEFAULT_MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderValue {
    String(String),
    Bytes(Bytes),
}

impl HeaderValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            HeaderValue::String(s) => Some(s.as_str()),
            HeaderValue::Bytes(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EventStreamMessage {
    pub headers: HashMap<String, HeaderValue>,
    pub payload: Bytes,
}

impl EventStreamMessage {
    pub fn event_type(&self) -> Option<&str> {
        self.headers.get(":event-type").and_then(|v| v.as_str())
    }

    pub fn message_type(&self) -> Option<&str> {
        self.headers.get(":message-type").and_then(|v| v.as_str())
    }
}

#[derive(Debug, Error)]
pub enum ParseError {
    #[error(
        "implausible prelude lengths: total_length={total_length}, headers_length={headers_length}"
    )]
    ImplausiblePreludeLengths {
        total_length: u32,
        headers_length: u32,
    },
    #[error("message too large: total_length={total_length} cap={cap}")]
    MessageTooLarge { total_length: u32, cap: usize },
    #[error("prelude CRC mismatch: expected={expected:#010x} got={got:#010x}")]
    PreludeCrcMismatch { expected: u32, got: u32 },
    #[error("message CRC mismatch: expected={expected:#010x} got={got:#010x}")]
    MessageCrcMismatch { expected: u32, got: u32 },
    #[error("truncated header at offset {offset}: needs {needed} more bytes")]
    TruncatedHeader { offset: usize, needed: usize },
    #[error("header name not valid UTF-8 at offset {offset}: {source}")]
    HeaderNameNotUtf8 {
        offset: usize,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("header value not valid UTF-8 at offset {offset}: {source}")]
    HeaderValueNotUtf8 {
        offset: usize,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("unsupported header value type {value_type} at offset {offset}")]
    UnsupportedHeaderType { value_type: u8, offset: usize },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CrcValidation {
    #[default]
    Yes,
    No,
}

#[derive(Debug)]
pub struct EventStreamParser {
    buf: BytesMut,
    crc_validation: CrcValidation,
    max_message_bytes: usize,
}

impl Default for EventStreamParser {
    fn default() -> Self {
        Self {
            buf: BytesMut::new(),
            crc_validation: CrcValidation::Yes,
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
        }
    }
}

impl EventStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_crc_validation(mut self, crc: CrcValidation) -> Self {
        self.crc_validation = crc;
        self
    }

    pub fn with_max_message_bytes(mut self, cap: usize) -> Self {
        self.max_message_bytes = cap;
        self
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Validate the prelude before waiting for the whole message. A CRC
    /// or length error is terminal; discard this parser on such an error.
    pub fn next_message(&mut self) -> Result<Option<EventStreamMessage>, ParseError> {
        let Some((message, middle)) = self.next_frame()? else {
            return Ok(None);
        };
        let headers = parse_headers(message.slice(12..middle))?;
        let payload = message.slice(middle..message.len() - 4);
        Ok(Some(EventStreamMessage { headers, payload }))
    }

    /// Return the original wire frame and payload offset after checking
    /// lengths and configured CRCs. Typed decoding is left to next_message.
    pub(crate) fn next_frame(&mut self) -> Result<Option<(Bytes, usize)>, ParseError> {
        if self.buf.len() < 12 {
            return Ok(None);
        }
        fn word(buf: &[u8]) -> u32 {
            u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])
        }
        let total_length = word(&self.buf);
        let headers_length = word(&self.buf[4..]);
        // Subtract the fixed overhead first; the declared lengths are u32
        // even on hosts where a sum with the overhead might overflow.
        if total_length
            .checked_sub(16)
            .is_none_or(|n| headers_length > n)
        {
            return Err(ParseError::ImplausiblePreludeLengths {
                total_length,
                headers_length,
            });
        }
        let len = total_length as usize;
        if len > self.max_message_bytes {
            return Err(ParseError::MessageTooLarge {
                total_length,
                cap: self.max_message_bytes,
            });
        }
        if self.crc_validation == CrcValidation::Yes {
            let expected = word(&self.buf[8..]);
            let got = crc32fast::hash(&self.buf[..8]);
            if got != expected {
                return Err(ParseError::PreludeCrcMismatch { expected, got });
            }
        }
        if self.buf.len() < len {
            return Ok(None);
        }
        let end = len - 4;
        if self.crc_validation == CrcValidation::Yes {
            let expected = word(&self.buf[end..]);
            let got = crc32fast::hash(&self.buf[..end]);
            if got != expected {
                return Err(ParseError::MessageCrcMismatch { expected, got });
            }
        }
        let frame = self.buf.split_to(len).freeze();
        Ok(Some((frame, 12 + headers_length as usize)))
    }
}

/// Parse the first message. Like the pinned one-shot helper, this
/// accepts trailing bytes. Drain an EventStreamParser to check a stream.
pub fn parse(bytes: &[u8]) -> Result<EventStreamMessage, ParseError> {
    let mut parser = EventStreamParser::new();
    parser.push(bytes);
    parser
        .next_message()?
        .ok_or(ParseError::ImplausiblePreludeLengths {
            total_length: 0,
            headers_length: 0,
        })
}

fn parse_headers(mut bytes: Bytes) -> Result<HashMap<String, HeaderValue>, ParseError> {
    fn take(bytes: &mut Bytes, total: usize, needed: usize) -> Result<Bytes, ParseError> {
        if needed > bytes.len() {
            return Err(ParseError::TruncatedHeader {
                offset: total - bytes.len(),
                needed,
            });
        }
        Ok(bytes.split_to(needed))
    }
    let total = bytes.len();
    let mut result = HashMap::new();
    while !bytes.is_empty() {
        let size = usize::from(take(&mut bytes, total, 1)?[0]);
        let name = take(&mut bytes, total, size)?;
        let offset = total - bytes.len() - size;
        let name = std::str::from_utf8(&name)
            .map_err(|source| ParseError::HeaderNameNotUtf8 { offset, source })?
            .to_ascii_lowercase();
        let ty_offset = total - bytes.len();
        let tag = take(&mut bytes, total, 1)?[0];
        let value = match tag {
            0 => HeaderValue::Bytes(Bytes::from_static(&[1])),
            1 => HeaderValue::Bytes(Bytes::from_static(&[0])),
            2..=5 => HeaderValue::Bytes(take(&mut bytes, total, 1usize << (tag - 2))?),
            8 => HeaderValue::Bytes(take(&mut bytes, total, 8)?),
            9 => HeaderValue::Bytes(take(&mut bytes, total, 16)?),
            6 | 7 => {
                let len = take(&mut bytes, total, 2)?;
                let val = take(
                    &mut bytes,
                    total,
                    usize::from(u16::from_be_bytes([len[0], len[1]])),
                )?;
                if tag == 6 {
                    HeaderValue::Bytes(val)
                } else {
                    let text = std::str::from_utf8(&val).map_err(|source| {
                        ParseError::HeaderValueNotUtf8 {
                            offset: ty_offset + 3,
                            source,
                        }
                    })?;
                    HeaderValue::String(text.to_owned())
                }
            }
            value_type => {
                return Err(ParseError::UnsupportedHeaderType {
                    value_type,
                    offset: ty_offset,
                })
            }
        };
        result.insert(name, value);
    }
    Ok(result)
}

/// Helper for synthesizing well-formed fixtures.
#[derive(Debug, Default)]
pub struct MessageBuilder {
    headers: Vec<(String, HeaderValue)>,
    payload: Bytes,
}

impl MessageBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn header_string(mut self, name: &str, value: &str) -> Self {
        self.headers
            .push((name.to_string(), HeaderValue::String(value.to_string())));
        self
    }

    pub fn header_bytes(mut self, name: &str, value: Bytes) -> Self {
        self.headers
            .push((name.to_string(), HeaderValue::Bytes(value)));
        self
    }

    pub fn payload(mut self, payload: Bytes) -> Self {
        self.payload = payload;
        self
    }

    /// Build a synthetic message. Use try_build for dynamically sized fixture data.
    pub fn build(self) -> Bytes {
        self.try_build()
            .expect("EventStream fixture length exceeds its wire field")
    }

    /// Refuse oversized headers rather than truncating their encoded lengths.
    pub fn try_build(self) -> Option<Bytes> {
        let mut raw = BytesMut::new();
        for (name, value) in self.headers {
            let (tag, data) = match &value {
                HeaderValue::String(s) => (7, s.as_bytes()),
                HeaderValue::Bytes(b) => (6, b.as_ref()),
            };
            raw.extend_from_slice(&[u8::try_from(name.len()).ok()?]);
            raw.extend_from_slice(name.as_bytes());
            raw.extend_from_slice(&[tag]);
            raw.extend_from_slice(&u16::try_from(data.len()).ok()?.to_be_bytes());
            raw.extend_from_slice(data);
        }
        let total = 16usize
            .checked_add(raw.len())?
            .checked_add(self.payload.len())?;
        let total = u32::try_from(total).ok()?;
        let mut out = BytesMut::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
        out.extend_from_slice(&crc32fast::hash(&out).to_be_bytes());
        out.extend_from_slice(&raw);
        out.extend_from_slice(&self.payload);
        out.extend_from_slice(&crc32fast::hash(&out).to_be_bytes());
        Some(out.freeze())
    }
}

/// Build a minimal synthetic `chunk` carrying literal JSON. This fixture
/// does not encode or decode any other provider-specific payload wrapper.
pub fn build_chunk_message(payload_json: &str) -> Bytes {
    MessageBuilder::new()
        .header_string(":event-type", "chunk")
        .header_string(":content-type", "application/json")
        .header_string(":message-type", "event")
        .payload(Bytes::copy_from_slice(payload_json.as_bytes()))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_overflow_is_not_silently_wrapped() {
        assert!(MessageBuilder::new()
            .header_string(&"x".repeat(256), "ok")
            .try_build()
            .is_none());
        assert!(MessageBuilder::new()
            .header_string("x", &"a".repeat(65536))
            .try_build()
            .is_none());
        let wire = MessageBuilder::new()
            .header_string("x", &"a".repeat(65535))
            .try_build()
            .unwrap();
        assert_eq!(
            parse(&wire).unwrap().headers["x"].as_str().unwrap().len(),
            65535
        );
    }
    #[test]
    fn round_trip_single_message() {
        let bytes = build_chunk_message(r#"{"type":"message_start","message":{"id":"msg_a"}}"#);
        let mut parser = EventStreamParser::new();
        parser.push(&bytes);
        let msg = parser.next_message().unwrap().unwrap();
        assert_eq!(msg.event_type(), Some("chunk"));
        assert_eq!(msg.message_type(), Some("event"));
        let payload_str = std::str::from_utf8(&msg.payload).unwrap();
        assert!(payload_str.starts_with(r#"{"type":"message_start""#));
        assert!(parser.next_message().unwrap().is_none());
    }

    #[test]
    fn round_trip_multi_message_one_chunk() {
        let mut combined = BytesMut::new();
        combined.extend_from_slice(&build_chunk_message(r#"{"a":1}"#));
        combined.extend_from_slice(&build_chunk_message(r#"{"b":2}"#));
        let mut parser = EventStreamParser::new();
        parser.push(&combined);
        let m1 = parser.next_message().unwrap().unwrap();
        let m2 = parser.next_message().unwrap().unwrap();
        assert_eq!(std::str::from_utf8(&m1.payload).unwrap(), r#"{"a":1}"#);
        assert_eq!(std::str::from_utf8(&m2.payload).unwrap(), r#"{"b":2}"#);
        assert!(parser.next_message().unwrap().is_none());
    }

    #[test]
    fn one_byte_at_a_time_no_loss() {
        // Drip-feed a complete message one byte at a time. Parser
        // must yield exactly one message at the very end.
        let bytes = build_chunk_message(r#"{"type":"message_stop"}"#);
        let mut parser = EventStreamParser::new();
        for b in bytes.iter() {
            parser.push(std::slice::from_ref(b));
            // For all but the last byte, no message yet.
        }
        let msg = parser.next_message().unwrap().unwrap();
        assert_eq!(
            std::str::from_utf8(&msg.payload).unwrap(),
            r#"{"type":"message_stop"}"#,
        );
    }

    #[test]
    fn prelude_crc_mismatch_loud() {
        // Build a valid message, then corrupt the prelude CRC.
        let mut bytes: Vec<u8> = build_chunk_message(r#"{"x":1}"#).to_vec();
        bytes[8] ^= 0xff;
        let mut parser = EventStreamParser::new();
        parser.push(&bytes);
        let err = parser.next_message().unwrap_err();
        assert!(
            matches!(err, ParseError::PreludeCrcMismatch { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn message_crc_mismatch_loud() {
        let mut bytes: Vec<u8> = build_chunk_message(r#"{"y":2}"#).to_vec();
        // Corrupt the trailing CRC (last 4 bytes).
        let n = bytes.len();
        bytes[n - 1] ^= 0xff;
        let mut parser = EventStreamParser::new();
        parser.push(&bytes);
        let err = parser.next_message().unwrap_err();
        assert!(
            matches!(err, ParseError::MessageCrcMismatch { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn implausible_lengths_loud() {
        // Forge a prelude where total < headers + 12 + 4. Caller never
        // gets a chance to even compute the CRC.
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&8u32.to_be_bytes()); // total = 8 (impossible)
        bytes.extend_from_slice(&0u32.to_be_bytes()); // headers = 0
        bytes.extend_from_slice(&0u32.to_be_bytes()); // bogus crc
        let mut parser = EventStreamParser::new();
        parser.push(&bytes);
        let err = parser.next_message().unwrap_err();
        assert!(
            matches!(err, ParseError::ImplausiblePreludeLengths { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn message_too_large_loud() {
        // Forge a prelude with an enormous total_length and observe
        // the cap rejection (we never even allocate the payload).
        let mut bytes = BytesMut::new();
        bytes.extend_from_slice(&(64u32 * 1024 * 1024).to_be_bytes()); // 64 MiB
        bytes.extend_from_slice(&0u32.to_be_bytes());
        let valid_crc = crc32fast::hash(&bytes[0..8]);
        bytes.extend_from_slice(&valid_crc.to_be_bytes());
        let mut parser = EventStreamParser::new().with_max_message_bytes(32 * 1024 * 1024);
        parser.push(&bytes);
        let err = parser.next_message().unwrap_err();
        assert!(
            matches!(err, ParseError::MessageTooLarge { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn crc_validation_off_accepts_corrupt_prelude() {
        // With CrcValidation::No, prelude+message CRCs are ignored.
        let mut bytes: Vec<u8> = build_chunk_message(r#"{"a":3}"#).to_vec();
        bytes[8] ^= 0xff; // corrupt prelude crc
        let n = bytes.len();
        bytes[n - 1] ^= 0xff; // corrupt message crc
        let mut parser = EventStreamParser::new().with_crc_validation(CrcValidation::No);
        parser.push(&bytes);
        let msg = parser.next_message().unwrap().unwrap();
        assert_eq!(std::str::from_utf8(&msg.payload).unwrap(), r#"{"a":3}"#);
    }

    #[test]
    fn header_bytes_round_trip() {
        let payload_bytes = Bytes::from_static(b"\x01\x02\x03");
        let bytes = MessageBuilder::new()
            .header_string(":event-type", "chunk")
            .header_bytes(":custom-bytes", payload_bytes.clone())
            .payload(Bytes::from_static(b"{}"))
            .build();
        let parsed = parse(&bytes).unwrap();
        match parsed.headers.get(":custom-bytes").unwrap() {
            HeaderValue::Bytes(b) => assert_eq!(b, &payload_bytes),
            _ => panic!("expected bytes header"),
        }
    }

    #[test]
    fn parse_one_shot_helper() {
        let bytes = build_chunk_message(r#"{"k":"v"}"#);
        let m = parse(&bytes).unwrap();
        assert_eq!(m.event_type(), Some("chunk"));
    }

    #[test]
    fn parse_one_shot_returns_err_on_partial() {
        // 4 bytes only — never enough for a prelude.
        let bytes = vec![0u8, 0, 0, 8];
        let err = parse(&bytes).unwrap_err();
        assert!(matches!(err, ParseError::ImplausiblePreludeLengths { .. }));
    }

    #[test]
    fn empty_buffer_yields_none() {
        let mut parser = EventStreamParser::new();
        assert!(parser.next_message().unwrap().is_none());
    }
}
