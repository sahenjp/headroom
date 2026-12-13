//! Synthetic differential inputs for the public EventStream parser and SSE translator.
//! No proxy, credential provider, external process or network is used.
use crate::bedrock::eventstream::*;
use crate::bedrock::eventstream_to_sse::*;
use bytes::Bytes;
use std::collections::BTreeMap;
use std::io::Write;

fn custom(headers: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend(((headers.len() + payload.len() + 16) as u32).to_be_bytes());
    v.extend((headers.len() as u32).to_be_bytes());
    v.extend(crc32fast::hash(&v).to_be_bytes());
    v.extend(headers);
    v.extend(payload);
    v.extend(crc32fast::hash(&v).to_be_bytes());
    v
}
fn normalized(m: EventStreamMessage) -> String {
    let h: BTreeMap<_, _> = m.headers.iter().collect();
    format!(
        "{h:?} {:?} {:?} {:?}",
        m.payload,
        m.event_type(),
        m.message_type()
    )
}
fn translated(m: &EventStreamMessage, mode: OutputMode) -> String {
    match translate_message(m, mode) {
        Ok(TranslateOutcome::Emit(data)) => format!("emit:{data:?}"),
        Ok(TranslateOutcome::Skip { event_type }) => format!("skip:{event_type}"),
        Err(TranslateError::MissingEventType) => "absent".into(),
        Err(TranslateError::UpstreamException { .. }) => "exception".into(),
        #[allow(unreachable_patterns)]
        Err(_) => "nonportable".into(),
    }
}
fn drain(parser: &mut EventStreamParser) -> String {
    let mut result = String::new();
    loop {
        match parser.next_message() {
            Ok(Some(m)) => result.push_str(&normalized(m)),
            Ok(None) => break,
            Err(e) => {
                result.push_str(&format!("error:{e:?}"));
                break;
            }
        }
    }
    format!("{result}#{}", parser.buffered_len())
}
pub fn run() {
    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    let mut emit = |section: &str, line: String| writeln!(output, "{section}\t{line}").unwrap();
    let mut corpus = vec![];
    for kind in [
        "chunk",
        "messageStart",
        "contentBlockStart",
        "contentBlockDelta",
        "contentBlockStop",
        "messageStop",
        "metadata",
        "heartbeat",
        "UNKNOWN",
        "",
    ] {
        for payload in [
            r#"{"type":"message_start","value":1}"#,
            r#"{"type":"content_block_delta","text":"京都 🗾"}"#,
            r#"{"no_type":"no kind","type":null}"#,
            r#"{"type":12}"#,
            "not-json",
            "",
            "[1,2,3]",
            r#"{"type":"message_stop"}"#,
        ] {
            let wire = MessageBuilder::new()
                .header_string(":Event-Type", kind)
                .header_string(":message-type", "event")
                .header_bytes("opaque", Bytes::from_static(&[0, 1, 200, 255]))
                .payload(Bytes::copy_from_slice(payload.as_bytes()))
                .build();
            emit("builder", format!("{wire:?}"));
            let msg = parse(&wire).unwrap();
            for mode in [OutputMode::EventStream, OutputMode::Sse] {
                emit("translate", translated(&msg, mode));
            }
            for i in 0..=wire.len() {
                let mut parser = EventStreamParser::new();
                parser.push(&wire[..i]);
                let a = drain(&mut parser);
                parser.push(&[]);
                parser.push(&wire[i..]);
                let b = drain(&mut parser);
                emit("split", format!("{i}:{a} {b}"));
            }
            corpus.push(wire);
        }
    }
    for flow in [1, 2, 7, 12, 61, 80, 599, 1024, 4096, 65535] {
        let wire = corpus.concat();
        let mut parser = EventStreamParser::new();
        for chunk in wire.chunks(flow) {
            parser.push(chunk);
            emit("batch", drain(&mut parser));
        }
        assert_eq!(parser.buffered_len(), 0);
    }
    for name in ["exception", "error", "event", ""] {
        let mut builder = MessageBuilder::new().payload(Bytes::from_static(b"synthetic exception"));
        if !name.is_empty() {
            builder = builder.header_string(":message-type", name);
        }
        let msg = parse(&builder.build()).unwrap();
        emit("event_kind", translated(&msg, OutputMode::Sse));
    }
    let wire = build_chunk_message(r#"{"type":"ping"}"#);
    for i in 0..wire.len() {
        let mut bytes = wire.to_vec();
        bytes[i] ^= 1;
        for crc in [CrcValidation::Yes, CrcValidation::No] {
            let mut parser = EventStreamParser::new().with_crc_validation(crc);
            parser.push(&bytes);
            emit("crc", drain(&mut parser));
        }
    }
    for cap in [
        0,
        1,
        11,
        12,
        15,
        16,
        17,
        24,
        40,
        wire.len() - 1,
        wire.len(),
        wire.len() + 1,
        usize::MAX,
    ] {
        let mut p = EventStreamParser::new().with_max_message_bytes(cap);
        p.push(&wire);
        emit("limits", drain(&mut p));
    }
    for kind in 0u8..=10 {
        let mut h = vec![1, b'A', kind];
        if matches!(kind, 6 | 7) {
            h.extend([0, 4]);
        }
        h.extend(b"abcdefghijklmnop");
        for i in 0..=h.len() {
            let raw = custom(&h[..i], b"entry");
            emit("header", format!("{:?}", parse(&raw).map(normalized)));
        }
    }
    for h in [
        vec![2, 0xff, 0xff],
        vec![0, 255],
        vec![1, 97, 7, 0, 1, 0xff],
        vec![1, 97, 1, 1, 65, 0],
        vec![1, 97, 0, 1, 97, 1],
        vec![1, 97, 4],
        vec![0, 7, 0, 0],
    ] {
        let mut p = EventStreamParser::new();
        p.push(&custom(&h, b"OK"));
        p.push(&wire);
        emit("odd", drain(&mut p));
        emit("after", drain(&mut p));
    }
    for i in 0..=wire.len() {
        emit("prefix", format!("{:?}", parse(&wire[..i]).map(normalized)));
    }
    for raw in [
        "",
        "application/json",
        "*/*",
        "text/event-stream",
        "application/vnd.amazon.eventstream",
        "APPLICATION/VND.AMAZON.EVENTSTREAM;q=0",
        "text/event-stream, application/vnd.amazon.eventstream; version=2",
        "custom/event",
    ] {
        let mut h = http::HeaderMap::new();
        h.insert("accept", raw.parse().unwrap());
        for names in [
            vec!["custom/event".to_owned()],
            OutputMode::default_eventstream_accept_values(),
        ] {
            emit(
                "negotiation",
                format!("{:?}", OutputMode::from_accept(&h, &names)),
            );
        }
    }
    for raw in ["short", "日本語京都府", ""] {
        for n in [1, 2, 3, 4, 5, 10, 20, 70] {
            emit(
                "header_preview",
                header_value_preview(&HeaderValue::String(raw.repeat(n))),
            );
        }
    }
    emit(
        "header_preview",
        header_value_preview(&HeaderValue::Bytes(Bytes::from_static(&[1, 2]))),
    );
}
