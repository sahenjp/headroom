//! Authenticated Responses and fixed-origin WebSocket relay. The target
//! comes only from the operator, never an inbound header or URL. Compare
//! v0.46.0 crates/headroom-proxy/src/{websocket,upstream_path}.rs and
//! headroom/proxy/handlers/openai.py for the specialized Responses path.
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::{extract::State, response::Response, Extension};
use bytes::Bytes;
use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    self as ws, client::IntoClientRequest, protocol::WebSocketConfig, Message as Wire,
};
use tokio_tungstenite::{
    connect_async_tls_with_config, Connector, MaybeTlsStream, WebSocketStream,
};

use super::{
    bypass, client_label, error_response, header_vec, parse_provider_body, provider_path,
    record_savings, sanitize_model_id, sanitize_project, SharedState,
};
use crate::compress_request::{CompressOutcome, CompressionSummary};
use crate::kompress_native::Native;
use crate::upstream::{join_base_and_path, sanitized_request_headers};

type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;
const FIRST_FRAME: Duration = Duration::from_secs(60);
const IO_WAIT: Duration = Duration::from_secs(30);
const BETA: &str = "responses_websockets=2026-02-06";
const MAX_TOOL_IDS: usize = 512;

/// A router snapshots its own trusted destination. Invalid configuration
/// is different from absence: it must not fall through to another provider.
#[derive(Clone)]
pub(super) struct Settings {
    limit: usize,
    upstream: Result<Option<Arc<RawUpstream>>, ()>,
}

struct RawUpstream {
    base: url::Url,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl RawUpstream {
    fn new(raw: &str) -> Option<Self> {
        let base = ws_base(raw)?;
        let tls = if base.scheme() == "wss" {
            Some(Arc::new(raw_tls()?))
        } else {
            None
        };
        Some(Self { base, tls })
    }
}

/// Only the operator's fixed secure upstream may opt into the additional
/// trust roots. Never import browser/OS roots, change hostname validation
/// or share the extra trust with Responses or client-supplied overrides.
pub(super) fn configured_certs() -> Option<Vec<rustls::pki_types::CertificateDer<'static>>> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    use std::io::Read;

    let mut roots = Vec::new();
    if let Some(bundle) = std::env::var_os("HEADROOM_CA_BUNDLE").filter(|s| !s.is_empty()) {
        const MAX_PEM: u64 = 4 * 1024 * 1024;
        let path = std::path::Path::new(&bundle);
        if !path.is_absolute() || !path.is_file() {
            return None;
        }
        let mut pem = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_PEM + 1)
            .read_to_end(&mut pem)
            .ok()?;
        if pem.len() as u64 > MAX_PEM {
            return None;
        }
        let before = roots.len();
        for cert in CertificateDer::pem_slice_iter(&pem) {
            roots.push(cert.ok()?);
        }
        if roots.len() == before {
            return None;
        }
    }
    Some(roots)
}

fn raw_tls() -> Option<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for cert in configured_certs()? {
        roots.add(cert).ok()?;
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(tls)
}

impl Settings {
    pub(super) fn fixed(limit: usize, raw: &str) -> Option<Self> {
        Some(Self {
            limit,
            upstream: Ok(Some(Arc::new(RawUpstream::new(raw)?))),
        })
    }

    pub(super) fn new(limit: usize) -> Self {
        let upstream = match std::env::var("HEADROOM_PROXY_UPSTREAM") {
            Ok(raw) => RawUpstream::new(&raw).map(Arc::new).map(Some).ok_or(()),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(()),
        };
        Self { limit, upstream }
    }
}

fn normalized_origin(value: &str) -> Option<String> {
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

pub(super) fn origin_allowed(origin: &str) -> bool {
    let Some(normalized) = normalized_origin(origin) else {
        return false;
    };
    let configured = [
        "HEADROOM_WS_ORIGINS",
        "HEADROOM_CORS_ORIGINS",
        "HEADROOM_ALLOWED_ORIGINS",
    ]
    .iter()
    .filter_map(|name| std::env::var(name).ok())
    .find(|v| !v.trim().is_empty());
    if let Some(raw) = configured {
        let mut allowed = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "*")
            .peekable();
        if allowed.peek().is_some() {
            return allowed.any(|s| normalized_origin(s).as_ref() == Some(&normalized));
        }
    }
    matches!(url::Url::parse(&normalized).ok().and_then(|url| url.host().map(|h| h.to_owned())),
        Some(url::Host::Domain(ref d)) if d.trim_end_matches('.').eq_ignore_ascii_case("localhost"))
        || url::Url::parse(&normalized).is_ok_and(|u| match u.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        })
}

