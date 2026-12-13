//! Bedrock *gateway* compatibility. A trusted gateway (not this proxy) must
//! sign outgoing AWS requests after compression. No SDK or AWS credentials
//! are loaded. Local model discovery only advertises operator-supplied IDs.
//!
//! Wire contracts: headroomlabs-ai/headroom af9f752, proxy/handlers/bedrock.py,
//! providers/proxy_routes.py and tests/test_bedrock_model_discovery.py.

/// Pure frame and negotiation helpers. No effect on any proxy route.
pub mod eventstream;
pub mod eventstream_to_sse;
pub use eventstream::{
    parse as parse_eventstream, CrcValidation, EventStreamMessage, EventStreamParser, HeaderValue,
    MessageBuilder, ParseError,
};
pub use eventstream_to_sse::{translate_message, OutputMode, TranslateError, TranslateOutcome};

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use url::Url;

use crate::compress_request::{
    compress_request_body, CompressOutcome, CompressionSummary, WireFormat,
};
use crate::server::{build_upstream_response, sanitize_model_id, SharedState};
use crate::upstream::is_hop_by_hop;

const QUOTE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const COMPRESS_MAX_BYTES: usize = 16 * 1024 * 1024;

pub(crate) enum Route {
    Invoke(Url, String, bool),
    Reply(StatusCode, Value),
}

fn error(status: StatusCode, kind: &str, message: &str) -> Route {
    Route::Reply(status, json!({"error":{"type":kind,"message":message}}))
}

fn gateway(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim()).ok()?;
    if url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let local = match url.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(d) => {
            let host = d.trim_end_matches('.');
            // Raw AWS APIs cannot validate a signature made before compression.
            if ["amazonaws.com", "amazonaws.com.cn", "api.aws"]
                .iter()
                .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
            {
                return None;
            }
            host == "localhost"
        }
    };
    (url.scheme() == "https" || local && url.scheme() == "http").then_some(url)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
}

pub(crate) fn anthropic_auth(headers: &HeaderMap) -> bool {
    let agent = header(headers, "user-agent").to_ascii_lowercase();
    !header(headers, "x-api-key").is_empty()
        || !header(headers, "anthropic-version").is_empty()
        || header(headers, "authorization").starts_with("Bearer sk-ant-")
        || agent.contains("claude-code/")
        || agent.contains("claude-cli/")
}

