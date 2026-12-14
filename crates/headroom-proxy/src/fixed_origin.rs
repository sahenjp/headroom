//! Dedicated fixed-origin profile. No provider routing, credential
//! discovery, CCR or fallback to a public API. The optional off-mode
//! interceptor handles request admission and bounded metadata only.
#[path = "fixed_compression.rs"]
mod fixed_compression;
pub use fixed_compression::Interceptor;
use fixed_compression::{fixed_tool_text::Archive, Policy};
#[path = "fixed_eventstream.rs"]
mod fixed_eventstream;
#[path = "fixed_observability.rs"]
mod fixed_observability;
#[path = "fixed_rollout.rs"]
mod fixed_rollout;
#[path = "fixed_vertex.rs"]
mod fixed_vertex;
use fixed_observability::Observability;
pub use fixed_rollout::{Rollout, RolloutChannel, RolloutFeatures};
pub use fixed_vertex::VertexCaller;

use super::{
    build_upstream_response, error_response, json_response, metrics_endpoint, security_middleware,
    websocket, HeaderMap, Method, ProxyConfig, ProxyState, Request, Response, SharedState,
    StatusCode,
};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{any, get};
use axum::{middleware, Extension, Router};
use reqwest::{Client, Url};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

pub struct FixedOrigin {
    pub listen: SocketAddr,
    pub stats: bool,
    pub stats_path: Option<std::path::PathBuf>,
    pub enable_conversations_passthrough: bool,
    pub log_level: String,
    pub metrics_require_loopback: bool,
    pub enable_responses_streaming: bool,
    pub upstream: String,
    pub max_body_bytes: usize,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub shutdown_timeout: Duration,
}

/// Opt-in controls for one listener. Old constructors remain stable.
pub struct FixedProfile {
    rollout: Rollout,
    listener_key: Option<super::ListenerKey>,
    local_diagnostics: bool,
    interceptor: Option<Interceptor>,
    tables: bool,
    tools: Option<std::path::PathBuf>,
    vertex: Option<VertexCaller>,
    validate_bedrock_crc: bool,
    preserve_host: bool,
    enforce_auth_mode_policy: bool,
    cache_control_auto_frozen: bool,
}

impl FixedProfile {
    pub fn new(rollout: Rollout, interceptor: Option<Interceptor>) -> Self {
        Self {
            rollout,
            listener_key: None,
            local_diagnostics: false,
            interceptor,
            tables: false,
            tools: None,
            vertex: None,
            validate_bedrock_crc: false,
            preserve_host: false,
            enforce_auth_mode_policy: true,
            cache_control_auto_frozen: true,
        }
    }

    /// Override only this listener's token. Validate before bind and keep
    /// the verifier out of all public observations.
    pub fn with_proxy_token(mut self, raw: &str) -> std::io::Result<Self> {
        if !(1..=4096).contains(&raw.len())
            || raw.starts_with("--")
            || !raw.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(invalid("invalid listener token"));
        }
        self.listener_key = Some(super::ListenerKey::new(raw));
        Ok(self)
    }

    /// Diagnostic hint replay to a literal loopback HTTP peer only.
    /// Listener credentials and arbitrary internal fields still cannot pass.
    pub fn with_local_diagnostics(mut self) -> Self {
        self.local_diagnostics = true;
        self
    }

    pub fn with_local_tables(mut self) -> Self {
        self.tables = true;
        self
    }

    /// Local only. Persist selected originals to a fresh, private archive.
    pub fn with_archived_tools(mut self, directory: std::path::PathBuf) -> Self {
        self.tools = Some(directory);
        self
    }

    /// Only active local profiles derive an Anthropic frozen prefix.
    /// Disabling this benchmark gate does not authorize other mutations.
    pub fn with_cache_control_auto_frozen(mut self, enabled: bool) -> Self {
        self.cache_control_auto_frozen = enabled;
        self
    }

    /// Change only the selected compression policy, never identity checks,
    /// metadata eligibility or the listener's protected-input handling.
    pub fn with_auth_mode_policy(mut self, enabled: bool) -> Self {
        self.enforce_auth_mode_policy = enabled;
        self
    }

    /// Pass only a validated listener Host to a pinned literal loopback HTTP receiver.
    pub fn preserve_local_host(mut self) -> Self {
        self.preserve_host = true;
        self
    }

    /// Verify raw Bedrock streaming responses before forwarding each frame.
    /// Does not activate native signing or alter the destination.
    pub fn with_bedrock_crc_validation(mut self) -> Self {
        self.validate_bedrock_crc = true;
        self
    }

    /// Dedicated caller-bearer scope; no generic relay or ADC. Only
    /// synthetic loopback fixtures can opt in to reversible tables.
    pub fn with_vertex_caller(mut self, config: VertexCaller) -> Self {
        self.vertex = Some(config);
        self
    }
}