enum Destination {
    Responses,
    Realtime,
    Echo,
    Generic {
        url: String,
        tls: Option<Arc<rustls::ClientConfig>>,
    },
}

fn ws_base(base: &str) -> Option<url::Url> {
    let (_, authority) = base.split_once("://")?;
    if authority.is_empty()
        || authority.starts_with('/')
        || base.contains('\\')
        || base.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let mut url = url::Url::parse(base).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let loopback = match url.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(d) => d.trim_end_matches('.') == "localhost",
    };
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" if loopback => "ws",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    Some(url)
}

// Like the pinned upstream path contract, retain the exact encoded path and
// query, including repeated fields. A path is never input to Url::join: that
// would also accept an authority. Check the joined path after normalization.
pub(super) fn raw_endpoint(base: &url::Url, path: &str, query: Option<&str>) -> Option<String> {
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    for part in path.split('/') {
        let decoded = percent_encoding::percent_decode_str(part).collect::<Vec<_>>();
        if decoded == b"."
            || decoded == b".."
            || decoded.iter().any(|b| b.is_ascii_control() || *b == b'\\')
        {
            return None;
        }
    }
    let prefix = base.path().trim_end_matches('/');
    let full = if path == "/" && !prefix.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}{path}")
    };
    let mut url = base.clone();
    url.set_path(&full);
    if url.path() != full || url.origin() != base.origin() {
        return None;
    }
    let mut endpoint = url.to_string();
    if let Some(q) = query {
        // Retain raw query spelling instead of performing a form decode
        // or URL normalization that changes valid request bytes.
        endpoint.push('?');
        endpoint.push_str(q);
    }
    let parsed = endpoint.parse::<Uri>().ok()?;
    (parsed.path() == full && parsed.query() == query).then_some(endpoint)
}

fn handshake(
    base: &str,
    uri: &Uri,
    headers: &HeaderMap,
    route: &Destination,
) -> Option<ws::handshake::client::Request> {
    let fixed_path = |path: &str| {
        Some(join_base_and_path(
            ws_base(base)?.as_str(),
            &provider_path(path, uri),
        ))
    };
    let endpoint = match route {
        Destination::Generic { url, .. } => url.clone(),
        Destination::Responses => fixed_path("/v1/responses")?,
        Destination::Realtime => fixed_path("/v1/realtime")?,
        Destination::Echo => fixed_path("/ws")?,
    };
    let mut request = endpoint.into_client_request().ok()?;
    let out = request.headers_mut();
    let mut betas = Vec::new();
    let mut protocols = Vec::new();
    for (name, value) in sanitized_request_headers(&header_vec(headers), true) {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "sec-websocket-protocol" => {
                protocols.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            "openai-beta" if matches!(route, Destination::Responses) => {
                for token in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !betas.iter().any(|s: &String| s.eq_ignore_ascii_case(token)) {
                        betas.push(token.to_owned());
                    }
                }
            }
            "x-openai-internal-codex-responses-lite" | "x-codex-turn-metadata" | "cookie" => {}
            name if name.starts_with("sec-websocket-") || name.starts_with("x-headroom-") => {}
            name if matches!(route, Destination::Generic { .. })
                && (name.starts_with("x-forwarded-")
                    || matches!(name, "forwarded" | "x-real-ip")) => {}
            _ => {
                out.append(
                    HeaderName::from_bytes(name.as_bytes()).ok()?,
                    HeaderValue::from_str(&value).ok()?,
                );
            }
        }
    }
    if matches!(route, Destination::Responses) {
        if !betas.iter().any(|token| token.eq_ignore_ascii_case(BETA)) {
            betas.push(BETA.to_owned());
        }
        out.insert(
            "openai-beta",
            HeaderValue::from_str(&betas.join(", ")).ok()?,
        );
    }
    if !protocols.is_empty() {
        out.insert(
            "sec-websocket-protocol",
            HeaderValue::from_str(&protocols.join(", ")).ok()?,
        );
    }
    Some(request)
}

