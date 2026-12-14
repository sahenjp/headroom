//! Gemini/Cloud Code request adapter, scoped to Google resources. Contract:
//! headroomlabs-ai/headroom@af9f752 (providers/route_specs.py, proxy_routes.py,
//! cloudcode/runtime.py, vertex/runtime.py and proxy/handlers/{gemini,batch}.py).
//! Never translate native function calls/results or re-index content entries.

#[path = "gemini_batch_runtime.rs"]
mod batch_runtime;
pub(super) use batch_runtime::BatchRuntime;

use super::{
    base_override_from_headers, build_upstream_response, bypass, client_label, error_response,
    header_vec, json_response, now_ms, parse_provider_body, sanitize_model_id, sanitize_project,
    Bytes, CompressionSummary, ForwardOptions, FromRequest, HeaderMap, HeaderValue, Method,
    Ordering, ProxyState, RateDecision, Request, Response, SharedState, StatusCode, Value,
};
use crate::compress_request::compress_text_in_place;
use headroom_core::tokens::EstimatingTokenCounter;
use serde_json::json;

const GEMINI: &str = "https://generativelanguage.googleapis.com";
const CLOUDCODE: &str = "https://cloudcode-pa.googleapis.com";
const DAILY: &str = "https://daily-cloudcode-pa.sandbox.googleapis.com";
const VERTEX: &str = "https://aiplatform.googleapis.com";
const VERTEX_DEFAULT: &str = "https://us-central1-aiplatform.googleapis.com";
const COMPRESSION_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider<'a> {
    Gemini,
    CloudCode,
    Vertex(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Generate,
    Stream,
    Count,
    Batch,
    Passthrough,
}

#[derive(Clone, Copy)]
pub(super) struct Route<'a> {
    provider: Provider<'a>,
    op: Operation,
    model: &'a str,
}

pub(super) fn route<'a>(method: &Method, path_query: &'a str) -> Option<Route<'a>> {
    let path = path_query.split('?').next()?;
    let raw = |provider| Route {
        provider,
        op: Operation::Passthrough,
        model: "",
    };
    if let Some(name) = path
        .strip_prefix("/v1internal:")
        .or_else(|| path.strip_prefix("/v1/v1internal:"))
    {
        let mut target = raw(Provider::CloudCode);
        if method == Method::POST && name == "streamGenerateContent" {
            target.op = Operation::Stream;
        }
        return Some(target);
    }

    // These are provider resources even with an unfamiliar action. Route
    // them to Google without trying to interpret their payload as a prompt.
    if path == "/v1beta/models"
        || path == "/v1beta/batches"
        || path.starts_with("/v1beta/batches/")
        || path == "/v1beta/cachedContents"
        || path.starts_with("/v1beta/cachedContents/")
    {
        return Some(raw(Provider::Gemini));
    }
    let (provider, resource) = if let Some(resource) = path.strip_prefix("/v1beta/models/") {
        (Provider::Gemini, resource)
    } else {
        // Keep the entire Vertex publisher path. Only location affects the
        // origin, and only after validation by vertex_base().
        let mut parts = path.strip_prefix('/')?.split('/');
        let version = parts.next()?;
        if !matches!(version, "v1" | "v1beta1" | "v1beta" | "v1alpha1")
            || parts.next()? != "projects"
            || parts.next()?.is_empty()
            || parts.next()? != "locations"
        {
            return None;
        }
        let location = parts.next()?;
        if parts.next()? != "publishers" || parts.next()? != "google" || parts.next()? != "models" {
            return None;
        }
        let resource = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        (Provider::Vertex(location), resource)
    };
    if method != Method::POST || resource.contains('/') {
        return Some(raw(provider));
    }
    let Some((model, action)) = resource.split_once(':') else {
        return Some(raw(provider));
    };
    if model.is_empty() {
        return Some(raw(provider));
    }
    let op = match action {
        "generateContent" => Operation::Generate,
        "streamGenerateContent" => Operation::Stream,
        "countTokens" => Operation::Count,
        "batchGenerateContent" if provider == Provider::Gemini => Operation::Batch,
        _ => Operation::Passthrough,
    };
    Some(Route {
        provider,
        op,
        model,
    })
}

