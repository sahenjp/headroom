//! An explicit Messages route to the independently authenticated loopback
//! Bedrock signer. The selector is never sufficient to authorize a call.
use super::{
    budget, build_upstream_response, bypass, configured_proxy_token, error_response,
    estimate_messages_tokens, immutable_body, now_ms, parse_provider_body, sanitize_project,
    token_eq, BudgetDecision, Bytes, CompressOutcome, HeaderMap, Method, Ordering, RateDecision,
    Request, Response, SharedState, StatusCode, WireFormat,
};
use crate::compress_request::compress_request_body;
use std::time::Duration;

const SELECT: &str = "x-headroom-bedrock";
const TOKEN: &str = "x-bedrock-gateway-token";

#[derive(Clone, Default)]
pub(super) struct Bridge(Option<(reqwest::Client, String)>);

fn endpoint(base: &str) -> Option<String> {
    // Refuse normalized aliases, DNS, credentials, wildcard hosts and paths.
    let base = base.strip_suffix('/').unwrap_or(base);
    let port = base.strip_prefix("http://127.0.0.1:")?;
    let n = port.parse::<u16>().ok()?;
    (n != 0 && port == n.to_string()).then(|| format!("{base}/v1/messages"))
}

pub(super) fn selected(headers: &HeaderMap) -> bool {
    headers.contains_key(SELECT)
}

// Never fall back to an ordinary provider on a malformed selection.
pub(super) fn valid_selection(req: &Request) -> bool {
    if !selected(req.headers()) {
        return true;
    }
    let path = req.uri().path();
    let target = path == "/v1/messages"
        || path
            .strip_prefix("/p/")
            .and_then(|suffix| suffix.split_once('/'))
            .is_some_and(|(project, path)| !project.is_empty() && path == "v1/messages");
    target
        && req.method() == Method::POST
        && req.uri().query().is_none()
        && req.headers().get_all(SELECT).iter().count() == 1
        && req.headers()[SELECT] == "messages"
        && !req.headers().contains_key("origin")
        && !req.headers().contains_key("x-headroom-base-url")
        && !immutable_body(req.headers())
}

impl Bridge {
    pub(super) fn from_env() -> Self {
        if std::env::var("HEADROOM_BEDROCK_MESSAGES_PROXY").as_deref() != Ok("1")
            || configured_proxy_token().is_none()
        {
            return Self::default();
        }
        let Some(url) = std::env::var("BEDROCK_TARGET_API_URL")
            .ok()
            .and_then(|v| endpoint(&v))
        else {
            return Self::default();
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(3))
            .read_timeout(Duration::from_secs(365))
            .build();
        Self(client.ok().map(|c| (c, url)))
    }

