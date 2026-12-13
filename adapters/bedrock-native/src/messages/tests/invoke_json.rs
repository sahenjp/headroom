//! Local-only tests of the signed /model route. No Messages selector.
use super::*;
use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue as Field, Message};
use futures_util::StreamExt;

const REQUEST: &str = r#"{"anthropic_version":"bedrock-2023-05-31","max_tokens":2,"messages":[{"role":"user","content":"test"}]}"#;
const SSE: &str = "text/event-stream";
const INNER: &str = "x-amzn-bedrock-content-type";

fn frame(payload: &[u8], duplicate: bool) -> Vec<u8> {
    let mut h = vec![
        Header::new(":message-type", Field::String("event".into())),
        Header::new(":event-type", Field::String("chunk".into())),
        Header::new(":content-type", Field::String("application/json".into())),
    ];
    if duplicate {
        h.push(Header::new(":event-type", Field::String("chunk".into())));
    }
    let mut raw = Vec::new();
    let msg = Message::new_from_parts(h, Bytes::copy_from_slice(payload));
    write_message_to(&msg, &mut raw).unwrap();
    raw
}

fn wrapped(payload: &[u8]) -> Vec<u8> {
    let envelope = json!({"bytes":STANDARD.encode(payload)});
    frame(envelope.to_string().as_bytes(), false)
}

fn reply(body: Body) -> Response {
    Response::builder()
        .header("content-type", eventstream::BINARY)
        .header(INNER, "application/json")
        .body(body)
        .unwrap()
}

fn request_to(http: &reqwest::Client, base: &str, accept: &str) -> reqwest::RequestBuilder {
    http.post(format!("{base}/model/{SONNET}/invoke-with-response-stream"))
        .header(AUTH, TOKEN)
        .header("content-type", "application/json")
        .header("accept", accept)
        .header("x-amzn-bedrock-accept", "application/json")
        .body(REQUEST)
}