fn vertex_base(location: &str, configured: &str) -> String {
    if configured != VERTEX_DEFAULT {
        return configured.to_string();
    }
    let region = location.split('-').all(|s| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    });
    if location == "global" || !region || location.len() > 52 {
        return VERTEX.to_string();
    }
    if matches!(location, "us" | "eu") {
        return format!("https://aiplatform.{location}.rep.googleapis.com");
    }
    format!("https://{location}-aiplatform.googleapis.com")
}

fn configured_base(name: &str, default: &str) -> Option<String> {
    let value = match std::env::var(name) {
        Ok(val) if !val.is_empty() => val,
        Ok(_) | Err(std::env::VarError::NotPresent) => return Some(default.to_owned()),
        Err(_) => return None,
    };
    normalize_base(&value)
}

fn normalize_base(base: &str) -> Option<String> {
    let base = base.trim().trim_end_matches('/');
    let url = url::Url::parse(base).ok()?;
    let loopback = match url.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(d) => d.trim_end_matches('.') == "localhost",
    };
    if !(url.scheme() == "https" || loopback && url.scheme() == "http")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    // Strip a version *path*, never a hostname that happens to be "v1".
    Some(
        if url.path().ends_with("/v1") {
            base.strip_suffix("/v1")?
        } else {
            base
        }
        .to_owned(),
    )
}

fn base_for(provider: Provider<'_>, daily: bool) -> Option<String> {
    match provider {
        Provider::Gemini => configured_base("GEMINI_TARGET_API_URL", GEMINI),
        // The daily route is a separate provider. Never send an
        // Antigravity request to a Cloud Code-only operator override.
        Provider::CloudCode if daily => configured_base("ANTIGRAVITY_TARGET_API_URL", DAILY),
        Provider::CloudCode => configured_base("CLOUDCODE_TARGET_API_URL", CLOUDCODE),
        Provider::Vertex(location) => Some(vertex_base(
            location,
            &configured_base("VERTEX_TARGET_API_URL", VERTEX_DEFAULT)?,
        )),
    }
}

fn daily_client(headers: &HeaderMap, body: Option<&Value>) -> bool {
    headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            s.get(..12)
                .is_some_and(|p| p.eq_ignore_ascii_case("antigravity/"))
        })
        || body.is_some_and(|b| {
            b.get("requestType").and_then(Value::as_str) == Some("agent")
                || b.get("userAgent")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case("antigravity"))
        })
}

// Inspect only alt. Never reconstruct unrelated query fields (API keys,
// repeated parameters, empty parameters, and percent escapes are opaque).
fn alt_is_sse(pair: &str) -> Option<bool> {
    let (k, v) = url::form_urlencoded::parse(pair.as_bytes()).next()?;
    (k == "alt").then(|| v == "sse")
}

fn upstream_path(route: Route<'_>, path_query: &str, base: &str) -> String {
    if route.provider == Provider::CloudCode {
        return path_query
            .strip_prefix("/v1/")
            .map_or_else(|| path_query.to_owned(), |s| format!("/{s}"));
    }
    let path_query = if path_query.starts_with("/v1beta/")
        && url::Url::parse(base).is_ok_and(|url| url.path().ends_with("/v1beta"))
    {
        &path_query["/v1beta".len()..]
    } else {
        path_query
    };
    let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));
    let stream = route.op == Operation::Stream
        || (route.op == Operation::Generate
            && query.rsplit('&').find_map(alt_is_sse) == Some(true));
    if !stream {
        return path_query.to_owned();
    }
    let mut out = path
        .strip_suffix(":generateContent")
        .map_or_else(|| path.to_owned(), |p| format!("{p}:streamGenerateContent"));
    out.push('?');
    if !query.is_empty() {
        for field in query.split('&').filter(|f| alt_is_sse(f).is_none()) {
            out.push_str(field);
            out.push('&');
        }
    }
    out.push_str("alt=sse");
    out
}