    pub(super) async fn forward(
        self,
        state: SharedState,
        headers: HeaderMap,
        body: Bytes,
        project: Option<String>,
    ) -> Response {
        let (Some((client, url)), Some(listener)) = (self.0, configured_proxy_token()) else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Bedrock Messages proxy unavailable",
            );
        };
        let mut tokens = headers.get_all(TOKEN).iter();
        let Some(token) = tokens.next().and_then(|v| v.to_str().ok()).filter(|s| {
            (32..=4096).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_graphic())
                && tokens.next().is_none()
                && !token_eq(s, &listener)
        }) else {
            return error_response(StatusCode::UNAUTHORIZED, "separate gateway token required");
        };
        let mut types = headers.get_all("content-type").iter();
        if !types
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
            || types.next().is_some()
        {
            return error_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "JSON required");
        }
        if body.len() > 16 * 1024 * 1024 {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
        }
        let Some(parsed) = parse_provider_body(&body) else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid or ambiguous Messages body",
            );
        };
        // Use the same local budget and rate controls before the single
        // signed invocation. The signer alone enforces the model allowlist.
        let now = now_ms();
        if matches!(
            state
                .rate_limiter
                .check_and_record(estimate_messages_tokens(&parsed), now),
            RateDecision::Limited { .. }
        ) {
            return error_response(StatusCode::TOO_MANY_REQUESTS, "request limit exceeded");
        }
        let passthrough = bypass(&headers)
            || state.cache_mode
            || headers
                .get("x-headroom-mode")
                .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"passthrough"));
        let ctx = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            if let Some(budget) = ctx.budget {
                if matches!(
                    budget::check(&ctx.ledger.read_all(), &budget, now),
                    BudgetDecision::Exceeded { .. }
                ) {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
            }
            if passthrough {
                return Ok(None);
            }
            // Do not persist a body before the signer has authenticated it.
            // Only marker-free compaction can run on this route.
            let mut config = ctx.config.clone();
            config.lossless = true;
            match compress_request_body(&parsed, WireFormat::Anthropic, &config, None) {
                Ok(CompressOutcome::Compressed { body, summary }) => Ok(serde_json::to_vec(&body)
                    .ok()
                    .map(|b| (Bytes::from(b), summary))),
                _ => Ok(None),
            }
        })
        .await;
        let (wire, summary) = match result {
            Ok(Ok(Some((wire, summary)))) if wire.len() < body.len() => (wire, Some(summary)),
            Ok(Ok(_)) => (body, None),
            Ok(Err(code)) => return error_response(code, "budget exceeded"),
            Err(_) => return error_response(StatusCode::SERVICE_UNAVAILABLE, "local check failed"),
        };
        state.requests_total.fetch_add(1, Ordering::Relaxed);
        state
            .metrics
            .inc("headroom_requests_total", &[("route", "bedrock_messages")]);
        // No inbound API key, bearer, cookie, trace or arbitrary forwarding
        // headers. Never leave the pinned local origin or follow a redirect.
        let result = client
            .post(url)
            .header(TOKEN, token)
            .header("content-type", "application/json")
            .body(wire)
            .send()
            .await;
        let Ok(reply) = result else {
            return error_response(
                StatusCode::BAD_GATEWAY,
                "Bedrock Messages signer unreachable",
            );
        };
        if reply.status().is_redirection() {
            return error_response(StatusCode::BAD_GATEWAY, "signer redirect refused");
        }
        let summary = summary.filter(|_| reply.status().is_success());
        if summary.is_some() {
            state.requests_compressed.fetch_add(1, Ordering::Relaxed);
            state.metrics.inc(
                "headroom_compressed_total",
                &[("route", "bedrock_messages")],
            );
        }
        build_upstream_response(
            state,
            reply,
            summary,
            "bedrock",
            "bedrock",
            project.as_deref().map(sanitize_project),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    #[test]
    fn only_a_literal_loopback_origin_with_a_port_is_a_signer() {
        for bad in [
            "http://localhost:1234",
            "http://[::1]:1234",
            "http://127.1:1234",
            "http://127.0.0.1:1234/other",
            "http://127.0.0.1:0",
            "http://127.0.0.1:1234?x",
            "http://127.0.0.1:1234@other.invalid",
        ] {
            assert!(endpoint(bad).is_none());
        }
        assert_eq!(
            endpoint("http://127.0.0.1:1234/").as_deref(),
            Some("http://127.0.0.1:1234/v1/messages")
        );
    }

    #[test]
    fn selector_never_authorizes_a_query_fallback_or_ambiguous_route() {
        for path in [
            "/v1/messages?x=1",
            "/v1/chat/completions",
            "/anthropic/v1/messages",
            "/p/a/b/v1/messages",
        ] {
            let req = Request::post(path)
                .header(SELECT, "messages")
                .body(Body::empty())
                .unwrap();
            assert!(!valid_selection(&req));
        }
        for key in [
            "origin",
            "x-headroom-base-url",
            "content-digest",
            "signature",
            SELECT,
        ] {
            let req = Request::post("/v1/messages")
                .header(SELECT, "messages")
                .header(key, "messages")
                .body(Body::empty())
                .unwrap();
            assert!(!valid_selection(&req));
        }
    }
}