pub(crate) fn route(method: &Method, path_query: &str, headers: &HeaderMap) -> Option<Route> {
    let (path, query) = path_query
        .split_once('?')
        .map_or((path_query, None), |(p, q)| (p, Some(q)));
    let config_error = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "configuration_error",
            "Configure BEDROCK_TARGET_API_URL with a trusted re-signing gateway.",
        )
    };
    if method == Method::POST {
        let (id, suffix) = path.strip_prefix("/model/")?.rsplit_once('/')?;
        let converse = match suffix {
            "invoke" | "invoke-with-response-stream" => false,
            "converse" | "converse-stream" => true,
            _ => return None,
        };
        let Some(mut url) = std::env::var("BEDROCK_TARGET_API_URL")
            .ok()
            .and_then(|s| gateway(&s))
        else {
            return Some(config_error());
        };
        // A local signer's credential must never ride an external
        // gateway, a fallback provider, or an ambient HTTP proxy.
        if headers.contains_key("x-bedrock-gateway-token")
            && (url.host_str() != Some("127.0.0.1")
                || headers.get_all("x-bedrock-gateway-token").iter().count() != 1)
        {
            return Some(error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Invalid local gateway destination or token.",
            ));
        }
        // Decode once, then quote the entire profile ARN as ONE path segment.
        let id = percent_decode_str(id).decode_utf8().ok();
        let Some(id) = id.filter(|s| {
            !s.chars().any(char::is_control)
                && !s
                    .split(['/', '\\'])
                    .any(|part| matches!(part, "" | "." | ".."))
        }) else {
            return Some(error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "Invalid model ID.",
            ));
        };
        url.set_path(&format!(
            "{}/model/{}/{suffix}",
            url.path().trim_end_matches('/'),
            utf8_percent_encode(&id, QUOTE)
        ));
        url.set_query(query);
        return Some(Route::Invoke(url, id.into_owned(), converse));
    }

    if method != Method::GET
        || !(path == "/v1/models" || path.starts_with("/v1/models/"))
        || !anthropic_auth(headers)
        || !header(headers, "x-headroom-base-url").is_empty()
    {
        return None;
    }
    let base = std::env::var("BEDROCK_TARGET_API_URL").ok()?;
    if base.trim().is_empty() {
        return None;
    }
    if gateway(&base).is_none() {
        return Some(config_error());
    }
    let profiles = std::env::var("HEADROOM_BEDROCK_PROFILES_JSON").unwrap_or_default();
    let overrides = std::env::var("HEADROOM_BEDROCK_MODEL_MAP").unwrap_or_default();
    if profiles.trim().is_empty() && overrides.trim().is_empty() {
        return None;
    }
    let Some(ids) = model_ids(&profiles, &overrides) else {
        return Some(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "configuration_error",
            "Invalid Bedrock model catalog.",
        ));
    };
    if let Some(id) = path.strip_prefix("/v1/models/") {
        if id.is_empty() || id.contains('/') {
            return None;
        }
        let id = percent_decode_str(id).decode_utf8_lossy();
        let clean = id.trim().trim_end_matches("[1m]");
        if ids.iter().any(|name| {
            name == clean
                || name
                    .strip_prefix(clean)
                    .and_then(|s| s.strip_prefix('-'))
                    .is_some_and(|s| s.len() == 8 && digits(s))
        }) {
            return Some(Route::Reply(StatusCode::OK, model_entry(&id)));
        }
        return Some(Route::Reply(
            StatusCode::NOT_FOUND,
            json!({"type":"error", "error":{
                "type":"not_found_error",
                "message":format!("Model '{id}' is not available on this Bedrock backend.")
            }}),
        ));
    }
    Some(Route::Reply(
        StatusCode::OK,
        page(&ids, query.unwrap_or_default()),
    ))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

fn anthropic_id(id: &str) -> Option<&str> {
    let id = id.strip_prefix("bedrock/").unwrap_or(id);
    let base = match id.split_once('.') {
        Some(("us" | "eu" | "au" | "apac" | "global" | "jp" | "us-gov", rest)) => rest,
        _ => id,
    };
    let name = base.strip_prefix("anthropic.")?;
    if !name.starts_with("claude") || name.contains('/') {
        return None;
    }
    if let Some((stem, version)) = name.rsplit_once("-v") {
        if version
            .split_once(':')
            .map_or_else(|| digits(version), |(v, r)| digits(v) && digits(r))
        {
            return Some(stem);
        }
    }
    Some(name)
}