// Apply eligible transformations *in place*, never round-tripping through
// a shorter message list. Mixed/unknown parts, signatures, system and user
// prompts, tool schemas, native call/result pairs, and metadata stay intact.
fn compact_history(
    state: &ProxyState,
    request: &mut Value,
    model: &str,
    op: Operation,
    summary: &mut CompressionSummary,
    batch_store: Option<&headroom_store::ccr::CompressionStore>,
) -> Option<()> {
    let mut config = state.config.clone();
    if op == Operation::Batch && batch_store.is_none() {
        // Default batches must not depend on a marker that could expire.
        // The opt-in uses a private temporary store, never the shared one.
        config.lossless = true;
    }
    if state.cache_mode && matches!(op, Operation::Generate | Operation::Stream) {
        if let Some(history) = request.get("contents").and_then(Value::as_array) {
            let key = crate::session::message_fingerprint(&json!([
                "gemini",
                model,
                request.get("systemInstruction"),
                request.get("system_instruction")
            ]));
            let plan = state
                .sessions
                .resolve_with_messages(&key, history, now_ms(), 600_000);
            config.frozen_message_count =
                config.frozen_message_count.max(plan.freeze_message_count);
        }
    }
    let Some(history) = request.get_mut("contents").and_then(Value::as_array_mut) else {
        return Some(());
    };
    let limit = history.len().saturating_sub(config.protect_recent);
    let query = history
        .iter()
        .rev()
        .find_map(|msg| {
            if msg.get("role").and_then(Value::as_str).unwrap_or("user") != "user" {
                return None;
            }
            msg.get("parts")?
                .as_array()?
                .iter()
                .find_map(|p| p.get("text")?.as_str())
        })
        .unwrap_or_default()
        .chars()
        .take(4096)
        .collect::<String>();
    let counter = EstimatingTokenCounter::default();
    for turn in history
        .iter_mut()
        .take(limit)
        .skip(config.frozen_message_count)
    {
        if turn.get("role").and_then(Value::as_str) != Some("model")
            || !turn.as_object().is_some_and(|obj| obj.len() == 2)
        {
            continue;
        }
        let Some(parts) = turn.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        if batch_store.is_some() && parts.len() != 1 {
            continue;
        }
        if !parts.iter().all(|part| {
            part.as_object()
                .is_some_and(|p| p.len() == 1 && p.get("text").is_some_and(Value::is_string))
        }) {
            continue;
        }
        for part in parts {
            let Value::String(text) = part.get_mut("text")? else {
                continue;
            };
            if text.len() < config.min_chars_for_block_compression
                || (batch_store.is_some() && text.len() > 128 * 1024)
            {
                continue;
            }
            let mut reduced = text.clone();
            let mut local = CompressionSummary::default();
            if !compress_text_in_place(
                &mut reduced,
                &query,
                &config,
                batch_store.or(state.store.as_ref()),
                &mut local,
            )
            .ok()?
            {
                continue;
            }
            if batch_store.is_some() {
                let hash = headroom_core::ccr::ccr_hash(text);
                if local.ccr_hashes.as_slice() != [hash.as_str()]
                    || !crate::gemini_batch::carries_marker(&reduced, &hash)
                {
                    // Never expose nested, truncated or otherwise unresolvable keys.
                    continue;
                }
            }
            let (before, after) = (counter.count_text(text), counter.count_text(&reduced));
            if after >= before || reduced.len() >= text.len() {
                continue;
            }
            *text = reduced;
            summary.tokens_before += before as i64;
            summary.tokens_after += after as i64;
            summary.strategies.extend(local.strategies);
            summary.ccr_hashes.extend(local.ccr_hashes);
        }
    }
    Some(())
}