pub(super) async fn upgrade(
    State(state): State<SharedState>,
    Extension(settings): Extension<Settings>,
    Extension(native): Extension<Native>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    open(
        state,
        settings.limit,
        uri,
        headers,
        upgrade,
        Destination::Responses,
        native,
    )
    .await
}

/// A catch-all is available only with a pinned operator URL. Otherwise
/// the two existing raw routes still use the configured OpenAI base.
pub(super) async fn raw_upgrade(state: SharedState, req: Request, path_query: &str) -> Response {
    let (mut parts, _) = req.into_parts();
    let Some(settings) = parts.extensions.get::<Settings>() else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "WebSocket limits unavailable",
        );
    };
    let limit = settings.limit;
    let path = path_query.split('?').next().unwrap_or_default();
    let route = match &settings.upstream {
        Err(()) => return error_response(StatusCode::BAD_GATEWAY, "invalid WebSocket upstream"),
        Ok(Some(upstream)) => {
            let Some(url) = raw_endpoint(&upstream.base, path, parts.uri.query()) else {
                return error_response(StatusCode::BAD_REQUEST, "invalid WebSocket path");
            };
            Destination::Generic {
                url,
                tls: upstream.tls.clone(),
            }
        }
        Ok(None) => match path {
            "/ws" => Destination::Echo,
            "/v1/realtime" => Destination::Realtime,
            _ => return error_response(StatusCode::NOT_FOUND, "unsupported WebSocket route"),
        },
    };
    let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &state).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid WebSocket upgrade");
    };
    open(
        state,
        limit,
        parts.uri,
        parts.headers,
        upgrade,
        route,
        Native::default(),
    )
    .await
}

