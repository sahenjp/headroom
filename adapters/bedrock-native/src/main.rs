//! Optional loopback Bedrock re-signer. This is a separate binary, not a
//! transparent credential source for the Headroom proxy. Never log requests,
//! provider diagnostics, model IDs, tokens, or the generated Authorization.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    sign, PayloadChecksumKind, SignableBody, SignableRequest, SigningSettings,
};
use aws_sigv4::sign::v4;
mod credentials;
mod eventstream;
mod messages;
mod metadata;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::Client;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

const AUTH: &str = "x-bedrock-gateway-token";
const BODY_LIMIT: usize = 128 * 1024 * 1024;
type ErrMsg = &'static str;

struct Signer {
    region: String,
    endpoint: Url,
    source: credentials::Source,
    stats: Arc<eventstream::Stats>,
    metadata: metadata::Metadata,
    allowed: BTreeSet<String>,
    gateway_digest: [u8; 32],
    http: Client,
}

// A configured host is not a per-request option. A signing endpoint that
// accepts arbitrary URLs becomes a credentialed forwarding service.
fn runtime_url(region: &str) -> Result<Url, ErrMsg> {
    if !region
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || region.len() > 40
        || !region.ends_with(|c: char| c.is_ascii_digit())
        || region.split('-').count() < 3
        || region.contains("--")
        || region.starts_with('-')
    {
        return Err("invalid Bedrock region");
    }
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    Url::parse(&format!("https://bedrock-runtime.{region}.{suffix}/"))
        .map_err(|_| "invalid Bedrock region")
}

fn valid_model(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 2048
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/+".contains(&b))
        && !id.split('/').any(|piece| matches!(piece, "" | "." | ".."))
}

fn static_value(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic())
}

fn client() -> Result<Client, ErrMsg> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(360))
        .build()
        .map_err(|_| "could not initialize HTTPS transport")
}

async fn configure(read: impl Fn(&str) -> Option<String>) -> Result<Signer, ErrMsg> {
    if read("HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE").as_deref() != Some("true") {
        return Err("native Bedrock is off; explicit opt-in is required");
    }
    let region = read("HEADROOM_PROXY_BEDROCK_REGION").ok_or("set the Bedrock region")?;
    let endpoint = runtime_url(&region)?;
    if read("HEADROOM_PROXY_BEDROCK_ENDPOINT").is_some() {
        return Err("custom AWS endpoints are not supported by this signer");
    }
    let models = read("HEADROOM_BEDROCK_NATIVE_MODELS").ok_or("set a model allowlist")?;
    let allowed: BTreeSet<String> = models.split(',').map(|m| m.trim().to_owned()).collect();
    if allowed.is_empty() || !allowed.iter().all(|m| valid_model(m)) {
        return Err("invalid model allowlist; use exact IDs only");
    }
    let token = read("HEADROOM_BEDROCK_NATIVE_GATEWAY_TOKEN")
        .filter(|s| s.len() >= 32 && static_value(s))
        .ok_or("set a random gateway token of at least 32 characters")?;
    let id = read("HEADROOM_BEDROCK_NATIVE_ACCESS_KEY_ID")
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or("explicit signer access key ID required")?;
    let secret = read("HEADROOM_BEDROCK_NATIVE_SECRET_ACCESS_KEY")
        .filter(|s| static_value(s))
        .ok_or("explicit signer secret key required")?;
    let session = read("HEADROOM_BEDROCK_NATIVE_SESSION_TOKEN");
    if session.as_ref().is_some_and(|s| !static_value(s)) {
        return Err("invalid signer session token");
    }
    if token == secret || token == id || session.as_ref() == Some(&token) {
        return Err("gateway token must not reuse AWS credentials");
    }
    let creds = Credentials::new(id, secret, session, None, "headroom-explicit");
    let source =
        credentials::Source::configure(creds, &region, read("HEADROOM_BEDROCK_NATIVE_ROLE_ARN"))
            .await?;
    let metadata = metadata::Metadata::configure(read, &region, &allowed)?;
    Ok(Signer {
        region,
        endpoint,
        source,
        metadata,
        stats: Arc::default(),
        allowed,
        gateway_digest: Sha256::digest(token.as_bytes()).into(),
        http: client()?,
    })
}

impl Signer {
    fn authorized(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(AUTH).iter();
        let Some(token) = values.next() else {
            return false;
        };
        let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        values.next().is_none() && bool::from(hash.ct_eq(&self.gateway_digest))
    }