#[derive(Clone)]
struct Target {
    base: Url,
    local_diagnostics: bool,
    client: Client,
    max_body: usize,
    interceptor: Option<Policy>,
    tool_archive: Option<Archive>,
    vertex: Option<fixed_vertex::Scope>,
    validate_bedrock_crc: bool,
    preserve_host: bool,
    enforce_auth_mode_policy: bool,
    listen: SocketAddr,
    metrics_require_loopback: bool,
    enable_responses_streaming: bool,
}

fn invalid(reason: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, reason)
}

impl FixedOrigin {
    /// No non-loopback bind or ambient system proxy. The configured URL
    /// is the only possible destination for this listener.
    pub async fn run<F>(self, shutdown: F) -> std::io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let requested = self.enable_responses_streaming;
        self.run_with_response_request(shutdown, requested).await
    }

    /// Keep the CLI's pre-veto request for the local rollout snapshot.
    /// Only the resolved listener setting controls stream observation.
    pub async fn run_with_response_request<F>(
        self,
        shutdown: F,
        requested: bool,
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.run_with_interceptor(shutdown, requested, None).await
    }

    /// Opt in without changing run() or existing fixed-origin constructors.
    pub async fn run_with_interceptor<F>(
        self,
        shutdown: F,
        requested: bool,
        interceptor: Option<Interceptor>,
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let rollout = Rollout::for_streaming(requested, self.enable_responses_streaming);
        self.run_with_profile(shutdown, FixedProfile::new(rollout, interceptor))
            .await
    }

    /// Local, independently reversible flat tables only. Never a remote
    /// destination, a provider dispatch or the full live_zone algorithm.
    pub async fn run_with_local_tables<F>(
        self,
        shutdown: F,
        requested: bool,
        interceptor: Interceptor,
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let rollout = Rollout::for_streaming(requested, self.enable_responses_streaming);
        self.run_with_profile(
            shutdown,
            FixedProfile::new(rollout, Some(interceptor)).with_local_tables(),
        )
        .await
    }

    /// Serve the prevalidated policy; never advertise a switch inconsistent
    /// with stream observation, even for library callers.
    pub async fn run_with_profile<F>(
        self,
        shutdown: F,
        profile: FixedProfile,
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let FixedProfile {
            rollout,
            listener_key,
            local_diagnostics,
            interceptor,
            tables,
            tools,
            vertex,
            validate_bedrock_crc,
            preserve_host,
            enforce_auth_mode_policy,
            cache_control_auto_frozen,
        } = profile;
        if rollout.responses_enabled() != self.enable_responses_streaming {
            return Err(invalid("listener and rollout streaming decisions differ"));
        }
        if !self.listen.ip().is_loopback() {
            return Err(invalid(
                "the fixed-origin listener requires a loopback address",
            ));
        }
        if self.max_body_bytes == 0 || self.max_body_bytes > 128 * 1024 * 1024 {
            return Err(invalid("max body must be between 1 byte and 128 MiB"));
        }
        let vertex = vertex
            .map(|config| fixed_vertex::Scope::new(config, &self.upstream, self.max_body_bytes))
            .transpose()?;
        if let Some(scope) = &vertex {
            if validate_bedrock_crc {
                return Err(invalid("Bedrock CRC validation is incompatible with Vertex"));
            }
            let local_tables = tables
                && interceptor.is_some()
                && scope.is_fixture()
                && listener_key.is_none()
                && super::configured_proxy_token()
                    .is_some_and(|t| t.len() >= 16 && t.bytes().all(|b| b.is_ascii_graphic()));
            if ((interceptor.is_some() || tables) && !local_tables)
                || tools.is_some()
                || std::env::var_os("HEADROOM_CA_BUNDLE").is_some_and(|s| !s.is_empty())
            {
                return Err(invalid(
                    "Vertex rejects custom trust roots and non-fixture interceptors; tables require a protected loopback fixture",
                ));
            }
        }
        let mut interceptor = interceptor
            .map(|config| Policy::new(config, self.max_body_bytes, &self.log_level))
            .transpose()?;
        if preserve_host && (vertex.is_some() || !literal_http_loopback(&self.upstream)) {
            return Err(invalid(
                "preserving Host requires a literal loopback HTTP origin without Vertex",
            ));
        }
        if local_diagnostics
            && (vertex.is_some() || preserve_host || !literal_http_loopback(&self.upstream))
        {
            return Err(invalid("header diagnostics require a literal loopback HTTP origin without Vertex or Host preservation"));
        }
        if tools.is_some() && listener_key.is_some() {
            return Err(invalid(
                "tool-text-046 requires an environment-only listener token",
            ));
        }
        let ws = websocket::Settings::fixed(self.max_body_bytes, &self.upstream)
            .ok_or_else(|| invalid("invalid fixed upstream or CA bundle"))?;
        let base = Url::parse(&self.upstream)
            .map_err(|_| invalid("upstream must be HTTPS or loopback HTTP"))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(invalid("upstream must be HTTPS or loopback HTTP"));
        }
        if tables || tools.is_some() {
            let local = match base.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if !local {
                return Err(invalid(
                    "local compression requires a literal loopback upstream",
                ));
            }
            interceptor
                .as_mut()
                .ok_or_else(|| invalid("local compression requires an interceptor"))?
                .configure_local(tables, cache_control_auto_frozen, &self.log_level);
        }
        if tools.is_some()
            && (tables
                || std::env::var_os("HEADROOM_STATELESS").is_some()
                || !super::configured_proxy_token()
                    .is_some_and(|t| t.len() >= 16 && t.bytes().all(|b| b.is_ascii_graphic())))
        {
            return Err(invalid("tool-text-046 requires a private HEADROOM_PROXY_TOKEN (16+ visible ASCII bytes) and HEADROOM_STATELESS unset"));
        }
        // Pin the verifier for modes that require it throughout their
        // lifetime. A later environment change cannot silently remove it.
        let listener_key = if local_diagnostics || tools.is_some() || (vertex.is_some() && tables) {
            let verifier = listener_key.or_else(|| {
                super::configured_proxy_token().map(|token| super::ListenerKey::new(&token))
            });
            if !verifier.is_some_and(|key| key.private) {
                return Err(invalid(
                    "a private listener token (16+ visible ASCII bytes) is required",
                ));
            }
            verifier
        } else {
            listener_key
        };
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(self.connect_timeout)
            .timeout(self.timeout);
        if base.scheme() == "https" {
            for cert in websocket::configured_certs().ok_or_else(|| invalid("invalid CA bundle"))? {
                builder = builder.add_root_certificate(
                    reqwest::Certificate::from_der(cert.as_ref())
                        .map_err(|_| invalid("invalid CA certificate"))?,
                );
            }
        }
        let client = builder
            .build()
            .map_err(|_| invalid("could not initialize the fixed-origin client"))?;
        let listener = tokio::net::TcpListener::bind(self.listen).await?;
        let listen = listener.local_addr()?;
        if base.port_or_known_default() == Some(listen.port())
            && base.host().is_some_and(|host| match host {
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
                url::Host::Domain(d) => d.trim_end_matches('.') == "localhost",
            })
        {
            return Err(invalid("loopback upstream and listener ports must differ"));
        }
        let state = Arc::new(ProxyState::new(ProxyConfig {
            anthropic_base: self.upstream.clone(),
            openai_base: self.upstream,
            stateless: true,
            ..Default::default()
        }));
        // Register only the series actually observed by this listener. The
        // upstream __init__ sentinel makes a cold scrape distinguishable
        // from an unregistered counter without pretending a request ran.
        state.metrics.add(
            "proxy_response_status_count_total",
            &[("status", "__init__")],
            0,
        );
        state
            .metrics
            .add("proxy_service_tier_count_total", &[("tier", "__init__")], 0);
        let target = Target {
            base,
            local_diagnostics,
            client,
            max_body: self.max_body_bytes,
            interceptor,
            tool_archive: tools.map(Archive::create).transpose()?,
            vertex,
            validate_bedrock_crc,
            preserve_host,
            enforce_auth_mode_policy,
            metrics_require_loopback: self.metrics_require_loopback,
            enable_responses_streaming: self.enable_responses_streaming,
            listen,
        };
        let obs = Observability::new(
            self.stats,
            self.stats_path,
            self.enable_conversations_passthrough,
            &self.log_level,
        )?;
        let mut app = Router::new()
            .route("/healthz", get(healthz))
            .route("/livez", get(healthz))
            .route("/readyz", get(healthz))
            .route("/healthz/upstream", get(healthz_upstream))
            .route("/metrics", get(metrics_endpoint))
            .route("/rollout/status", rollout.route())
            .route("/v1/chat/completions", axum::routing::post(forward))
            .route("/v1/responses", axum::routing::post(forward))
            .fallback(any(forward));
        if self.enable_conversations_passthrough {
            use axum::routing::post;
            app = app
                .route("/v1/conversations", post(forward))
                .route(
                    "/v1/conversations/{id}",
                    get(forward).post(forward).delete(forward),
                )
                .route("/v1/conversations/{id}/items", post(forward).get(forward))
                .route(
                    "/v1/conversations/{id}/items/{item}",
                    get(forward).delete(forward),
                );
        }
        let app = obs
            .wrap(app)
            .layer(middleware::from_fn(security_middleware))
            .layer(middleware::from_fn(local_only))
            .layer(Extension(target))
            .layer(Extension(ws))
            .with_state(state);
        let app = if let Some(key) = listener_key {
            app.layer(Extension(key))
        } else {
            app
        };
        obs.announce(listen);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.await;
        });
        let task = std::future::IntoFuture::into_future(server);
        tokio::pin!(task);
        let result = tokio::select! {
            result=&mut task => result,
            _=shutdown => {
                let _ = stop_tx.send(());
                match tokio::time::timeout(self.shutdown_timeout,&mut task).await {
                    Ok(result)=>result,
                    Err(_)=>Err(std::io::Error::new(std::io::ErrorKind::TimedOut,"graceful shutdown timed out")),
                }
            }
        };
        obs.flush();
        result
    }
}