fn optimize(
    state: &ProxyState,
    value: &mut Value,
    model: &str,
    op: Operation,
    cloud: bool,
    original_len: usize,
) -> Option<(Bytes, CompressionSummary)> {
    let mut summary = CompressionSummary::default();
    if op == Operation::Batch {
        let batch = value.get_mut("batch")?.as_object_mut()?;
        let key = match (
            batch.contains_key("input_config"),
            batch.contains_key("inputConfig"),
        ) {
            (true, false) => "input_config",
            (false, true) => "inputConfig",
            _ => return None,
        };
        let input = batch.get_mut(key)?.as_object_mut()?;
        // File inputs, mixed input sources and empty/unknown wrappers are
        // passthroughs. Never access a reference to an external file here.
        if input.len() != 1 {
            return None;
        }
        let rows = input
            .get_mut("requests")?
            .get_mut("requests")?
            .as_array_mut()?;
        for row in rows {
            if let Some(request) = row.get_mut("request") {
                compact_history(state, request, model, op, &mut summary, None)?;
            }
        }
    } else {
        let request = if cloud {
            value.get_mut("request")?
        } else {
            &mut *value
        };
        compact_history(state, request, model, op, &mut summary, None)?;
    }
    if summary.tokens_saved() == 0 || !summary.markers_available(state.store.as_ref()) {
        return None;
    }
    let bytes = serde_json::to_vec(value).ok()?;
    (bytes.len() < original_len).then(|| (Bytes::from(bytes), summary))
}

fn can_parse(headers: &HeaderMap) -> bool {
    headers.get_all("content-encoding").iter().all(|v| {
        v.to_str()
            .is_ok_and(|s| s.trim().eq_ignore_ascii_case("identity"))
    }) && headers.get_all("content-type").iter().all(|v| {
        v.to_str().is_ok_and(|s| {
            let mime = s
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            mime == "application/json" || mime.ends_with("+json")
        })
    })
}

fn quota(state: &ProxyState, op: Operation, size: usize) -> Option<Response> {
    if !matches!(
        op,
        Operation::Generate | Operation::Stream | Operation::Count
    ) {
        return None;
    }
    let now = now_ms();
    let limited = |reason| {
        json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":reason}}),
        )
    };
    if let RateDecision::Limited { retry_after_secs } = state
        .rate_limiter
        .check_and_record(size.div_ceil(4) as i64, now)
    {
        state.metrics.inc("headroom_rate_limited_total", &[]);
        let mut response = limited("request rate limit exceeded");
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from(retry_after_secs));
        return Some(response);
    }
    if op != Operation::Count
        && state.budget.as_ref().is_some_and(|limit| {
            matches!(
                crate::budget::check(&state.ledger.read_all(), limit, now),
                crate::budget::BudgetDecision::Exceeded { .. }
            )
        })
    {
        state.metrics.inc("headroom_budget_exceeded_total", &[]);
        return Some(limited("budget exceeded"));
    }
    None
}

#[derive(Default)]
struct Preparation {
    model: Option<String>,
    daily: bool,
    replacement: Option<(Bytes, CompressionSummary)>,
    formatted: Option<Bytes>,
    batch: Option<batch_runtime::Transaction>,
    inline_batch: bool,
}