async fn open(
    state: SharedState,
    limit: usize,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
    route: Destination,
    native: Native,
) -> Response {
    let Some(request) = handshake(state.upstream.openai_base(), &uri, &headers, &route) else {
        return error_response(StatusCode::BAD_GATEWAY, "invalid WebSocket configuration");
    };
    // The listener token and provider token are separate trust domains.
    // Check the sanitized upgrade, not the inbound headers: a Connection
    // token may have nominated Authorization for removal. Never inject
    // credentials from the process environment into a client session.
    let auth = request.headers().get_all("authorization");
    let valid = auth.iter().count() == 1
        && auth
            .iter()
            .next()
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                let mut parts = v.split_ascii_whitespace();
                let scheme = parts.next().unwrap_or_default();
                scheme.eq_ignore_ascii_case("bearer")
                    && parts.next().is_some()
                    && parts.next().is_none()
            });
    if !valid {
        return error_response(StatusCode::UNAUTHORIZED, "provider bearer required");
    }
    if let Some(budget) = state.budget {
        let ctx = state.clone();
        let check = tokio::task::spawn_blocking(move || {
            super::budget::check(&ctx.ledger.read_all(), &budget, super::now_ms())
        })
        .await;
        match check {
            Ok(super::BudgetDecision::Within { .. }) => {}
            Ok(super::BudgetDecision::Exceeded { .. }) => {
                state.metrics.inc("headroom_budget_exceeded_total", &[]);
                return error_response(StatusCode::TOO_MANY_REQUESTS, "budget exceeded");
            }
            Err(_) => return error_response(StatusCode::SERVICE_UNAVAILABLE, "budget unavailable"),
        }
    }
    let limit = limit.min(super::MAX_BODY_BYTES);
    let buffer = limit + 65536;
    let config = WebSocketConfig::default()
        .write_buffer_size(16384)
        .max_write_buffer_size(buffer)
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit));
    // Establish the provider side first. No redirects or transparent
    // credential fallback; a rejection must never turn into a local 101.
    let connector = match &route {
        Destination::Generic { tls: Some(tls), .. } => Some(Connector::Rustls(tls.clone())),
        _ => None,
    };
    let (peer, response) = match timeout(
        IO_WAIT,
        connect_async_tls_with_config(request, Some(config), true, connector),
    )
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(ws::Error::Http(resp))) if resp.status().is_client_error() => {
            return error_response(resp.status(), "provider rejected WebSocket handshake");
        }
        Err(_) => {
            return error_response(StatusCode::GATEWAY_TIMEOUT, "WebSocket handshake timed out")
        }
        _ => return error_response(StatusCode::BAD_GATEWAY, "WebSocket handshake failed"),
    };
    let mut upgrade = upgrade
        .max_message_size(limit)
        .max_frame_size(limit)
        .write_buffer_size(16384)
        .max_write_buffer_size(buffer);
    if let Some(protocol) = response.headers().get("sec-websocket-protocol") {
        let Ok(protocol) = protocol.to_str() else {
            return error_response(StatusCode::BAD_GATEWAY, "invalid WebSocket subprotocol");
        };
        upgrade = upgrade.protocols([protocol.to_owned()]);
        if upgrade.selected_protocol().is_none() {
            return error_response(StatusCode::BAD_GATEWAY, "unoffered WebSocket subprotocol");
        }
    }
    let project = headers
        .get("x-headroom-project")
        .and_then(|v| v.to_str().ok())
        .map(sanitize_project)
        .or_else(|| {
            uri.path()
                .strip_prefix("/p/")
                .and_then(|p| p.split_once('/'))
                .map(|(p, _)| sanitize_project(p))
        });
    let session = Session {
        state,
        project,
        client: client_label(&headers),
        bypass: !matches!(route, Destination::Responses) || bypass(&headers),
        native_wire: super::native_wire_enabled(),
        native,
        flatten: std::env::var("HEADROOM_OPENAI_WS_FLATTEN_RESPONSE_CREATE")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            }),
        usage_pending: false,
        first: true,
        calls: HashMap::new(),
        exhausted: false,
    };
    let mut result = upgrade.on_upgrade(move |client| relay(client, peer, session));
    for (key, value) in response.headers() {
        if key.as_str().starts_with("x-codex-") {
            result.headers_mut().append(key.clone(), value.clone());
        }
    }
    result
}

struct Session {
    state: SharedState,
    project: Option<String>,
    client: String,
    bypass: bool,
    native_wire: bool,
    native: Native,
    flatten: bool,
    usage_pending: bool,
    first: bool,
    // Never retain request bodies, credentials, arguments or output text.
    // None marks an ambiguous or protected producer. Otherwise only its
    // expected static output kind is retained, never its arguments or name.
    calls: HashMap<String, Option<&'static str>>,
    exhausted: bool,
}

impl Session {
    fn remember(&mut self, call: &Value) {
        if self.exhausted {
            return;
        }
        let expected = match call["type"].as_str() {
            Some("function_call") => "function_call_output",
            Some("custom_tool_call") => "custom_tool_call_output",
            Some("local_shell_call") => "local_shell_call_output",
            Some("apply_patch_call") => "apply_patch_call_output",
            _ => return,
        };
        let Some(id) = call["call_id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        if id.len() > 512 || (!self.calls.contains_key(id) && self.calls.len() >= MAX_TOOL_IDS) {
            self.exhausted = true;
            return;
        }
        if crate::responses::pending_producer(call) {
            // Never authorize on an intermediate event or reuse a completed
            // grant if its ID appears again in a new, still partial call.
            if let Some(previous) = self.calls.get_mut(id) {
                *previous = None;
            }
            return;
        }
        let unnamed = matches!(expected, "function_call_output" | "custom_tool_call_output")
            && call["name"]
                .as_str()
                .is_none_or(|name| name.trim().is_empty());
        let protected = unnamed
            || self.native.invalid_text_producer(call)
            || crate::responses::is_protected_call(call, &self.state.config);
        let output = (!protected).then_some(expected);
        self.calls
            .entry(id.to_string())
            .and_modify(|old| {
                if *old != output {
                    *old = None;
                }
            })
            .or_insert(output);
    }