// Check the original authority as well as the URL parser's interpretation.
// Short, decimal, hex or otherwise normalized IPv4 spellings are not literals
// here. The usual fixed endpoint validation still runs afterwards.
fn literal_http_loopback(raw: &str) -> bool {
    let Some(authority) = raw
        .strip_prefix("http://")
        .and_then(|s| s.split('/').next())
    else {
        return false;
    };
    !authority.contains('@')
        && authority
            .parse::<axum::http::uri::Authority>()
            .is_ok_and(|a| {
                a.host()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            })
}

fn can_preserve_host(req: &Request, listen: SocketAddr) -> bool {
    // local_only has already enforced a single Host. Do not forward
    // ambiguous ports or a Connection-nominated header, even locally.
    let local_peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .is_some_and(|peer| peer.0.ip().is_loopback());
    let headers = req.headers();
    local_peer
        && !headers.contains_key("upgrade")
        && headers.get_all("connection").iter().all(|v| {
            v.to_str()
                .is_ok_and(|s| !s.split(',').any(|t| t.trim().eq_ignore_ascii_case("host")))
        })
        && headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|h| {
                h == listen.to_string()
                    || h.eq_ignore_ascii_case(&format!("localhost:{}", listen.port()))
                    || (listen.port() == 80
                        && (h.eq_ignore_ascii_case("localhost")
                            || h == listen.to_string().trim_end_matches(":80")))
            })
}

