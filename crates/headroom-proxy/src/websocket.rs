//! Authenticated Responses and fixed-path WebSocket relay. The upstream is *only* the
//! configured OpenAI base, never a request header. See v0.46.0's
//! headroom/proxy/handlers/openai.py and headroom/proxy/ws_headers.py.
use std::collections::{HashMap, VecDeque};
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
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};

use super::{
    bypass, client_label, error_response, header_vec, parse_provider_body, provider_path,
    record_savings, sanitize_model_id, sanitize_project, SharedState,
};
use crate::compress_request::{CompressOutcome, CompressionSummary};
use crate::upstream::{join_base_and_path, sanitized_request_headers};

type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;
const FIRST_FRAME: Duration = Duration::from_secs(60);
const IO_WAIT: Duration = Duration::from_secs(30);
const BETA: &str = "responses_websockets=2026-02-06";
const MAX_TOOL_IDS: usize = 512;

#[derive(Clone, Copy)]
pub(super) struct Limits(pub usize);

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Responses,
    Realtime,
    Echo,
}

impl Destination {
    fn path(self) -> &'static str {
        match self {
            Self::Responses => "/v1/responses",
            Self::Realtime => "/v1/realtime",
            Self::Echo => "/ws",
        }
    }
}

fn handshake(
    base: &str,
    uri: &Uri,
    headers: &HeaderMap,
    route: Destination,
) -> Option<ws::handshake::client::Request> {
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
    let endpoint = join_base_and_path(url.as_str(), &provider_path(route.path(), uri));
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
            "openai-beta" if route == Destination::Responses => {
                for token in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !betas.iter().any(|s: &String| s.eq_ignore_ascii_case(token)) {
                        betas.push(token.to_owned());
                    }
                }
            }
            "x-openai-internal-codex-responses-lite" | "x-codex-turn-metadata" | "cookie" => {}
            name if name.starts_with("sec-websocket-") || name.starts_with("x-headroom-") => {}
            _ => {
                out.append(
                    HeaderName::from_bytes(name.as_bytes()).ok()?,
                    HeaderValue::from_str(&value).ok()?,
                );
            }
        }
    }
    if route == Destination::Responses {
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
    Extension(Limits(limit)): Extension<Limits>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    open(state, limit, uri, headers, upgrade, Destination::Responses).await
}

/// Only the v0.46.0 /ws echo contract and the OpenAI Realtime role are
/// supported here. An unknown Upgrade must not fall back to HTTP forwarding.
pub(super) async fn raw_upgrade(state: SharedState, req: Request, path_query: &str) -> Response {
    let route = match path_query.split('?').next() {
        Some("/ws") => Destination::Echo,
        Some("/v1/realtime") => Destination::Realtime,
        _ => return error_response(StatusCode::NOT_FOUND, "unsupported WebSocket route"),
    };
    let (mut parts, _) = req.into_parts();
    let Some(&Limits(limit)) = parts.extensions.get::<Limits>() else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "WebSocket limits unavailable",
        );
    };
    let Ok(upgrade) = WebSocketUpgrade::from_request_parts(&mut parts, &state).await else {
        return error_response(StatusCode::BAD_REQUEST, "invalid WebSocket upgrade");
    };
    open(state, limit, parts.uri, parts.headers, upgrade, route).await
}

async fn open(
    state: SharedState,
    limit: usize,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
    route: Destination,
) -> Response {
    let Some(request) = handshake(state.upstream.openai_base(), &uri, &headers, route) else {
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
    let (peer, response) = match timeout(
        IO_WAIT,
        connect_async_with_config(request, Some(config), true),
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
        bypass: route != Destination::Responses || bypass(&headers),
        native_wire: super::native_wire_enabled(),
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
    flatten: bool,
    usage_pending: bool,
    first: bool,
    // Never retain request bodies, credentials, arguments or output text.
    calls: HashMap<String, bool>,
    exhausted: bool,
}

impl Session {
    fn remember(&mut self, call: &Value) {
        if self.exhausted
            || !matches!(
                call["type"].as_str(),
                Some(
                    "function_call" | "custom_tool_call" | "local_shell_call" | "apply_patch_call"
                )
            )
        {
            return;
        }
        let Some(id) = call["call_id"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        if id.len() > 512 || (!self.calls.contains_key(id) && self.calls.len() >= MAX_TOOL_IDS) {
            self.exhausted = true;
            return;
        }
        let protected = crate::responses::is_protected_call(call, &self.state.config);
        self.calls
            .entry(id.to_string())
            .and_modify(|old| *old |= protected)
            .or_insert(protected);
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
        if frame["type"] != "response.create"
            && !(first && frame.get("type").is_none() && frame.get("input").is_some())
        {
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
        // A native change must splice bytes from the original flat frame;
        // never normalize an outer envelope or enter a second transform.
        if self.native_wire && frame.get("response").is_some() {
            return None;
        }
        let flatten =
            self.flatten && frame["type"] == "response.create" && frame["response"].is_object();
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
                .unwrap_or(true)
        });
        if self.native_wire {
            if self.exhausted || uncertain || history.is_empty() {
                return None;
            }
            let config = super::responses_config(&self.state, original);
            let (bytes, summary) = crate::responses::compress_native_frame(
                raw.as_bytes(),
                &config,
                self.state.store.as_ref(),
            )?;
            return Some((String::from_utf8(bytes).ok()?, model, Some(summary)));
        }
        let stripped = crate::responses::strip_orphaned_web_search_calls(original);
        let payload = stripped.as_ref().unwrap_or(original);
        let mut summary = None;
        let mut updated = None;
        if !self.exhausted && !uncertain && !history.is_empty() {
            let config = super::responses_config(&self.state, payload);
            if let Ok(CompressOutcome::Compressed {
                body,
                summary: savings,
            }) = crate::responses::compress_responses_body(
                payload,
                &config,
                self.state.store.as_ref(),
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
        let encoded = serde_json::to_string(&frame).ok()?;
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