    fn observe(&mut self, raw: &str) {
        if self.bypass || !(raw.contains("call_id") || raw.contains("usage")) {
            return;
        }
        // Bound JSON observation independently of the wire cap. Larger
        // frames pass unchanged; do not guess incomplete producer context.
        if raw.len() > 2 * 1024 * 1024 {
            self.exhausted = true;
            return;
        }
        if let Some(event) = parse_provider_body(raw.as_bytes()) {
            if self.usage_pending
                && matches!(
                    event["type"].as_str(),
                    Some("response.completed" | "response.done")
                )
            {
                let usage = &event["response"]["usage"];
                let tokens = |v: &Value| v.as_u64().unwrap_or(0);
                let input = tokens(&usage["input_tokens"]);
                let cached = tokens(&usage["input_tokens_details"]["cached_tokens"]);
                let output = tokens(&usage["output_tokens"]);
                if input > 0 || output > 0 {
                    self.usage_pending = false;
                    self.state.metrics.inc("headroom_ws_usage_observed", &[]);
                    self.state.metrics.add(
                        "headroom_new_input_tokens",
                        &[],
                        input.saturating_sub(cached),
                    );
                    self.state
                        .metrics
                        .add("headroom_output_tokens", &[], output);
                }
            }
            self.remember(&event["item"]);
            if let Some(items) = event["response"]["output"].as_array() {
                for item in items {
                    self.remember(item);
                }
            }
        }
    }

    fn rewrite(&mut self, raw: &str) -> Option<(String, String, Option<CompressionSummary>)> {
        let first = std::mem::take(&mut self.first);
        if self.bypass {
            return None;
        }
        // A large frame can still pass through the relay without building
        // and serializing a potentially much larger JSON tree.
        if raw.len() > 16 * 1024 * 1024 {
            self.exhausted = true;
            return None;
        }
        let mut frame = parse_provider_body(raw.as_bytes())?;
        let bare = first
            && frame.get("type").is_none()
            && (frame.get("input").is_some()
                || (self.native_wire && frame.get("messages").is_some()));
        if frame["type"] != "response.create" && !bare {
            return None;
        }
        self.state
            .requests_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.state
            .metrics
            .inc("headroom_requests_total", &[("route", "responses_ws")]);
        self.state
            .rate_limiter
            .check_and_record((raw.len() / 4).max(1) as i64, super::now_ms());
        self.usage_pending = true;
        // Native edits splice the original wire. Never flatten or use an
        // ambiguous payload to authorize a future continuation's call ID.
        let worker = self.native.responses_attempt(&self.state.config);
        if (self.native_wire || worker.is_some())
            && frame.get("response").is_some()
            && (bare
                || !frame["response"].is_object()
                || frame["response"].get("response").is_some()
                || frame.get("input").is_some()
                || frame.get("messages").is_some())
        {
            return None;
        }
        let flatten = !self.native_wire
            && !self.state.config.lossless
            && self.flatten
            && frame["type"] == "response.create"
            && frame["response"].is_object();
        if flatten {
            let mut inner = frame["response"].take();
            let fields = inner.as_object_mut()?;
            for (key, value) in frame.as_object_mut()? {
                if key != "response" {
                    fields.entry(key.clone()).or_insert_with(|| value.take());
                }
            }
            inner["type"] = "response.create".into();
            frame = inner;
        }
        let wrapped = frame["response"].is_object() && !flatten;
        let original = if wrapped { &frame["response"] } else { &frame };
        if (self.native_wire || worker.is_some())
            && original.get("input").is_some()
            && original.get("messages").is_some()
        {
            return None;
        }
        let model = sanitize_model_id(original["model"].as_str().unwrap_or_default());
        let history = original
            .get("input")
            .or_else(|| original.get("messages").filter(|_| self.native_wire))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for call in history {
            self.remember(call);
        }
        if worker
            .as_ref()
            .is_some_and(|w| w.invalid_text_history(original))
        {
            return None;
        }
        // A continuation may omit the original call. If a prior frame
        // identified it as protected (or never identified it), leave its
        // payload intact, even if that means skipping the rest of the frame.
        let uncertain = history.iter().any(|item| {
            matches!(
                item["type"].as_str(),
                Some(
                    "function_call_output"
                        | "custom_tool_call_output"
                        | "local_shell_call_output"
                        | "apply_patch_call_output"
                )
            ) && item["call_id"]
                .as_str()
                .and_then(|id| self.calls.get(id))
                .copied()
                .flatten()
                != item["type"].as_str()
        });
        if self.native_wire {
            if self.exhausted || uncertain || history.is_empty() {
                return None;
            }
            let config = super::responses_config(&self.state, original);
            let (bytes, summary) = crate::responses::compress_frame_with_native(
                raw.as_bytes(),
                &config,
                self.state.store.as_ref(),
                true,
                worker.as_ref(),
            )?;
            return Some((String::from_utf8(bytes).ok()?, model, Some(summary)));
        }
        let stripped = (!self.state.config.lossless)
            .then(|| crate::responses::strip_orphaned_web_search_calls(original))
            .flatten();
        // Splices require the same input positions in the original frame.
        if (flatten || stripped.is_some()) && crate::responses::has_opaque_parts(original) {
            return None;
        }
        let payload = stripped.as_ref().unwrap_or(original);
        let mut summary = None;
        let mut updated = None;
        if !self.exhausted && !uncertain && !history.is_empty() {
            let config = super::responses_config(&self.state, payload);
            if let Ok(CompressOutcome::Compressed {
                body,
                summary: savings,
            }) = crate::responses::compress_responses_with_native(
                payload,
                &config,
                self.state.store.as_ref(),
                worker.as_ref(),
            ) {
                updated = Some(body);
                summary = Some(savings);
            }
        }
        if let Some(body) = updated.or(stripped) {
            if wrapped {
                frame["response"] = body;
            } else {
                frame = body;
            }
        } else if !flatten {
            return None;
        }
        let encoded = crate::responses::encode_legacy(raw.as_bytes(), &frame, wrapped)?;
        (encoded.len() < raw.len()).then_some((encoded, model, summary))
    }