async fn local_only(
    Extension(t): Extension<Target>,
    req: Request,
    next: middleware::Next,
) -> Response {
    // A loopback TCP peer alone is not sufficient: also reject browser
    // requests carrying a rebound Host or a client-selected destination.
    let headers = req.headers();
    let valid_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.contains('@'))
        .and_then(|s| s.parse::<axum::http::uri::Authority>().ok())
        .is_some_and(|h| {
            h.port_u16().unwrap_or(80) == t.listen.port()
                && (h.host().eq_ignore_ascii_case("localhost")
                    || h.host()
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .ok()
                        == Some(t.listen.ip()))
        });
    if !valid_host || headers.get_all("host").iter().count() != 1 || req.uri().authority().is_some()
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "invalid fixed-origin listener authority",
        );
    }
    if headers.contains_key("x-headroom-base-url")
        || headers.contains_key("x-headroom-bedrock")
        || headers.contains_key("x-bedrock-gateway-token")
        || req.method() == Method::CONNECT
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid fixed-origin request");
    }
    let path = req.uri().path();
    if path == "/metrics"
        && t.metrics_require_loopback
        && !req
            .extensions()
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .is_some_and(|peer| peer.0.ip().is_loopback())
    {
        return error_response(StatusCode::FORBIDDEN, "metrics require a loopback peer");
    }
    if req.method() == Method::GET && path == "/healthz" {
        return healthz().await;
    }
    // The Anthropic SDK reachability probe cannot send the listener token.
    // Answer it locally; neither its headers nor its body can reach a provider.
    if matches!(*req.method(), Method::GET | Method::HEAD)
        && (req.extensions().get::<super::ListenerKey>().is_some()
            || super::configured_proxy_token().is_some())
        && (path == "/api/hello"
            || path
                .strip_prefix("/p/")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(project, rest)| !project.is_empty() && rest == "api/hello"))
    {
        return Response::new(axum::body::Body::empty());
    }
    next.run(req).await
}

