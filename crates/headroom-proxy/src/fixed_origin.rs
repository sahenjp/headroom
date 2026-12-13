//! Dedicated fixed-origin profile. No provider routing, credential
//! discovery, CCR or fallback to a public API. The optional off-mode
//! interceptor handles request admission and bounded metadata only.
#[path = "fixed_compression.rs"]
mod fixed_compression;
pub use fixed_compression::Interceptor;
use fixed_compression::Policy;
#[path = "fixed_observability.rs"]
mod fixed_observability;
#[path = "fixed_rollout.rs"]
mod fixed_rollout;
use fixed_observability::Observability;

use super::{
    build_upstream_response, error_response, json_response, metrics_endpoint, security_middleware,
    websocket, HeaderMap, Method, ProxyConfig, ProxyState, Request, Response, SharedState,
    StatusCode,
};
use axum::extract::State;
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

#[derive(Clone)]
struct Target {
    base: Url,
    client: Client,
    max_body: usize,
    interceptor: Option<Policy>,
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
        self.run_profile(shutdown, requested, interceptor, false)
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
        self.run_profile(shutdown, requested, Some(interceptor), true)
            .await
    }

    async fn run_profile<F>(
        self,
        shutdown: F,
        requested: bool,
        interceptor: Option<Interceptor>,
        tables: bool,
    ) -> std::io::Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if !self.listen.ip().is_loopback() {
            return Err(invalid(
                "the fixed-origin listener requires a loopback address",
            ));
        }
        if self.max_body_bytes == 0 || self.max_body_bytes > 128 * 1024 * 1024 {
            return Err(invalid("max body must be between 1 byte and 128 MiB"));
        }
        let mut interceptor = interceptor
            .map(|config| Policy::new(config, self.max_body_bytes))
            .transpose()?;
        let ws = websocket::Settings::fixed(self.max_body_bytes, &self.upstream)
            .ok_or_else(|| invalid("invalid fixed upstream or CA bundle"))?;
        let base = Url::parse(&self.upstream)
            .map_err(|_| invalid("upstream must be HTTPS or loopback HTTP"))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(invalid("upstream must be HTTPS or loopback HTTP"));
        }
        if tables {
            let local = match base.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            };
            if !local {
                return Err(invalid("tables-046 requires a literal loopback upstream"));
            }
            interceptor
                .as_mut()
                .ok_or_else(|| invalid("tables-046 requires an interceptor"))?
                .local_tables = true;
        }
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
            client,
            max_body: self.max_body_bytes,
            interceptor,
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
            .route(
                "/rollout/status",
                fixed_rollout::route(
                    requested || self.enable_responses_streaming,
                    self.enable_responses_streaming,
                ),
            )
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
        && super::configured_proxy_token().is_some()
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
            || name.as_str().starts_with("x-headroom-")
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
    let selected = t.interceptor.as_ref().and_then(|policy| {
        Policy::select(req.method(), path, req.headers()).map(|lane| (policy, lane))
    });
    let (parts, body) = req.into_parts();
    let max = selected.map_or(t.max_body, |(policy, _)| policy.max);
    let reject = || {
        use axum::response::IntoResponse;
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
    let mut outgoing = filtered(&parts.headers);
    let (bytes, model) = match selected {
        Some((policy, lane)) if !fixed_compression::protected_query(parts.uri.query()) => {
            policy.apply(lane, &parts.headers, &mut outgoing, bytes)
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
        Ok(r) if responses && !t.enable_responses_streaming => {
            let status = r.status();
            let headers = r.headers().clone();
            let mut out = Response::new(axum::body::Body::from_stream(r.bytes_stream()));
            *out.status_mut() = status;
            super::copy_response_headers(&mut out, &headers);
            out
        }
        Ok(r) => build_upstream_response(state, r, None, "fixed", "fixed", None, None),
        Err(e) if e.is_timeout() => error_response(StatusCode::GATEWAY_TIMEOUT, "upstream timeout"),
        Err(_) => error_response(StatusCode::BAD_GATEWAY, "upstream unavailable"),
    };
    if let Some(model) = model {
        response.extensions_mut().insert(model);
    }
    response
}