    fn booked(&self, model: &str, summary: &Option<CompressionSummary>) {
        if summary.is_some() {
            self.state
                .requests_compressed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.state
                .metrics
                .inc("headroom_compressed_total", &[("route", "responses_ws")]);
            record_savings(
                &self.state,
                summary,
                model,
                &self.client,
                self.project.as_deref(),
            );
        }
    }
}

// No unbounded queues: exactly one complete message is awaiting a write.
// A stalled peer backpressures reads, then loses the connection after IO_WAIT.
async fn send<S: Sink<M> + Unpin, M>(sink: &mut S, msg: M) -> bool {
    matches!(timeout(IO_WAIT, sink.send(msg)).await, Ok(Ok(())))
}

fn wire_close(frame: Option<CloseFrame>) -> Wire {
    Wire::Close(frame.map(|f| ws::protocol::CloseFrame {
        code: f.code.into(),
        reason: f.reason.as_str().into(),
    }))
}

fn client_close(frame: Option<ws::protocol::CloseFrame>) -> Message {
    Message::Close(frame.map(|f| CloseFrame {
        code: f.code.into(),
        reason: f.reason.as_str().into(),
    }))
}

async fn end(client: &mut WebSocket, peer: &mut Peer, code: u16, reason: &'static str) {
    let close = CloseFrame {
        code,
        reason: reason.into(),
    };
    tokio::join!(
        send(client, Message::Close(Some(close.clone()))),
        send(peer, wire_close(Some(close)))
    );
}

// Both WebSocket libraries automatically acknowledge local pings. Mirror
// the ping but don't forward its second (automatic) acknowledgement twice.
#[derive(Default)]
struct Pings(VecDeque<Bytes>);
impl Pings {
    fn push(&mut self, data: &Bytes) {
        if self.0.len() == 16 {
            self.0.pop_front();
        }
        self.0.push_back(data.clone());
    }
    fn answered(&mut self, data: &Bytes) -> bool {
        if let Some(pos) = self.0.iter().position(|p| p == data) {
            self.0.remove(pos);
            return true;
        }
        false
    }
}

