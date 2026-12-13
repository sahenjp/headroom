//! Deliberately narrower than the upstream general header relay. Inputs
//! have already gone through Connection and internal-header filtering.
use super::{one, HeaderMap, HeaderValue};
use axum::http::header;

/// The reference generates a fresh UUIDv4 when the caller omits its ID.
/// Also generate one instead of reflecting a malformed or ambiguous ID.
pub(super) fn request_id(headers: &HeaderMap) -> Option<HeaderValue> {
    if let Some(id) = one(headers, "x-request-id").filter(|v| {
        (1..=128).contains(&v.len())
            && v.as_bytes()
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
    }) {
        return Some(id.clone());
    }
    let mut bytes = [0u8; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    HeaderValue::from_str(&format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
    .ok()
}

fn media_range(item: &str) -> bool {
    let (mime, weight) = match item.split_once(';') {
        None => (item, None),
        Some((mime, weight)) => (mime.trim_end(), Some(weight.trim())),
    };
    if !["text/event-stream", "application/json", "*/*"]
        .iter()
        .any(|m| mime.eq_ignore_ascii_case(m))
    {
        return false;
    }
    let Some(weight) = weight else { return true };
    let Some(q) = weight
        .strip_prefix("q=")
        .or_else(|| weight.strip_prefix("Q="))
    else {
        return false;
    };
    let (units, fraction) = q.split_once('.').unwrap_or((q, ""));
    fraction.len() <= 3
        && match units {
            "0" => fraction.bytes().all(|b| b.is_ascii_digit()),
            "1" => fraction.bytes().all(|b| b == b'0'),
            _ => false,
        }
}

/// Keep legacy single Accept behavior. Additional stream fields are
/// bounded and validated as a group per name, never partially relayed.
pub(super) fn negotiation(headers: &HeaderMap, stream: bool) -> HeaderMap {
    let mut out = HeaderMap::new();
    if let Some(accept) = one(headers, "accept") {
        out.insert(header::ACCEPT, accept.clone());
    }
    if !stream {
        return out;
    }
    for name in [header::ACCEPT, header::CACHE_CONTROL, header::PRAGMA] {
        let values = headers.get_all(&name);
        if out.contains_key(&name) || values.iter().count() > 4 {
            continue;
        }
        let valid = |item: &str| match name {
            header::ACCEPT => media_range(item),
            header::CACHE_CONTROL => ["no-cache", "no-store", "max-age=0"]
                .iter()
                .any(|s| item.eq_ignore_ascii_case(s)),
            _ => item.eq_ignore_ascii_case("no-cache"),
        };
        if values.iter().all(|v| {
            v.len() <= 256
                && v.to_str()
                    .is_ok_and(|s| s.split(',').map(str::trim).all(valid))
        }) {
            for v in values.iter() {
                out.append(name.clone(), v.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid(headers: &HeaderMap) -> HeaderValue {
        let id = request_id(headers).unwrap();
        let b = id.as_bytes();
        assert_eq!(b.len(), 36);
        assert_eq!(b[14], b'4');
        assert!(b"89ab".contains(&b[19]));
        for (i, c) in b.iter().enumerate() {
            if matches!(i, 8 | 13 | 18 | 23) {
                assert_eq!(*c, b'-');
            } else {
                assert!(c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
            }
        }
        id
    }

    #[test]
    fn fresh_ids_unless_caller_id_is_unambiguous_and_safe() {
        let mut headers = HeaderMap::new();
        assert_ne!(uuid(&headers), uuid(&headers));
        headers.insert("x-request-id", HeaderValue::from_static("safe.2_a-b"));
        assert_eq!(request_id(&headers).unwrap(), "safe.2_a-b");
        headers.append("x-request-id", HeaderValue::from_static("other"));
        uuid(&headers);
        for bad in ["", "contains spaces", "bad/id", &"a".repeat(129)] {
            headers.insert("x-request-id", HeaderValue::from_str(bad).unwrap());
            uuid(&headers);
        }
    }

    #[test]
    fn stream_accept_weights_are_bounded() {
        for ok in [
            "*/*",
            "APPLICATION/json; Q=0.701",
            "text/event-stream;q=1.00",
        ] {
            assert!(media_range(ok));
        }
        for bad in [
            "other",
            "text/event-stream;x=y",
            "*/*;q=0.1111",
            "*/*;q=1.1",
            "*/*;q=2",
            "*/*;q=0;x=extra",
            "application/json;q=0.1x",
        ] {
            assert!(!media_range(bad));
        }
    }

    #[test]
    fn repeated_fields_keep_order_without_other_metadata() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.append(
            header::ACCEPT,
            HeaderValue::from_static("application/json;q=0.7"),
        );
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::COOKIE, HeaderValue::from_static("private"));
        let out = negotiation(&headers, true);
        assert_eq!(out.len(), 4);
        let accepts: Vec<_> = out.get_all(header::ACCEPT).iter().collect();
        assert_eq!(accepts, ["text/event-stream", "application/json;q=0.7"]);
        assert_eq!(out[header::CACHE_CONTROL], "no-store, max-age=0");
        assert_eq!(out[header::PRAGMA], "no-cache");
    }

    #[test]
    fn drop_entire_unsupported_field_and_preserve_raw_policy() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/custom"),
        );
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        let raw = negotiation(&headers, false);
        assert_eq!(raw.len(), 1);
        assert_eq!(raw[header::ACCEPT], "application/custom");
        headers.append(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        assert!(negotiation(&headers, false).is_empty());
        headers.append(header::PRAGMA, HeaderValue::from_static("unknown"));
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, private"),
        );
        assert!(negotiation(&headers, true).is_empty());
        headers.remove(header::CACHE_CONTROL);
        for _ in 0..5 {
            headers.append(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        assert!(negotiation(&headers, true).is_empty());
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_str(&["no-cache"; 29].join(",")).unwrap(),
        );
        assert!(negotiation(&headers, true).is_empty());
    }
}