enum PrepareError {
    CloudCode,
    Batch(&'static str),
}

// af9f752 proxy/handlers/batch.py and proxy/helpers.py use fixed error
// messages. Never return input, decoder diagnostics, credentials or URLs.
// A failed lossless-parse check alone does not imply malformed JSON: valid
// but ambiguous input (e.g. duplicate keys) must still pass through.
fn batch_parse_error(raw: &[u8]) -> Option<PrepareError> {
    if std::str::from_utf8(raw).is_err() {
        return Some(PrepareError::Batch(
            "Invalid request body: not valid UTF-8 (possibly compressed?)",
        ));
    }
    if serde_json::from_slice::<&serde_json::value::RawValue>(raw).is_err() {
        return Some(PrepareError::Batch("Invalid request body: malformed JSON"));
    }
    None
}

// Only the release's inline create handler catches forwarding errors.
// File inputs, other wrappers and bypasses take a different path. This
// classification grants no compression, storage or continuation rights.
fn inline_create(value: &Value) -> bool {
    let batch = &value["batch"];
    let input = &batch["input_config"];
    batch.get("inputConfig").is_none()
        && input.as_object().is_some_and(|map| map.len() == 1)
        && input["requests"]
            .as_object()
            .is_some_and(|map| map.len() == 1)
        && input["requests"]["requests"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty() && rows.iter().all(|r| r["request"].is_object()))
}

fn batch_error(status: StatusCode, message: &'static str, kind: &'static str) -> Response {
    json_response(
        status,
        &json!({"error":{"code":status.as_u16(),"message":message,"status":kind}}),
    )
}

// All provider payload parsing and optimization run off the async worker.
// Opaque requests and bypasses keep their original bytes and content coding.
async fn prepare(
    state: &SharedState,
    route: Route<'_>,
    headers: &HeaderMap,
    body: &Bytes,
    candidate: Option<batch_runtime::Candidate>,
    fallback: batch_runtime::Fallback,
) -> Result<Preparation, PrepareError> {
    let cloud = route.provider == Provider::CloudCode;
    if route.op == Operation::Passthrough {
        return Ok(Preparation {
            batch: candidate.and_then(|c| c.lookup(body)),
            ..Preparation::default()
        });
    }
    let skip = bypass(headers)
        || (route.op == Operation::Batch && super::immutable_body(headers))
        || headers
            .get("x-headroom-mode")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("passthrough"));
    if body.len() > COMPRESSION_LIMIT || !can_parse(headers) || (skip && !cloud) {
        return Ok(Preparation::default());
    }
    let batch_json = route.op == Operation::Batch
        && crate::gemini_batch::valid_model(route.model)
        && !headers.contains_key("x-headroom-base-url")
        && headers.get_all("content-type").iter().count() == 1
        && headers
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            });
    let (state, body, model, op) = (
        state.clone(),
        body.clone(),
        route.model.to_owned(),
        route.op,
    );
    tokio::task::spawn_blocking(move || {
        let Some(mut value) = parse_provider_body(&body) else {
            if cloud {
                return Err(PrepareError::CloudCode);
            }
            if batch_json {
                if let Some(error) = batch_parse_error(&body) {
                    return Err(error);
                }
            }
            return Ok(Preparation::default());
        };
        if cloud && !value.get("request").is_some_and(Value::is_object) {
            return Err(PrepareError::CloudCode);
        }
        if batch_json && !value.is_object() {
            return Err(PrepareError::Batch(
                "Invalid request body: must be a JSON object",
            ));
        }
        let inline_batch = batch_json && inline_create(&value);
        let model = if cloud {
            value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned()
        } else {
            model
        };
        if let Some(mut prepared) = candidate.and_then(|c| c.submit(&state, &body, &value, &model))
        {
            prepared.inline_batch = inline_batch;
            return Ok(prepared);
        }
        let daily = cloud && daily_client(&HeaderMap::new(), Some(&value));
        // Decide on the untouched parse. optimize() can change its input
        // before declining; never serialize that intermediate value.
        if !skip && inline_batch && fallback == batch_runtime::Fallback::DefaultInline {
            if let Some(bytes) = batch_runtime::default_role(&value, body.len()) {
                return Ok(Preparation {
                    model: Some(model),
                    daily,
                    formatted: Some(bytes),
                    inline_batch,
                    ..Preparation::default()
                });
            }
        }
        // Rejected opt-in wire fixtures must remain byte-identical, even
        // when they would otherwise qualify for ordinary lossless rewriting.
        let replacement = if !skip
            && matches!(
                fallback,
                batch_runtime::Fallback::Optimize | batch_runtime::Fallback::DefaultInline
            )
        {
            optimize(&state, &mut value, &model, op, cloud, body.len())
        } else {
            None
        };
        let formatted = if !skip && inline_batch && fallback == batch_runtime::Fallback::Format {
            batch_runtime::format_inline(value, body.len())
        } else {
            None
        };
        Ok(Preparation {
            model: Some(model),
            daily,
            replacement,
            formatted,
            batch: None,
            inline_batch,
        })
    })
    .await
    .unwrap_or_else(|_| {
        if cloud {
            Err(PrepareError::CloudCode)
        } else {
            Ok(Preparation::default())
        }
    })
}