async fn relay(mut client: WebSocket, mut peer: Peer, mut session: Session) {
    let mut to_peer = Pings::default();
    let mut to_client = Pings::default();
    let mut waiting = true;
    let deadline = tokio::time::sleep(FIRST_FRAME);
    tokio::pin!(deadline);
    loop {
        enum Event {
            FirstFrameTimeout,
            Client(Option<Result<Message, axum::Error>>),
            Upstream(Option<Result<Wire, ws::Error>>),
        }
        let event = tokio::select! {
            _ = &mut deadline, if waiting => Event::FirstFrameTimeout,
            frame = client.recv() => Event::Client(frame),
            frame = peer.next() => Event::Upstream(frame),
        };
        match event {
            Event::FirstFrameTimeout => {
                end(&mut client, &mut peer, 1001, "first-frame timeout").await;
                break;
            }
            Event::Client(client_msg) => {
                let msg = match client_msg {
                    Some(Ok(msg)) => msg,
                    Some(Err(e)) => {
                        let inner = e.into_inner();
                        let code = if matches!(
                            inner.downcast_ref::<ws::Error>(),
                            Some(ws::Error::Capacity(_))
                        ) {
                            1009
                        } else {
                            1002
                        };
                        end(&mut client, &mut peer, code, "invalid client frame").await;
                        break;
                    }
                    None => {
                        end(&mut client, &mut peer, 1001, "client disconnected").await;
                        break;
                    }
                };
                let outgoing = match msg {
                    Message::Text(text) if session.bypass => {
                        waiting = false;
                        Wire::text(text.as_str().to_owned())
                    }
                    Message::Text(text) => {
                        waiting = false;
                        // Parsing, compression, and SQLite writes must not block
                        // the Tokio worker processing unrelated connections.
                        let result = tokio::task::spawn_blocking(move || {
                            let mut session = session;
                            let rewritten = session.rewrite(text.as_str());
                            (session, text, rewritten)
                        })
                        .await;
                        let Ok((restored, text, rewritten)) = result else {
                            end(&mut client, &mut peer, 1011, "frame processing failed").await;
                            break;
                        };
                        session = restored;
                        if let Some((encoded, model, summary)) = rewritten {
                            if !send(&mut peer, Wire::text(encoded)).await {
                                break;
                            }
                            session.booked(&model, &summary);
                            continue;
                        }
                        Wire::text(text.as_str().to_owned())
                    }
                    Message::Binary(data) => {
                        waiting = false;
                        session.first = false;
                        Wire::Binary(data)
                    }
                    Message::Ping(data) => {
                        to_peer.push(&data);
                        Wire::Ping(data)
                    }
                    Message::Pong(data) if to_client.answered(&data) => continue,
                    Message::Pong(data) => Wire::Pong(data),
                    Message::Close(frame) => {
                        let _ = timeout(IO_WAIT, client.flush()).await;
                        send(&mut peer, wire_close(frame)).await;
                        break;
                    }
                };
                if !send(&mut peer, outgoing).await {
                    break;
                }
            }
            Event::Upstream(peer_msg) => {
                let msg = match peer_msg {
                    Some(Ok(msg)) => msg,
                    Some(Err(ws::Error::Capacity(_))) => {
                        end(&mut client, &mut peer, 1009, "provider frame too large").await;
                        break;
                    }
                    _ => {
                        end(&mut client, &mut peer, 1011, "provider disconnected").await;
                        break;
                    }
                };
                let outgoing = match msg {
                    Wire::Text(text) => {
                        session.observe(&text);
                        Message::Text(text.as_str().into())
                    }
                    Wire::Binary(data) => Message::Binary(data),
                    Wire::Ping(data) => {
                        to_client.push(&data);
                        Message::Ping(data)
                    }
                    Wire::Pong(data) if to_peer.answered(&data) => continue,
                    Wire::Pong(data) => Message::Pong(data),
                    Wire::Close(frame) => {
                        let _ = timeout(IO_WAIT, peer.flush()).await;
                        send(&mut client, client_close(frame)).await;
                        break;
                    }
                    Wire::Frame(_) => continue,
                };
                if !send(&mut client, outgoing).await {
                    break;
                }
            }
        }
    }
}