async fn healthz() -> Response {
    json_response(
        StatusCode::OK,
        &json!({"ok":true,"service":"headroom-proxy"}),
    )
}

async fn healthz_upstream(Extension(t): Extension<Target>) -> Response {
    if t.vertex.is_some() {
        return error_response(StatusCode::NOT_FOUND, "outside Vertex scope");
    }
    let mut url = t.base;
    url.set_path("/healthz");
    match t.client.get(url).send().await {
        Ok(r) if r.status().is_success() => json_response(StatusCode::OK, &json!({"ok":true})),
        Ok(r) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok":false,"upstream_status":r.status().as_u16()}),
        ),
        Err(_) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"ok":false,"error":"upstream unavailable"}),
        ),
    }
}

fn filtered(headers: &HeaderMap) -> HeaderMap {
    filtered_for(headers, false)
}

// Keep a finite vocabulary even in diagnostic mode. User, session, project,
// routing and credential fields are never copied into this local exception.
fn diagnostic_hint(headers: &HeaderMap, name: &str) -> bool {
    let values = headers.get_all(name);
    let mut it = values.iter();
    let Some(raw) = it.next().and_then(|s| s.to_str().ok()) else {
        return false;
    };
    if it.next().is_some() {
        return false;
    }
    let words: &[&str] = match name {
        "x-headroom-bypass" | "x-headroom-no-store" => {
            &["0", "1", "true", "false", "yes", "no", "on", "off"]
        }
        "x-headroom-mode" => &["cache", "token", "passthrough"],
        _ => return false,
    };
    words.iter().any(|word| word.eq_ignore_ascii_case(raw))
}