pub(super) async fn forward(
    state: SharedState,
    req: Request,
    path_query: &str,
    route: Route<'_>,
) -> Response {
    state.requests_total.fetch_add(1, Ordering::Relaxed);
    state
        .metrics
        .inc("headroom_requests_total", &[("route", "gemini")]);
    let method = req.method().clone();
    let headers = req.headers().clone();
    let project = headers
        .get("x-headroom-project")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            req.uri()
                .path()
                .strip_prefix("/p/")?
                .split_once('/')
                .map(|p| p.0)
        })
        .map(sanitize_project);
    let base_override = match base_override_from_headers(&headers).await {
        Ok(value) => value,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid upstream override"),
    };
    let fallback = BatchRuntime::fallback(&req, path_query, route);
    let candidate = BatchRuntime::capture(&req, path_query, route);
    let body = match Bytes::from_request(req, &state).await {
        Ok(raw) => raw,
        Err(err) => return error_response(err.status(), "body read failed"),
    };
    if let Some(response) = quota(&state, route.op, body.len()) {
        return response;
    }
    let prepared = match prepare(&state, route, &headers, &body, candidate, fallback).await {
        Ok(p) => p,
        Err(PrepareError::CloudCode) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid Cloud Code request")
        }
        Err(PrepareError::Batch(message)) => {
            return batch_error(StatusCode::BAD_REQUEST, message, "INVALID_ARGUMENT")
        }
    };
    let daily = prepared.daily || daily_client(&headers, None);
    let base = match &base_override {
        Some(url) => url.as_str().to_owned(),
        None => match prepared
            .batch
            .as_ref()
            .map(|b| b.base().to_owned())
            .or_else(|| base_for(route.provider, daily))
        {
            Some(url) => url,
            None => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, "invalid Google upstream")
            }
        },
    };
    let path = upstream_path(route, path_query, &base);
    let mut outbound = header_vec(&headers);
    // Keep the inbound Google key in its original channel; do not copy
    // header credentials into the URL or synthesize credentials from env.
    outbound.retain(|(k, _)| !k.starts_with("x-headroom-") && k != "x-api-key");
    if prepared.batch.is_some() {
        outbound.retain(|(k, _)| k != "accept-encoding");
        outbound.push(("accept-encoding".into(), "identity".into()));
    }
    let (body, mut summary) = match prepared.replacement {
        Some((bytes, summary)) => (bytes, Some(summary)),
        None => (prepared.formatted.unwrap_or(body), None),
    };
    let options = ForwardOptions {
        base_override: base_override.as_ref(),
        strip_content_encoding: summary.is_some(),
    };
    let result = state
        .upstream
        .forward_once(method, &base, &path, &outbound, body, options)
        .await;
    let response = match result {
        Ok(resp) => resp,
        Err(_) => {
            state.errors_total.fetch_add(1, Ordering::Relaxed);
            // No response headers: use the pinned inline error envelope.
            // Never repeat an ambiguously delivered, possibly billable POST.
            if prepared.inline_batch {
                return batch_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to forward batch request",
                    "INTERNAL",
                );
            }
            return error_response(StatusCode::BAD_GATEWAY, "upstream unreachable");
        }
    };
    // Token estimates and upstream failures are not billable savings.
    if route.op == Operation::Count || !response.status().is_success() {
        summary = None;
    }
    if summary.is_some() {
        state.requests_compressed.fetch_add(1, Ordering::Relaxed);
        state
            .metrics
            .inc("headroom_compressed_total", &[("route", "gemini")]);
    }
    let model = sanitize_model_id(prepared.model.as_deref().unwrap_or(route.model));
    let client = client_label(&headers);
    let batch = prepared.batch.filter(|b| b.accepts(&response));
    let out = build_upstream_response(
        state.clone(),
        response,
        summary,
        &model,
        &client,
        project,
        None,
    );
    match batch {
        Some(batch) => batch.finish(&state, out).await,
        None => out,
    }
}

#[cfg(test)]
#[path = "gemini_compat_tests.rs"]
mod tests;