// An offline snapshot may contain one ListInferenceProfiles response or
// multiple pages. Never publish override targets (e.g. account-specific ARNs).
fn model_ids(profiles: &str, overrides: &str) -> Option<Vec<String>> {
    let mut ids = BTreeSet::new();
    if !profiles.trim().is_empty() {
        let raw: Value = serde_json::from_str(profiles).ok()?;
        let pages = raw
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&raw));
        for page in pages {
            for p in page.get("inferenceProfileSummaries")?.as_array()? {
                if p.get("type").is_some_and(|t| t != "SYSTEM_DEFINED") {
                    continue;
                }
                if let Some(id) = p["inferenceProfileId"].as_str().and_then(anthropic_id) {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    for (alias, target) in overrides.split(',').filter_map(|pair| pair.split_once('=')) {
        let alias = alias.trim();
        if !alias.is_empty()
            && !alias.contains('/')
            && !alias.starts_with("arn:")
            && !target.trim().is_empty()
        {
            ids.insert(alias.to_owned());
        }
    }
    Some(ids.into_iter().collect())
}

fn model_entry(id: &str) -> Value {
    json!({"id":id, "type":"model", "display_name":id, "created_at":"1970-01-01T00:00:00Z"})
}

fn page(ids: &[String], query: &str) -> Value {
    let mut start = 0;
    let mut end = ids.len();
    let mut backwards = false;
    let mut limit = 20;
    let args: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(query.as_bytes()).collect();
    if let Some(raw) = args.get("limit") {
        limit = raw.trim().parse::<i64>().unwrap_or(20).clamp(1, 1000) as usize;
    }
    for key in ["after_id", "before_id"] {
        if let Some(id) = args.get(key) {
            let Some(i) = ids.iter().position(|candidate| candidate == id) else {
                return json!({"data": [], "has_more": false, "first_id":null, "last_id":null});
            };
            if key == "after_id" {
                start = i + 1;
            } else {
                backwards = true;
                end = i;
                start = start.max(end.saturating_sub(limit));
            }
        }
    }
    let slice = ids.get(start..end.min(start + limit)).unwrap_or_default();
    json!({"data":slice.iter().map(|id| model_entry(id)).collect::<Vec<_>>(),
        "first_id":slice.first(), "last_id":slice.last(),
        "has_more":if backwards {start>0} else {start + slice.len() < end}})
}

fn compress(
    state: &SharedState,
    id: &str,
    headers: &HeaderMap,
    raw: &Bytes,
) -> Option<(Bytes, CompressionSummary)> {
    if state.cache_mode
        || raw.len() > COMPRESS_MAX_BYTES
        || anthropic_id(id).is_none()
        || crate::server::bypass(headers)
        || header(headers, "x-headroom-mode").eq_ignore_ascii_case("passthrough")
        || headers.contains_key("content-encoding")
        || headers.contains_key("content-md5")
        || headers.contains_key("digest")
        || headers.contains_key("content-digest")
    {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    if !headroom_core::compaction::parses_faithfully(text) {
        return None;
    }
    let body: Value = serde_json::from_str(text).ok()?;
    if !(1..=10_000).contains(&body.get("messages")?.as_array()?.len()) {
        return None;
    }
    let CompressOutcome::Compressed { body, summary } = compress_request_body(
        &body,
        WireFormat::Anthropic,
        &state.config,
        state.store.as_ref(),
    )
    .ok()?
    else {
        return None;
    };
    let encoded = serde_json::to_vec(&body).ok()?;
    (encoded.len() < raw.len()).then(|| (Bytes::from(encoded), summary))
}

fn outbound_headers(source: &HeaderMap, rewritten: bool) -> HeaderMap {
    let connection: Vec<String> = source
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .collect();
    let mut out = HeaderMap::new();
    for (name, value) in source {
        if !is_hop_by_hop(name.as_str(), &connection)
            && !name.as_str().starts_with("x-headroom-")
            && name != "accept-encoding"
            && !(rewritten && matches!(name.as_str(), "content-type" | "content-encoding"))
        {
            out.append(name.clone(), value.clone());
        }
    }
    if rewritten {
        out.insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/json"),
        );
    }
    out
}

impl Route {
    pub(crate) async fn handle(self, state: SharedState, req: Request) -> Response {
        let (url, model, converse) = match self {
            Self::Reply(status, value) => return (status, Json(value)).into_response(),
            Self::Invoke(url, model, converse) => (url, model, converse),
        };
        state.requests_total.fetch_add(1, Ordering::Relaxed);
        state
            .metrics
            .inc("headroom_requests_total", &[("route", "bedrock")]);
        let headers = req.headers().clone();
        let raw = match Bytes::from_request(req, &state).await {
            Ok(raw) => raw,
            Err(err) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return (
                    err.status(),
                    Json(json!({"error":{
                        "type":"request_too_large", "message":"Request body too large."
                    }})),
                )
                    .into_response();
            }
            Err(err) => return (err.status(), "body read failed").into_response(),
        };
        // Converse has a different schema. Never reinterpret it as Claude
        // Messages; send the exact bytes to the configured re-signer.
        let optimized = if converse {
            None
        } else {
            compress(&state, &model, &headers, &raw)
        };
        let (body, summary) = match optimized {
            Some((bytes, summary)) => {
                state.requests_compressed.fetch_add(1, Ordering::Relaxed);
                state
                    .metrics
                    .inc("headroom_compressed_total", &[("route", "bedrock")]);
                (bytes, Some(summary))
            }
            None => (raw, None),
        };
        // Use the redirect-disabled client once. A retried invocation could
        // double-bill the caller. Non-JSON and EventStream replies stay raw.
        let mut outbound = outbound_headers(&headers, summary.is_some());
        let local;
        let client = if headers.contains_key("x-bedrock-gateway-token") {
            for key in [
                "authorization",
                "x-amz-security-token",
                "x-api-key",
                "cookie",
            ] {
                outbound.remove(key);
            }
            local = match reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
            {
                Ok(v) => v,
                Err(_) => {
                    return (StatusCode::BAD_GATEWAY, "local signer unavailable").into_response()
                }
            };
            &local
        } else {
            state.upstream.client()
        };
        let result = client.post(url).headers(outbound).body(body).send().await;
        match result {
            Ok(response) => {
                let status = response.status().as_u16().to_string();
                state
                    .metrics
                    .inc("headroom_bedrock_responses_total", &[("status", &status)]);
                let summary = summary.filter(|_| response.status().is_success());
                let label = anthropic_id(&model)
                    .map(sanitize_model_id)
                    .unwrap_or_else(|| "bedrock".into());
                build_upstream_response(state, response, summary, &label, "bedrock", None, None)
            }
            Err(_) => {
                state.errors_total.fetch_add(1, Ordering::Relaxed);
                (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error":{
                        "type":"connection_error", "message":"Bedrock gateway unreachable."
                    }})),
                )
                    .into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_raw_aws_userinfo_or_remote_cleartext() {
        for invalid in [
            "https://bedrock-runtime.us-east-1.amazonaws.com/",
            "https://bedrock-runtime.us-east-1.api.aws./",
            "https://host.invalid/?auth=fake",
            "https://user@host.invalid/",
            "https://user:password@host.invalid/",
            "https://host.invalid/#",
            "ftp://localhost/",
            "http://remote.invalid/",
        ] {
            assert!(gateway(invalid).is_none());
        }
        assert!(gateway("http://[::1]:4000/").is_some());
        assert!(gateway("https://gateway.invalid/bedrock").is_some());
    }

    #[test]
    fn profile_suffixes_and_invalid_input() {
        for id in [
            "bedrock/global.anthropic.claude-x-v1",
            "jp.anthropic.claude-x-v1:10",
            "us-gov.anthropic.claude-x",
            "apac.anthropic.claude-x",
        ] {
            assert_eq!(anthropic_id(id), Some("claude-x"));
        }
        assert_eq!(anthropic_id("anthropic.claude-x-vx"), Some("claude-x-vx"));
        assert!(anthropic_id("other.anthropic.claude-x").is_none());
        assert!(model_ids("bad", "").is_none());
        assert_eq!(
            model_ids("", " foo = a, bar=b,foo=c,ignored, missing= ").unwrap(),
            vec!["bar", "foo"]
        );
    }

    #[test]
    fn cursors_do_not_restart_stale_lookups() {
        let names = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        let back = page(&names, "before_id=d&limit=2");
        assert_eq!(back["first_id"], "b");
        assert_eq!(back["last_id"], "c");
        assert_eq!(back["has_more"], true);
        assert_eq!(page(&names, "after_id=a&limit=0")["last_id"], "b");
        assert_eq!(page(&names, "limit=oops")["last_id"], "d");
        for query in [
            "after_id=missing",
            "before_id=gone",
            "before_id=e&after_id=a",
        ] {
            assert_eq!(
                page(&names, query),
                json!({"first_id":null,"last_id":null,"data":[],"has_more":false})
            );
        }
    }
}