fn filtered_for(headers: &HeaderMap, diagnostics: bool) -> HeaderMap {
    let mut out = HeaderMap::new();
    let nominated: Vec<_> = headers
        .get_all("connection")
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for (name, val) in headers {
        if crate::upstream::is_hop_by_hop(name.as_str(), &nominated)
            || (name.as_str().starts_with("x-headroom-")
                && !(diagnostics && diagnostic_hint(headers, name.as_str())))
            || name.as_str().starts_with("x-forwarded-")
            || matches!(
                name.as_str(),
                "x-bedrock-gateway-token" | "x-real-ip" | "forwarded"
            )
        {
            continue;
        }
        out.append(name.clone(), val.clone());
    }
    out
}

async fn forward(
    State(state): State<SharedState>,
    Extension(t): Extension<Target>,
    req: Request,
) -> Response {
    if let Some(vertex) = &t.vertex {
        return vertex.forward(&t, req).await;
    }
    if t.preserve_host && !can_preserve_host(&req, t.listen) {
        return error_response(StatusCode::BAD_REQUEST, "cannot preserve this Host");
    }
    let path = req.uri().path();
    if req
        .headers()
        .get("upgrade")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
    {
        let path = path.to_owned();
        return websocket::raw_upgrade(state, req, &path).await;
    }
    let Some(endpoint) = websocket::raw_endpoint(&t.base, path, req.uri().query()) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid upstream path");
    };
    let Ok(url) = Url::parse(&endpoint) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid upstream path");
    };
    if url.origin() != t.base.origin() || url.as_str() != endpoint {
        return error_response(StatusCode::BAD_REQUEST, "upstream path cannot be preserved");
    }
    let responses = path == "/v1/responses";
    let check_crc = t.validate_bedrock_crc && fixed_eventstream::selected(req.method(), path);
    let selected = t.interceptor.as_ref().and_then(|policy| {
        Policy::select(req.method(), path, req.headers()).map(|lane| {
            let mode = req
                .extensions()
                .get::<fixed_observability::ModeDecision>()
                .copied()
                .unwrap_or_else(|| {
                    fixed_observability::ModeDecision::new(
                        req.headers(),
                        t.enforce_auth_mode_policy,
                    )
                });
            (policy, lane, mode)
        })
    });
    let (parts, body) = req.into_parts();
    let max = selected.map_or(t.max_body, |(policy, _, _)| policy.max);
    let reject = || {
        if selected.is_some() {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds configured limit",
            )
                .into_response()
        } else {
            error_response(StatusCode::PAYLOAD_TOO_LARGE, "body limit exceeded")
        }
    };
    if selected.is_some()
        && parts
            .headers
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > max as u64)
    {
        return reject();
    }
    let Ok(bytes) = axum::body::to_bytes(body, max).await else {
        return reject();
    };
    let diagnostics = t.local_diagnostics
        && parts
            .extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .is_some_and(|peer| peer.0.ip().is_loopback())
        && parts.uri.query().is_none()
        && !super::immutable_body(&parts.headers)
        && !parts.headers.keys().any(|name| {
            matches!(
                name.as_str(),
                "origin" | "cookie" | "upgrade" | "x-signature" | "x-api-signature"
            ) || name.as_str().starts_with("x-amz-")
                || name.as_str().starts_with("x-goog-")
        })
        && parts
            .headers
            .get_all("connection")
            .iter()
            .all(|h| h.to_str().is_ok());
    let mut outgoing = filtered_for(&parts.headers, diagnostics);
    if t.preserve_host {
        outgoing.insert(
            axum::http::header::HOST,
            parts.headers[axum::http::header::HOST].clone(),
        );
    }
    let (bytes, model) = match selected {
        Some((policy, lane, mode)) if !fixed_compression::protected_query(parts.uri.query()) => {
            let (wire, model, live_tail) =
                policy.apply(lane, &parts.headers, &mut outgoing, bytes, mode.auth);
            // No model on rejected, signed, bypassed or ambiguous bodies.
            // Never give the archive headers, query strings or browser traffic.
            let wire = if let Some(archive) = t.tool_archive.as_ref().filter(|_| {
                live_tail
                    && model.is_some()
                    && mode.policy.live_zone_compression_enabled()
                    && parts.uri.query().is_none()
                    && !parts.headers.keys().any(|h| {
                        matches!(
                            h.as_str(),
                            "x-headroom-bypass"
                                | "x-headroom-no-store"
                                | "cache-control"
                                | "pragma"
                                | "origin"
                        )
                    })
            }) {
                archive.apply(lane, wire).await
            } else {
                wire
            };
            (wire, model)
        }
        _ => (bytes, None),
    };
    if responses && !super::immutable_body(&parts.headers) {
        if let Some(tier) = super::parse_provider_body(&bytes)
            .as_ref()
            .and_then(|v| v["service_tier"].as_str())
            .map(crate::streaming::tier_label)
        {
            state
                .metrics
                .inc("proxy_service_tier_count_total", &[("tier", tier)]);
        }
    }
    let response = t
        .client
        .request(parts.method, url)
        .headers(outgoing)
        .body(bytes)
        .send()
        .await;
    let mut response = match response {
        Ok(r) if check_crc && r.status().is_success() => {
            fixed_eventstream::relay(r, t.max_body).await
        }
        Ok(r) if responses && !t.enable_responses_streaming => {
            let status = r.status();
            let headers = r.headers().clone();
            let mut out = Response::new(axum::body::Body::from_stream(r.bytes_stream()));
            *out.status_mut() = status;
            super::copy_response_headers(&mut out, &headers);
            out
        }
        Ok(r) => build_upstream_response(state, r, None, "fixed", "fixed", None, None),
        // Match the native transport contract before response headers.
        // Never interpolate the request URL, upstream or reqwest error.
        Err(e) if e.is_timeout() => {
            (StatusCode::GATEWAY_TIMEOUT, "upstream timeout").into_response()
        }
        Err(e) if e.is_connect() => {
            (StatusCode::BAD_GATEWAY, "upstream connection failed").into_response()
        }
        Err(_) => (StatusCode::BAD_GATEWAY, "upstream request failed").into_response(),
    };
    if let Some(model) = model {
        response.extensions_mut().insert(model);
    }
    response
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn hint_exceptions_are_narrow_and_singular() {
        let mut headers = HeaderMap::new();
        for (key, value, allow) in [
            ("x-headroom-bypass", "YES", true),
            ("x-headroom-no-store", "off", true),
            ("x-headroom-mode", "passthrough", true),
            ("x-headroom-mode", "true", false),
            ("x-headroom-bypass", "yes, true", false),
            ("x-headroom-user-id", "yes", false),
            ("x-headroom-token", "yes", false),
            ("x-headroom-proxy-token", "true", false),
        ] {
            headers.clear();
            headers.insert(key, HeaderValue::from_static(value));
            assert!(!filtered(&headers).contains_key(key));
            assert_eq!(filtered_for(&headers, true).contains_key(key), allow);
            headers.append(key, HeaderValue::from_static(value));
            assert!(!filtered_for(&headers, true).contains_key(key));
        }
        headers.clear();
        headers.insert(
            "connection",
            HeaderValue::from_static("Keep-Alive, X-Headroom-Bypass"),
        );
        headers.insert("x-headroom-bypass", HeaderValue::from_static("yes"));
        assert!(filtered_for(&headers, true).is_empty());
    }

    #[test]
    fn listener_verifiers_are_independent_and_short_tokens_cannot_enable_diagnostics() {
        let left = super::super::ListenerKey::new("first-fixture-key");
        let right = super::super::ListenerKey::new("second-fixture-key");
        assert!(left.private && right.private);
        assert!(left.matches("first-fixture-key") && !right.matches("first-fixture-key"));
        assert!(right.matches("second-fixture-key") && !left.matches("second-fixture-key"));
        for bad in [
            "true",
            "passthrough",
            "123456789012345",
            "123456789012345 ",
            "123456789012345\n",
        ] {
            assert!(!super::super::ListenerKey::new(bad).private);
        }
    }
}