    fn destination(
        &self,
        model: &str,
        action: &str,
        query: Option<&str>,
    ) -> Result<Url, StatusCode> {
        if !matches!(
            action,
            "invoke" | "invoke-with-response-stream" | "converse" | "converse-stream"
        ) {
            return Err(StatusCode::NOT_FOUND);
        }
        if !valid_model(model) || !self.allowed.contains(model) {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut url = self.endpoint.clone();
        url.path_segments_mut()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .pop_if_empty()
            .extend(["model", model, action]);
        url.set_query(query);
        if url.query_pairs().any(|(key, _)| {
            let key = key.to_ascii_lowercase();
            key.starts_with("x-amz-")
                || key.starts_with("x-headroom-")
                || matches!(
                    key.as_str(),
                    AUTH | "authorization" | "api_key" | "api-key" | "token"
                )
        }) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(url)
    }

    async fn signed(
        &self,
        method: Method,
        url: Url,
        inbound: HeaderMap,
        bytes: Bytes,
        time: SystemTime,
    ) -> Result<reqwest::Request, ErrMsg> {
        // Sign the exact final bytes and a fresh allowlisted header set. In
        // particular, no caller Authorization, session token, checksum, proxy
        // token, Host or Cookie is copied into the signed request.
        let mut request = Request::builder()
            .method(method.clone())
            .uri(url.as_str())
            .header("host", url.authority())
            .body(bytes)
            .map_err(|_| "invalid request")?;
        let mut pairs = Vec::new();
        for (name, value) in &inbound {
            if matches!(
                name.as_str(),
                "content-type"
                    | "content-encoding"
                    | "accept"
                    | "x-amzn-bedrock-accept"
                    | "x-amzn-bedrock-guardrailidentifier"
                    | "x-amzn-bedrock-guardrailversion"
                    | "x-amzn-bedrock-performanceconfig-latency"
                    | "x-amzn-bedrock-trace"
                    | "x-amzn-bedrock-service-tier"
            ) && request
                .headers_mut()
                .insert(name.clone(), value.clone())
                .is_some()
            {
                return Err("duplicate signed header");
            }
        }
        for (name, value) in request.headers() {
            pairs.push((
                name.as_str(),
                value.to_str().map_err(|_| "invalid signed header")?,
            ));
        }
        let mut settings = SigningSettings::default();
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        let identity = self.source.identity().await?;
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("bedrock")
            .time(time)
            .settings(settings)
            .build()
            .map_err(|_| "invalid signing parameters")?
            .into();
        let signable = SignableRequest::new(
            method.as_str(),
            url.as_str(),
            pairs.into_iter(),
            SignableBody::Bytes(request.body()),
        )
        .map_err(|_| "invalid signing request")?;
        let (instructions, _) = sign(signable, &params)
            .map_err(|_| "signature failed")?
            .into_parts();
        instructions.apply_to_request_http1x(&mut request);
        reqwest::Request::try_from(request).map_err(|_| "invalid signed request")
    }
}

fn failure(status: StatusCode, code: &'static str) -> Response {
    (
        status,
        Json(std::collections::BTreeMap::from([("error", code)])),
    )
        .into_response()
}

async fn dispatch(
    State(signer): State<Arc<Signer>>,
    Path((model, action)): Path<(String, String)>,
    request: Request,
) -> Response {
    if request.headers().contains_key("origin") || !signer.authorized(request.headers()) {
        return failure(StatusCode::UNAUTHORIZED, "authentication_required");
    }
    let url = match signer.destination(&model, &action, request.uri().query()) {
        Ok(url) => url,
        Err(status) => return failure(status, "invalid_bedrock_destination"),
    };
    let mut headers = request.headers().clone();
    let streaming = matches!(
        action.as_str(),
        "invoke-with-response-stream" | "converse-stream"
    );
    let raw = eventstream::wants_binary(&headers);
    let json_sse = action == "invoke-with-response-stream"
        && eventstream::requests_json_sse(&headers);
    if streaming {
        headers.insert(
            "accept",
            axum::http::HeaderValue::from_static(eventstream::BINARY),
        );
    }
    let body = match Bytes::from_request(request, &signer).await {
        Ok(b) => b,
        Err(err) => return failure(err.status(), "invalid_request_body"),
    };
    let Ok(signed) = signer
        .signed(Method::POST, url, headers, body, SystemTime::now())
        .await
    else {
        return failure(StatusCode::INTERNAL_SERVER_ERROR, "bedrock_sigv4_failed");
    };
    let Ok(result) = signer.http.execute(signed).await else {
        return failure(StatusCode::BAD_GATEWAY, "bedrock_transport_failed");
    };
    // Do not forward redirects to callers who might replay a gateway token.
    if result.status().is_redirection() {
        return failure(StatusCode::BAD_GATEWAY, "bedrock_redirect_refused");
    }
    let mut out = Response::builder().status(result.status());
    for (name, value) in result.headers() {
        if matches!(
            name.as_str(),
            "content-type"
                | "content-encoding"
                | "retry-after"
                | "x-amzn-requestid"
                | "x-amzn-errortype"
        ) || name.as_str().starts_with("x-amzn-bedrock-")
        {
            out = out.header(name, value);
        }
    }
    let mode = if json_sse {
        eventstream::Mode::json_sse(result.status(), result.headers())
    } else {
        eventstream::Mode::choose(streaming, raw, result.headers())
    };
    if mode.emits_sse() {
        if let Some(headers) = out.headers_mut() {
            headers.insert(
                "content-type",
                axum::http::HeaderValue::from_static("text/event-stream"),
            );
        }
    }
    let failed = !result.status().is_success();
    out.body(eventstream::body(
        result.bytes_stream(),
        mode,
        failed,
        signer.stats.clone(),
        None,
    ))
    .unwrap_or_else(|_| failure(StatusCode::BAD_GATEWAY, "invalid_bedrock_response"))
}

async fn stats(State(signer): State<Arc<Signer>>, headers: HeaderMap) -> Response {
    if headers.contains_key("origin") || !signer.authorized(&headers) {
        return failure(StatusCode::UNAUTHORIZED, "authentication_required");
    }
    Json(signer.stats.snapshot()).into_response()
}

fn router(signer: Signer) -> Router {
    Router::new()
        .route("/model/{model}/{action}", post(dispatch))
        .route("/stats", get(stats))
        .route("/v1/models", get(metadata::list))
        .route("/v1/models/{model}", get(metadata::list))
        .route("/v1/messages", post(messages::invoke))
        .route("/v1/messages/count_tokens", post(metadata::count_tokens))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(Arc::new(signer))
}

#[tokio::main]
async fn main() -> Result<(), ErrMsg> {
    let signer = configure(|name| std::env::var(name).ok()).await?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 8789))
        .await
        .map_err(|_| "could not bind 127.0.0.1:8789")?;
    axum::serve(listener, router(signer))
        .await
        .map_err(|_| "server stopped")
}

#[cfg(test)]
mod tests;
