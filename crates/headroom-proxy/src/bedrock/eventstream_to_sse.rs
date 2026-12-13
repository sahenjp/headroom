// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../../NOTICE and ../../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom v0.46.0 (af9f752). See NOTICE for changes.
//! Frame conversion for direct library callers. No logging, external
//! calls or route installation. Upstream exception text is redacted.
use crate::bedrock::eventstream::{EventStreamMessage, HeaderValue};
use axum::http::{self, HeaderMap};
use bytes::{Bytes, BytesMut};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    EventStream,
    Sse,
}

impl OutputMode {
    pub fn default_eventstream_accept_values() -> Vec<String> {
        vec!["application/vnd.amazon.eventstream".to_string()]
    }

    pub fn from_accept(headers: &HeaderMap, eventstream_accept_values: &[String]) -> OutputMode {
        let accept_raw = match headers
            .get(http::header::ACCEPT)
            .and_then(|v| v.to_str().ok())
        {
            Some(v) => v,
            None => return OutputMode::Sse,
        };
        for token in accept_raw.split(',') {
            let media_type = token.split(';').next().unwrap_or("").trim();
            for candidate in eventstream_accept_values {
                if media_type.eq_ignore_ascii_case(candidate) {
                    return OutputMode::EventStream;
                }
            }
        }
        OutputMode::Sse
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslateOutcome {
    Emit(Bytes),
    Skip { event_type: String },
}

#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    #[error("Bedrock stream emitted exception: {payload_preview}")]
    UpstreamException { payload_preview: String },
    #[error("Bedrock message missing required `:event-type` header")]
    MissingEventType,
    #[error("unsafe SSE control or raw line break")]
    UnsafeSse,
}

pub fn translate_message(
    message: &EventStreamMessage,
    mode: OutputMode,
) -> Result<TranslateOutcome, TranslateError> {
    if message.message_type() == Some("exception") {
        return Err(TranslateError::UpstreamException {
            payload_preview: "[redacted]".into(),
        });
    }
    let event = message
        .event_type()
        .ok_or(TranslateError::MissingEventType)?;
    if mode == OutputMode::EventStream
        || !matches!(
            event,
            "chunk"
                | "messageStart"
                | "contentBlockStart"
                | "contentBlockDelta"
                | "contentBlockStop"
                | "messageStop"
                | "metadata"
        )
    {
        return Ok(TranslateOutcome::Skip {
            event_type: event.into(),
        });
    }
    let payload = &message.payload;
    if payload.contains(&13) || payload.contains(&10) {
        return Err(TranslateError::UnsafeSse);
    }
    let json = serde_json::from_slice::<serde_json::Value>(payload).ok();
    let name = json.as_ref().and_then(|v| v.get("type")?.as_str());
    let mut buf = BytesMut::with_capacity(payload.len() + name.map_or(0, |n| n.len() + 8) + 8);
    if let Some(name) = name {
        if name.chars().any(char::is_control) {
            return Err(TranslateError::UnsafeSse);
        }
        buf.extend_from_slice(b"event: ");
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(b"\n");
    }
    buf.extend_from_slice(b"data: ");
    buf.extend_from_slice(payload);
    buf.extend_from_slice(b"\n\n");
    Ok(TranslateOutcome::Emit(buf.freeze()))
}

/// Explicit formatter only. Its result may be sensitive; never log arbitrary fields.
pub fn header_value_preview(v: &HeaderValue) -> String {
    match v {
        HeaderValue::String(s) => {
            if s.len() <= 64 {
                s.clone()
            } else {
                // Walk back from byte 64 to the last char boundary so we don't
                // split a multi-byte codepoint. UTF-8 chars are at most 4 bytes,
                // so this loop runs at most 3 times.
                // (`str::floor_char_boundary` would do this in one call but it
                // was only stabilised in Rust 1.91; this workspace targets Rust 1.89.)
                let mut end = 64;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}…", &s[..end])
            }
        }
        HeaderValue::Bytes(b) => format!("[{} bytes]", b.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bedrock::eventstream::{build_chunk_message, parse};
    use axum::http::HeaderMap;

    #[test]
    fn controls_and_exception_text_are_not_emitted() {
        for text in [r#"{"type":"ignored\nfield"}"#, "data\nanother"] {
            let msg = parse(&build_chunk_message(text)).unwrap();
            assert!(matches!(
                translate_message(&msg, OutputMode::Sse),
                Err(TranslateError::UnsafeSse)
            ));
        }
        let bytes = crate::bedrock::eventstream::MessageBuilder::new()
            .header_string(":message-type", "exception")
            .payload(Bytes::from_static(b"must-not-leak"))
            .build();
        let e = translate_message(&parse(&bytes).unwrap(), OutputMode::Sse).unwrap_err();
        assert!(!format!("{e:?}: {e}").contains("must-not-leak"));
    }
    #[test]
    fn accept_eventstream_selects_passthrough() {
        let mut h = HeaderMap::new();
        h.insert(
            http::header::ACCEPT,
            "application/vnd.amazon.eventstream".parse().unwrap(),
        );
        let mode = OutputMode::from_accept(&h, &OutputMode::default_eventstream_accept_values());
        assert_eq!(mode, OutputMode::EventStream);
    }

    #[test]
    fn accept_eventstream_with_q_param_still_selects_passthrough() {
        // RFC 7231 quality params are stripped before comparison.
        let mut h = HeaderMap::new();
        h.insert(
            http::header::ACCEPT,
            "application/vnd.amazon.eventstream;q=0.9".parse().unwrap(),
        );
        let mode = OutputMode::from_accept(&h, &OutputMode::default_eventstream_accept_values());
        assert_eq!(mode, OutputMode::EventStream);
    }

    #[test]
    fn accept_text_event_stream_selects_sse() {
        let mut h = HeaderMap::new();
        h.insert(http::header::ACCEPT, "text/event-stream".parse().unwrap());
        let mode = OutputMode::from_accept(&h, &OutputMode::default_eventstream_accept_values());
        assert_eq!(mode, OutputMode::Sse);
    }

    #[test]
    fn no_accept_header_defaults_to_sse() {
        let h = HeaderMap::new();
        let mode = OutputMode::from_accept(&h, &OutputMode::default_eventstream_accept_values());
        assert_eq!(mode, OutputMode::Sse);
    }

    #[test]
    fn multi_accept_with_eventstream_among_them_selects_passthrough() {
        let mut h = HeaderMap::new();
        h.insert(
            http::header::ACCEPT,
            "text/html, application/vnd.amazon.eventstream;q=0.9, */*"
                .parse()
                .unwrap(),
        );
        let mode = OutputMode::from_accept(&h, &OutputMode::default_eventstream_accept_values());
        assert_eq!(mode, OutputMode::EventStream);
    }

    #[test]
    fn translate_chunk_to_sse_frame() {
        let json = r#"{"type":"message_start","message":{"id":"msg_abc"}}"#;
        let bytes = build_chunk_message(json);
        let msg = parse(&bytes).unwrap();
        let outcome = translate_message(&msg, OutputMode::Sse).unwrap();
        match outcome {
            TranslateOutcome::Emit(b) => {
                let s = std::str::from_utf8(&b).unwrap();
                // Both event: and data: lines must be present, in
                // Anthropic's documented order.
                assert!(
                    s.starts_with("event: message_start\ndata: "),
                    "expected 'event: message_start' header; got {s}"
                );
                assert!(s.ends_with("\n\n"));
                assert!(s.contains(json));
            }
            other => panic!("expected Emit; got {other:?}"),
        }
    }

    #[test]
    fn translate_chunk_falls_back_on_malformed_payload() {
        // Payload is not valid JSON — translator must still emit a
        // data:-only frame (no event: line) and the byte path must
        // not panic.
        let bytes = build_chunk_message("not json at all");
        let msg = parse(&bytes).unwrap();
        let outcome = translate_message(&msg, OutputMode::Sse).unwrap();
        match outcome {
            TranslateOutcome::Emit(b) => {
                let s = std::str::from_utf8(&b).unwrap();
                assert!(s.starts_with("data: "));
                assert!(s.ends_with("\n\n"));
            }
            other => panic!("expected Emit; got {other:?}"),
        }
    }

    #[test]
    fn translate_exception_message_is_loud() {
        let bytes = crate::bedrock::eventstream::MessageBuilder::new()
            .header_string(":message-type", "exception")
            .header_string(":exception-type", "ThrottlingException")
            .payload(Bytes::from_static(br#"{"message":"slow down"}"#))
            .build();
        let msg = parse(&bytes).unwrap();
        let err = translate_message(&msg, OutputMode::Sse).unwrap_err();
        assert!(matches!(err, TranslateError::UpstreamException { .. }));
    }

    #[test]
    fn translate_unknown_event_type_skips() {
        let bytes = crate::bedrock::eventstream::MessageBuilder::new()
            .header_string(":event-type", "future_unknown_kind")
            .header_string(":message-type", "event")
            .payload(Bytes::from_static(b"{}"))
            .build();
        let msg = parse(&bytes).unwrap();
        let outcome = translate_message(&msg, OutputMode::Sse).unwrap();
        match outcome {
            TranslateOutcome::Skip { event_type } => {
                assert_eq!(event_type, "future_unknown_kind");
            }
            other => panic!("expected Skip; got {other:?}"),
        }
    }

    #[test]
    fn translate_converse_event_to_sse_frame() {
        let bytes = crate::bedrock::eventstream::MessageBuilder::new()
            .header_string(":event-type", "contentBlockDelta")
            .header_string(":message-type", "event")
            .payload(Bytes::from_static(
                br#"{"contentBlockIndex":0,"delta":{"text":"hi"}}"#,
            ))
            .build();
        let msg = parse(&bytes).unwrap();
        let outcome = translate_message(&msg, OutputMode::Sse).unwrap();
        match outcome {
            TranslateOutcome::Emit(b) => {
                let s = std::str::from_utf8(&b).unwrap();
                assert!(s.starts_with("data: "));
                assert!(s.ends_with("\n\n"));
                assert!(s.contains("contentBlockIndex"));
            }
            other => panic!("expected Emit; got {other:?}"),
        }
    }

    #[test]
    fn missing_event_type_is_loud() {
        // A message lacking :event-type must not silently translate.
        let bytes = crate::bedrock::eventstream::MessageBuilder::new()
            .header_string(":message-type", "event")
            .payload(Bytes::from_static(b"{}"))
            .build();
        let msg = parse(&bytes).unwrap();
        let err = translate_message(&msg, OutputMode::Sse).unwrap_err();
        assert!(matches!(err, TranslateError::MissingEventType));
    }

    #[test]
    fn header_value_preview_strings() {
        assert_eq!(
            header_value_preview(&HeaderValue::String("hi".into())),
            "hi"
        );
        assert!(
            header_value_preview(&HeaderValue::Bytes(Bytes::from_static(&[1, 2, 3])))
                .starts_with("[3 bytes")
        );
    }

    #[test]
    fn header_value_preview_truncates_at_char_boundary() {
        // 63 ASCII bytes + a 2-byte UTF-8 char (é = U+00E9) puts a char
        // boundary at byte 63 but NOT at byte 64 — the old `&s[..64]`
        // would panic here. floor_char_boundary(64) must return 63.
        let s = "x".repeat(63) + "éfoo";
        assert!(s.len() > 64);
        let preview = header_value_preview(&HeaderValue::String(s));
        assert!(
            preview.ends_with('…'),
            "expected ellipsis suffix: {preview:?}"
        );
        assert!(
            !preview.contains('é'),
            "must not include the split codepoint"
        );
    }

    #[test]
    fn header_value_preview_exact_boundary_not_truncated() {
        // A string whose UTF-8 length is exactly 64 must not be truncated.
        let s = "x".repeat(64);
        assert_eq!(header_value_preview(&HeaderValue::String(s.clone())), s);
    }
}
