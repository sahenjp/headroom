//! Optional EventStream validation for the existing fixed HTTP relay.
//! No provider selection, credential handling, signing, or frame rewriting.
use super::{error_response, HeaderMap, Method, Response, StatusCode};
use crate::bedrock::EventStreamParser;
use axum::body::Body;
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt};
use std::io;

pub(super) fn selected(method: &Method, path: &str) -> bool {
    let Some((model, action)) = path.strip_prefix("/model/").and_then(|p| p.rsplit_once('/'))
    else {
        return false;
    };
    *method == Method::POST
        && !model.is_empty()
        && matches!(action, "invoke-with-response-stream" | "converse-stream")
}

fn binary(headers: &HeaderMap) -> bool {
    let values = headers.get_all("content-type");
    let mut types = values.iter();
    let media = types
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next());
    let values = headers.get_all("content-encoding");
    let mut encodings = values.iter();
    media.is_some_and(|v| {
        v.trim()
            .eq_ignore_ascii_case("application/vnd.amazon.eventstream")
    }) && types.next().is_none()
        && encodings
            .next()
            .is_none_or(|v| v.as_bytes().eq_ignore_ascii_case(b"identity"))
        && encodings.next().is_none()
        && !headers.contains_key("content-range")
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Bedrock EventStream")
}

// Forward complete original frames, not reconstructed headers or payloads.
// Drain before reading again. Copy at most a bounded frame into the parser
// even if one transport chunk contains many concatenated events.
fn checked<S, E>(source: S, body_limit: usize) -> impl Stream<Item = io::Result<Bytes>>
where
    S: Stream<Item = Result<Bytes, E>>,
{
    let cap = body_limit.min(32 * 1024 * 1024);
    let parser = EventStreamParser::new().with_max_message_bytes(cap);
    stream::try_unfold(
        (Box::pin(source), parser, Bytes::new()),
        move |(mut source, mut parser, mut pending)| async move {
            loop {
                if let Some((frame, _)) = parser.next_frame().map_err(|_| invalid())? {
                    return Ok(Some((frame, (source, parser, pending))));
                }
                if pending.is_empty() {
                    match source.next().await {
                        Some(Ok(chunk)) => pending = chunk,
                        Some(Err(_)) => return Err(invalid()),
                        None if parser.buffered_len() == 0 => return Ok(None),
                        None => return Err(invalid()),
                    }
                }
                if pending.is_empty() {
                    continue;
                }
                let count = pending.len().min(16 * 1024).min(cap - parser.buffered_len());
                if count == 0 {
                    return Err(invalid());
                }
                parser.push(&pending.split_to(count));
            }
        },
    )
}

pub(super) async fn relay(upstream: reqwest::Response, limit: usize) -> Response {
    let status = upstream.status();
    let headers = upstream.headers().clone();
    let reject = || error_response(StatusCode::BAD_GATEWAY, "invalid Bedrock EventStream");
    if status != StatusCode::OK || !binary(&headers) {
        return reject();
    }

    // Reject an empty or invalid first frame before committing HTTP headers.
    // After that, a late CRC, transport, or truncation error aborts the body.
    let mut frames = Box::pin(checked(upstream.bytes_stream(), limit));
    let Some(Ok(first)) = frames.next().await else {
        return reject();
    };
    let mut out = Response::new(Body::from_stream(stream::iter([Ok(first)]).chain(frames)));
    *out.status_mut() = status;
    super::super::copy_response_headers(&mut out, &headers);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bedrock::eventstream::build_chunk_message;

    #[test]
    fn only_binary_bedrock_streaming_posts_are_selected() {
        for suffix in ["invoke-with-response-stream", "converse-stream"] {
            let path = format!("/model/demo%2Fregion/{suffix}");
            assert!(selected(&Method::POST, &path));
            assert!(!selected(&Method::GET, &path));
        }
        for path in ["/model/demo/invoke", "/model/demo/converse", "/v1/responses"] {
            assert!(!selected(&Method::POST, path));
        }
        let mut h = HeaderMap::new();
        assert!(!binary(&h));
        h.insert("content-type", "text/event-stream".parse().unwrap());
        assert!(!binary(&h));
        h.insert(
            "content-type",
            "Application/Vnd.Amazon.Eventstream; v=1".parse().unwrap(),
        );
        assert!(binary(&h));
        h.insert("content-encoding", "gzip".parse().unwrap());
        assert!(!binary(&h));
        h.insert("content-encoding", "identity".parse().unwrap());
        assert!(binary(&h));
        h.append(
            "content-type",
            "application/vnd.amazon.eventstream".parse().unwrap(),
        );
        assert!(!binary(&h));
    }

    #[tokio::test]
    async fn complete_binary_frames_survive_fragmentation_and_coalescing() {
        let first = build_chunk_message("one");
        let second = build_chunk_message("two");
        let wire = [first.as_ref(), second.as_ref()].concat();
        for cut in 0..=wire.len() {
            let source = stream::iter([
                Ok::<_, ()>(Bytes::copy_from_slice(&wire[..cut])),
                Ok(Bytes::copy_from_slice(&wire[cut..])),
            ]);
            let mut stream = Box::pin(checked(source, first.len()));
            assert_eq!(stream.next().await.unwrap().unwrap(), first);
            assert_eq!(stream.next().await.unwrap().unwrap(), second);
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn incomplete_or_corrupt_binary_frames_are_never_emitted() {
        let good = build_chunk_message("intact");
        for index in [0, 8, 12, good.len() - 1, good.len()] {
            let mut broken = good.to_vec();
            if index == broken.len() {
                broken.pop();
            } else {
                broken[index] ^= 1;
            }
            let wire = [good.as_ref(), &broken].concat();
            let source = stream::iter([Ok::<_, ()>(Bytes::from(wire))]);
            let mut frames = Box::pin(checked(source, good.len() * 2));
            assert_eq!(frames.next().await.unwrap().unwrap(), good);
            assert!(frames.next().await.unwrap().is_err());
        }
        let source = stream::iter([Ok::<_, ()>(good.clone())]);
        let mut frames = Box::pin(checked(source, good.len() - 1));
        assert!(frames.next().await.unwrap().is_err());
        let source = stream::iter([Ok(good.slice(..10)), Err(())]);
        let mut frames = Box::pin(checked(source, good.len()));
        assert!(frames.next().await.unwrap().is_err());
    }
}