#[tokio::test]
async fn documented_headers_or_original_bytes() {
    let wire = wrapped(br#"{"completion":"ok"}"#);
    let mut responses = vec![reply(Body::from(wire.clone()))];
    for (header, value) in [
        (INNER, "application/json"),
        ("content-type", eventstream::BINARY),
        ("content-encoding", "identity"),
        ("content-digest", "synthetic"),
        ("cache-control", "no-transform"),
    ] {
        let mut r = reply(Body::from(wire.clone()));
        r.headers_mut().append(header, value.parse().unwrap());
        responses.push(r);
    }
    let mut non_json = reply(Body::from(wire.clone()));
    non_json
        .headers_mut()
        .insert(INNER, "audio/wav".parse().unwrap());
    responses.push(non_json);
    let mut missing = reply(Body::from(wire.clone()));
    missing.headers_mut().remove(INNER);
    responses.push(missing);
    let mut bad = reply(Body::from(wire.clone()));
    *bad.status_mut() = StatusCode::BAD_REQUEST;
    responses.push(bad);
    let n = responses.len();
    let mut t = Test::start(false, responses).await;
    for index in 0..n {
        let r = request_to(&t.http, &t.url, SSE).send().await.unwrap();
        assert_eq!(r.status().is_success(), index + 1 < n);
        if index == 0 {
            assert_eq!(r.headers()["content-type"], SSE);
            assert!(!r.headers().contains_key("content-length"));
            assert_eq!(r.bytes().await.unwrap(), "data: {\"completion\":\"ok\"}\n\n");
        } else {
            assert_eq!(r.headers()["content-type"], eventstream::BINARY);
            assert_eq!(r.bytes().await.unwrap(), wire);
        }
        t.signed_request(&format!("/model/{SONNET}/invoke-with-response-stream"), true);
    }
    assert!(t.requests.try_recv().is_err());
}

#[tokio::test]
async fn strict_stream_rejects_ambiguous_or_corrupt_parts_once() {
    let first = wrapped(br#"{"type":"ping"}"#);
    let tail = wrapped(br#"{"type":"message_stop"}"#);
    let mut bad_crc = tail.clone();
    *bad_crc.last_mut().unwrap() ^= 1;
    let almost = tail[..tail.len() - 1].to_vec();
    let mut oversized = vec![b' '; 1_000_001];
    oversized[0] = b'0';
    let broken = [
        frame(br#"{"bytes":"e30=","b\u0079tes":"e30="}"#, false),
        frame(br#"{"bytes":"e30="}"#, true),
        frame(br#"{"bytes":"e30=","extra":1}"#, false),
        frame(br#"{"bytes":"!"}"#, false),
        frame(br#"["e30="]"#, false),
        frame(br#"{"type":"incompatible"}"#, false),
        wrapped(b"not-json-private-diagnostic"),
        wrapped(&oversized),
        encode("exception", b"private-diagnostic"),
        bad_crc,
        almost,
    ];
    let n = broken.len();
    let mut responses = vec![reply(Body::from(wrapped(&oversized[..1_000_000])))];
    for bad in broken {
        let mut wire = first.clone();
        wire.extend_from_slice(&bad);
        // A partial frame needs actual EOF, not a suffix that changes its CRC.
        if responses.len() < n {
            wire.extend_from_slice(&tail);
        }
        responses.push(reply(Body::from(wire)));
    }
    let mut t = Test::start(false, responses).await;
    let r = request_to(&t.http, &t.url, SSE).send().await.unwrap();
    let out = r.bytes().await.unwrap();
    assert_eq!(out.len(), 1_000_008);
    assert!(out.starts_with(b"data: 0 ") && out.ends_with(b"\n\n"));
    t.signed_request(&format!("/model/{SONNET}/invoke-with-response-stream"), true);
    for _ in 0..n {
        let r = request_to(&t.http, &t.url, SSE).send().await.unwrap();
        let s = r.text().await.unwrap();
        assert!(s.starts_with("event: ping\ndata: {\"type\":\"ping\"}\n\nevent: error\n"));
        assert_eq!(s.matches("event: error\n").count(), 1);
        assert!(!s.contains("message_stop") && !s.contains("private-diagnostic"));
        t.signed_request(&format!("/model/{SONNET}/invoke-with-response-stream"), true);
    }
    assert_eq!(t.stats().await["failed"], n as u64);
    assert!(t.requests.try_recv().is_err());
}

// The mock will not send the second frame until the CLI client has received
// the first, so collecting a fixed-length buffer or sleeping cannot pass.
#[tokio::test]
#[ignore = "set HEADROOM_TEST_PROXY_BINARY to a trusted local headroom CLI"]
async fn cli_first_frame_before_corrupt_tail_and_binary_identity() {
    use tokio::time::timeout;

    // Independent Smithy wire image: a JSON PayloadPart containing {"type":"ping"}.
    // Both CRCs and the wrapped payload are fixed, not produced by our encoder.
    let first = hex::decode(concat!(
        "0000007b0000004b0a2e96af0d3a6d6573736167652d74797065070005657665",
        "6e740b3a6576656e742d747970650700056368756e6b0d3a636f6e74656e742d",
        "747970650700106170706c69636174696f6e2f6a736f6e7b226279746573223a",
        "2265794a306558426c496a6f6963476c755a794a39227d3bea0f10",
    ))
    .unwrap();
    let mut tail = wrapped(br#"{"type":"message_stop"}"#);
    *tail.last_mut().unwrap() ^= 1;
    let raw = [first.as_slice(), tail.as_slice()].concat();
    let (release, blocked) = tokio::sync::oneshot::channel::<()>();
    let prefix = stream::iter(
        first
            .chunks(5)
            .map(|b| Ok::<_, std::io::Error>(Bytes::copy_from_slice(b)))
            .collect::<Vec<_>>(),
    );
    let late = stream::once(async move {
        blocked.await.unwrap();
        Ok::<_, std::io::Error>(Bytes::from(tail))
    });
    let responses = vec![
        reply(Body::from_stream(prefix.chain(late))),
        reply(Body::from(raw.clone())),
        reply(Body::from(frame(
            br#"{"bytes":"e30=","b\u0079tes":"e30="}"#,
            false,
        ))),
    ];
    let mut t = Test::start(false, responses).await;
    let (_proxy, addr, token) = launch_proxy(&t).await;
    let url = format!("http://{addr}");
    assert!(addr.ip().is_loopback());
    assert_ne!(token, TOKEN);
    let denied = request_to(&t.http, &url, SSE)
        .header("x-headroom-token", "invalid-synthetic-listener")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let denied = t
        .http
        .post(format!("{url}/model/{SONNET}/invoke-with-response-stream"))
        .header("x-headroom-token", token)
        .header(AUTH, "invalid-synthetic-gateway")
        .header("content-type", "application/json")
        .header("accept", SSE)
        .header("x-amzn-bedrock-accept", "application/json")
        .body(REQUEST)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert!(t.requests.try_recv().is_err());
    let mut r = timeout(Duration::from_secs(5), async {
        let mut result = request_to(&t.http, &url, SSE)
            .header("x-headroom-token", token)
            .header("x-amz-security-token", "discard-this-synthetic-value")
            .header("cookie", "discard-this-synthetic-value")
            .header("x-api-key", "discard-this-synthetic-value")
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(result.headers()["content-type"], SSE);
        assert!(!result.headers().contains_key("content-length"));
        let mut got = Vec::new();
        while !got.ends_with(b"\n\n") {
            got.extend_from_slice(&result.chunk().await.unwrap().unwrap());
            assert!(got.len() <= 1024);
        }
        assert_eq!(got.as_slice(), b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
        result
    })
    .await
    .expect("SSE prefix blocked on the rest of the upstream stream");
    let route = format!("/model/{SONNET}/invoke-with-response-stream");
    // Check the exact signed wire bytes, not JSON reserialization.
    let (parts, signed) = t.requests.try_recv().unwrap();
    assert_eq!(parts.method, Method::POST);
    assert_eq!(parts.uri.to_string(), route);
    assert_eq!(signed.as_ref(), REQUEST.as_bytes());
    let h = parts.headers;
    assert_eq!(h["accept"], eventstream::BINARY);
    assert_eq!(h["content-type"], "application/json");
    assert_eq!(h["x-amzn-bedrock-accept"], "application/json");
    assert_eq!(h["x-amz-security-token"], "synthetic-session");
    assert_eq!(
        h["x-amz-content-sha256"],
        hex::encode(Sha256::digest(&signed))
    );
    assert!(h["authorization"]
        .to_str()
        .unwrap()
        .starts_with("AWS4-HMAC-SHA256 Credential=SYNTHETIC/"));
    for key in [AUTH, "x-headroom-token", "cookie", "x-api-key"] {
        assert!(!h.contains_key(key));
    }
    assert!(t.requests.try_recv().is_err());
    release.send(()).unwrap();
    let mut suffix = Vec::new();
    while let Some(chunk) = r.chunk().await.unwrap() {
        suffix.extend_from_slice(&chunk);
        assert!(suffix.len() <= 1024);
    }
    let suffix = std::str::from_utf8(&suffix).unwrap();
    assert!(
        suffix.starts_with("event: error\n") && suffix.contains("bedrock_eventstream_crc_mismatch")
    );
    assert_eq!(suffix.matches("event: error\n").count(), 1);
    assert!(!suffix.contains("message_stop"));
    let raw_response = request_to(&t.http, &url, eventstream::BINARY)
        .header("x-headroom-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(raw_response.headers()["content-type"], eventstream::BINARY);
    assert_eq!(raw_response.bytes().await.unwrap(), raw);
    t.signed_request(&route, true);
    let ambiguous = request_to(&t.http, &url, SSE)
        .header("x-headroom-token", token)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(ambiguous.starts_with("event: error\n"));
    assert!(ambiguous.contains("bedrock_eventstream_parse_failed"));
    assert!(!ambiguous.contains("e30="));
    t.signed_request(&route, true);
    assert!(t.requests.try_recv().is_err());
}
