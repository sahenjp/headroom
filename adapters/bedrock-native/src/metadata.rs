//! Opt-in, authenticated subset of the Python backend's metadata and token
//! counting contracts. The discovery service must never grant access to a
//! model: names advertised here are an intersection with the operator list.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::body::{to_bytes, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;
use url::Url;

use super::{failure, valid_model, ErrMsg, Signer};

type Catalog = BTreeMap<String, String>;
const MAX_PAGES: usize = 32;
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_COUNT_BYTES: usize = 16 * 1024 * 1024;

pub struct Metadata {
    endpoint: Option<Url>,
    overrides: Catalog,
    counts: bool,
    pub(super) messages: bool,
    converse_messages: bool,
    // A pin to another operation must not silently become a Claude Invoke.
    converse_only: BTreeSet<String>,
    unavailable: BTreeSet<String>,
    cache: Mutex<Option<(Instant, Arc<Catalog>)>>,
}

fn foundation(model: &str) -> &str {
    match model.split_once('.') {
        Some(("us" | "eu" | "apac" | "au" | "global" | "jp" | "us-gov", rest)) => rest,
        _ => model,
    }
}

// An opaque application profile is eligible only as an explicit operator pin.
// Never infer a foundation model, region, partition, or URL from caller data.
fn application_profile(id: &str, region: &str) -> bool {
    let partition = if region.starts_with("cn-") {
        "aws-cn"
    } else if region.starts_with("us-gov-") {
        "aws-us-gov"
    } else {
        "aws"
    };
    id.strip_prefix(&format!("arn:{partition}:bedrock:{region}:"))
        .and_then(|rest| rest.split_once(":application-inference-profile/"))
        .is_some_and(|(account, name)| {
            account.len() == 12
                && account.bytes().all(|c| c.is_ascii_digit())
                && (1..=64).contains(&name.len())
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

fn normalize(id: &str) -> Option<&str> {
    let plain = foundation(id).strip_prefix("anthropic.")?;
    if !plain.starts_with("claude-") {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if let Some((name, version)) = plain.rsplit_once("-v") {
        if version
            .split_once(':')
            .map_or_else(|| digits(version), |(a, b)| digits(a) && digits(b))
        {
            return Some(name);
        }
    }
    Some(plain)
}

fn snapshot_of(candidate: &str, alias: &str) -> bool {
    candidate
        .strip_prefix(alias)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|s| s.len() == 8 && s.bytes().all(|c| c.is_ascii_digit()))
}

fn entry(name: &str) -> Value {
    json!({"id":name,"display_name":name,"type":"model","created_at":"1970-01-01T00:00:00Z"})
}

fn page(catalog: &Catalog, query: &str) -> Value {
    let ids: Vec<_> = catalog.keys().map(String::as_str).collect();
    let args: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let limit = args
        .get("limit")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(20)
        .clamp(1, 1000) as usize;
    let mut start = 0;
    let mut end = ids.len();
    let backwards = args.contains_key("before_id");
    for key in ["after_id", "before_id"] {
        if let Some(cursor) = args.get(key) {
            let Ok(idx) = ids.binary_search(&cursor.as_ref()) else {
                return json!({"data":[],"has_more":false,"first_id":null,"last_id":null});
            };
            if key == "before_id" {
                end = idx;
                start = start.max(end.saturating_sub(limit));
            } else {
                start = idx + 1;
            }
        }
    }
    let selected = ids.get(start..end.min(start + limit)).unwrap_or_default();
    json!({"data":selected.iter().map(|id|entry(id)).collect::<Vec<_>>(),
        "first_id":selected.first(),"last_id":selected.last(),
        "has_more":if backwards {start>0} else {start+selected.len()<end}})
}

impl Metadata {
    pub fn configure(
        read: impl Fn(&str) -> Option<String>,
        region: &str,
        allowed: &BTreeSet<String>,
    ) -> Result<Self, ErrMsg> {
        let counts = read("HEADROOM_BEDROCK_NATIVE_COUNT_TOKENS").as_deref() == Some("true");
        let messages = read("HEADROOM_BEDROCK_NATIVE_MESSAGES").as_deref() == Some("true");
        let converse_messages = messages
            && read("HEADROOM_BEDROCK_NATIVE_CONVERSE_MESSAGES").as_deref() == Some("true");
        let discover = read("HEADROOM_BEDROCK_NATIVE_DISCOVERY").as_deref() == Some("true");
        let mut overrides = Catalog::new();
        let mut converse_only = BTreeSet::new();
        let mut unavailable = BTreeSet::new();
        if counts || discover || messages {
            for (name, target) in read("HEADROOM_BEDROCK_MODEL_MAP")
                .unwrap_or_default()
                .split(',')
                .filter_map(|p| p.split_once('='))
            {
                let name = name.trim();
                if !valid_model(name) || name.contains(['/', ':']) {
                    continue;
                }
                // Last operator assignment wins, even when unsupported. A
                // Mantle or disallowed pin must never fall back to discovery.
                overrides.remove(name);
                converse_only.remove(name);
                unavailable.remove(name);
                let target = target.trim();
                let target = target.strip_prefix("bedrock/").unwrap_or(target);
                if target.starts_with("converse/") || target.starts_with("arn:") {
                    converse_only.insert(name.to_owned());
                }
                let target = target
                    .strip_prefix("converse/")
                    .or_else(|| target.strip_prefix("invoke/"))
                    .unwrap_or(target);
                if allowed.contains(target)
                    && !target.starts_with("mantle/")
                    && !target.starts_with("bedrock_mantle/")
                {
                    overrides.insert(name.to_owned(), target.to_owned());
                } else {
                    unavailable.insert(name.to_owned());
                }
            }
        }
        let endpoint = if discover
            && read("HEADROOM_OFFLINE").is_none_or(|v| matches!(v.as_str(), "" | "false" | "0"))
        {
            let suffix = if region.starts_with("cn-") {
                "amazonaws.com.cn"
            } else {
                "amazonaws.com"
            };
            Some(
                Url::parse(&format!(
                    "https://bedrock.{region}.{suffix}/inference-profiles"
                ))
                .map_err(|_| "invalid Bedrock metadata endpoint")?,
            )
        } else {
            None
        };
        Ok(Self {
            endpoint,
            counts,
            messages,
            converse_messages,
            unavailable,
            converse_only,
            overrides,
            cache: Mutex::new(None),
        })
    }

    async fn fetch(&self, signer: &Signer, base: &Url) -> Result<Catalog, StatusCode> {
        let mut catalog = Catalog::new();
        let mut cursors = BTreeSet::new();
        let mut next = None::<String>;
        for _ in 0..MAX_PAGES {
            let mut url = base.clone();
            url.query_pairs_mut()
                .append_pair("type", "SYSTEM_DEFINED")
                .append_pair("maxResults", "100");
            if let Some(ref token) = next {
                url.query_pairs_mut().append_pair("nextToken", token);
            }
            let data = call(signer, Method::GET, url, Bytes::new()).await?;
            let entries = data["inferenceProfileSummaries"]
                .as_array()
                .filter(|entries| entries.len() <= 100)
                .ok_or(StatusCode::BAD_GATEWAY)?;
            for e in entries {
                if e.get("type").is_some_and(|t| t != "SYSTEM_DEFINED")
                    || e.get("status").is_some_and(|t| t != "ACTIVE")
                {
                    continue;
                }
                let Some(id) = e["inferenceProfileId"]
                    .as_str()
                    .filter(|s| signer.allowed.contains(*s))
                else {
                    continue;
                };
                if let Some(name) = normalize(id) {
                    catalog.insert(name.to_owned(), id.to_owned());
                }
            }
            next = match data.get("nextToken") {
                None | Some(Value::Null) => return Ok(catalog),
                Some(Value::String(s))
                    if !s.is_empty()
                        && s.len() <= 2048
                        && !s.chars().any(char::is_whitespace)
                        && cursors.insert(s.clone()) =>
                {
                    Some(s.clone())
                }
                _ => return Err(StatusCode::BAD_GATEWAY),
            };
        }
        Err(StatusCode::BAD_GATEWAY)
    }

    fn resolve<'a>(&self, catalog: &'a Catalog, model: &str) -> Option<(&'a String, &'a String)> {
        let clean = model.trim().trim_end_matches("[1m]");
        if self.unavailable.contains(clean) {
            return None;
        }
        catalog.get_key_value(clean).or_else(|| {
            let latest = catalog
                .iter()
                .rev()
                .find(|(name, _)| snapshot_of(name, clean))?;
            // The latest dated pin can be deliberately unavailable on this
            // adapter. Do not silently invoke an older, differently routed model.
            if self
                .unavailable
                .iter()
                .any(|name| name > latest.0 && snapshot_of(name, clean))
            {
                return None;
            }
            Some(latest)
        })
    }

    // Never normalize an unlisted fully qualified profile into a different
    // region's profile. Only plain aliases resolve through the local catalog.
    pub(super) async fn claude_target(
        &self,
        signer: &Signer,
        model: &str,
        operation: ClaudeOp,
    ) -> Result<ClaudeTarget, StatusCode> {
        let bad = StatusCode::BAD_REQUEST;
        let model = model.trim().trim_end_matches("[1m]");
        let model = model.strip_prefix("bedrock/").unwrap_or(model);
        if !valid_model(model) || model.contains('/') || self.unavailable.contains(model) {
            return Err(bad);
        }
        let (id, pinned_converse) = if foundation(model) != model || model.starts_with("anthropic.")
        {
            // Qualified IDs never change region or select an opaque alias.
            if self.overrides.get(model).is_some_and(|v| v != model)
                || self.converse_only.contains(model)
            {
                return Err(bad);
            }
            (model.to_owned(), false)
        } else if let Some(pin) = self.overrides.get(model) {
            (pin.clone(), self.converse_only.contains(model))
        } else {
            let catalog = self.catalog(signer).await?;
            let (name, target) = self.resolve(&catalog, model).ok_or(bad)?;
            (target.clone(), self.converse_only.contains(name))
        };
        if !signer.allowed.contains(&id) {
            return Err(bad);
        }
        let claude = !id.contains('/') && foundation(&id).starts_with("anthropic.claude-");
        if pinned_converse && matches!(operation, ClaudeOp::Messages) {
            if !self.converse_messages || !(claude || application_profile(&id, &signer.region)) {
                return Err(bad);
            }
            return Ok(ClaudeTarget {
                id,
                wire: Wire::Converse,
            });
        }
        if !claude {
            // CountTokens needs a known Claude foundation model, not an ARN.
            return Err(bad);
        }
        Ok(ClaudeTarget {
            id,
            wire: Wire::Invoke,
        })
    }

    async fn catalog(&self, signer: &Signer) -> Result<Arc<Catalog>, StatusCode> {
        let mut cache = self.cache.lock().await;
        if let Some((when, ids)) = cache.as_ref() {
            if when.elapsed() < Duration::from_secs(300) {
                return Ok(ids.clone());
            }
        }
        let mut ids = if let Some(base) = &self.endpoint {
            tokio::time::timeout(Duration::from_secs(30), self.fetch(signer, base))
                .await
                .map_err(|_| StatusCode::GATEWAY_TIMEOUT)??
        } else {
            signer
                .allowed
                .iter()
                .filter_map(|id| Some((normalize(id)?.to_string(), id.clone())))
                .collect()
        };
        ids.retain(|name, _| !self.unavailable.contains(name));
        ids.extend(self.overrides.clone());
        let ids = Arc::new(ids);
        *cache = Some((Instant::now(), ids.clone()));
        Ok(ids)
    }
}

async fn call(signer: &Signer, method: Method, url: Url, body: Bytes) -> Result<Value, StatusCode> {
    let mut headers = HeaderMap::new();
    if method == Method::POST {
        headers.insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/json"),
        );
    }
    let request = signer
        .signed(method, url, headers, body, SystemTime::now())
        .await
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let mut response = signer
        .http
        .execute(request)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if response.status().is_redirection() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if !response.status().is_success() {
        return Err(response.status());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
    {
        if bytes.len() + chunk.len() > MAX_PAGE_BYTES {
            return Err(StatusCode::BAD_GATEWAY);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)
}

pub(super) fn gate(signer: &Signer, h: &HeaderMap) -> Option<Response> {
    if h.contains_key("origin") || !signer.authorized(h) {
        return Some(failure(StatusCode::UNAUTHORIZED, "authentication_required"));
    }
    if h.contains_key("x-headroom-base-url") {
        return Some(failure(
            StatusCode::BAD_REQUEST,
            "upstream_override_forbidden",
        ));
    }
    None
}

pub async fn list(
    State(signer): State<Arc<Signer>>,
    headers: HeaderMap,
    uri: Uri,
    id: Option<Path<String>>,
) -> Response {
    if let Some(r) = gate(&signer, &headers) {
        return r;
    }
    let catalog = match signer.metadata.catalog(&signer).await {
        Ok(c) => c,
        Err(s) => return failure(s, "bedrock_model_discovery_failed"),
    };
    if let Some(Path(id)) = id {
        if signer.metadata.resolve(&catalog, &id).is_some() {
            return Json(entry(&id)).into_response();
        }
        return (StatusCode::NOT_FOUND,Json(json!({"type":"error","error":{
            "type":"not_found_error","message":format!("Model '{id}' is not available on this Bedrock backend.")}}))).into_response();
    }
    Json(page(&catalog, uri.query().unwrap_or_default())).into_response()
}

fn count_error(status: StatusCode) -> Response {
    let (kind, msg) = match status {
        StatusCode::FORBIDDEN => (
            "permission_error",
            "Check the bedrock:CountTokens IAM permission.",
        ),
        StatusCode::UNAUTHORIZED => (
            "authentication_error",
            "Bedrock credentials are unavailable.",
        ),
        StatusCode::BAD_REQUEST => (
            "invalid_request_error",
            "Bedrock cannot count this request or model.",
        ),
        StatusCode::NOT_FOUND => ("not_found_error", "Bedrock model not found."),
        StatusCode::TOO_MANY_REQUESTS => {
            ("rate_limit_error", "Bedrock is throttling token counts.")
        }
        _ => ("api_error", "Bedrock CountTokens failed."),
    };
    (
        status,
        Json(json!({"type":"error","error":{"type":kind,"message":msg}})),
    )
        .into_response()
}

pub(super) enum ClaudeOp {
    Messages,
    Count,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wire {
    Invoke,
    Converse,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ClaudeTarget {
    pub id: String,
    pub wire: Wire,
}

// Keep InvokeModel and the input blob for CountTokens on the same wire
// contract (v0.46.0, headroom/backends/litellm.py::_BEDROCK_INVOKE_BODY_KEYS).
pub(super) fn invoke_fields(map: &mut Map<String, Value>) {
    map.retain(|k, _| {
        matches!(
            k.as_str(),
            "messages"
                | "system"
                | "max_tokens"
                | "temperature"
                | "top_p"
                | "top_k"
                | "stop_sequences"
                | "tools"
                | "tool_choice"
                | "thinking"
                | "metadata"
        )
    });
    if let Some(think) = map.get_mut("thinking").and_then(Value::as_object_mut) {
        think.remove("display");
    }
    map.insert("anthropic_version".to_string(), json!("bedrock-2023-05-31"));
}

async fn count(signer: &Signer, body: Bytes) -> Result<Value, StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    let mut input: Value = serde_json::from_slice(&body).map_err(|_| bad)?;
    let model = input.get("model").and_then(Value::as_str).ok_or(bad)?;
    let target = signer
        .metadata
        .claude_target(signer, model, ClaudeOp::Count)
        .await?;
    // Only CountTokens can use the foundation model of a configured profile.
    let mut url = signer.endpoint.clone();
    url.path_segments_mut()
        .map_err(|_| bad)?
        .pop_if_empty()
        .extend(["model", foundation(&target.id), "count-tokens"]);
    let map = input.as_object_mut().ok_or(bad)?;
    invoke_fields(map);
    let budget = map
        .get("thinking")
        .and_then(|t| t.get("budget_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    map.entry("max_tokens")
        .or_insert(json!(budget.saturating_add(1)));
    let encoded = STANDARD.encode(serde_json::to_vec(&input).map_err(|_| bad)?);
    let envelope = json!({"input":{"invokeModel":{"body":encoded}}});
    let reply = call(signer, Method::POST, url, Bytes::from(envelope.to_string())).await?;
    Ok(json!({"input_tokens":reply["inputTokens"].as_u64().ok_or(StatusCode::BAD_GATEWAY)?}))
}

pub async fn count_tokens(State(signer): State<Arc<Signer>>, request: Request) -> Response {
    if let Some(r) = gate(&signer, request.headers()) {
        return r;
    }
    if !signer.metadata.counts {
        return failure(StatusCode::NOT_FOUND, "counting_disabled");
    }
    let Ok(body) = to_bytes(request.into_body(), MAX_COUNT_BYTES).await else {
        return failure(StatusCode::PAYLOAD_TOO_LARGE, "invalid_request_body");
    };
    match tokio::time::timeout(Duration::from_secs(45), count(&signer, body)).await {
        Ok(Ok(data)) => Json(data).into_response(),
        Ok(Err(status)) => count_error(status),
        Err(_) => count_error(StatusCode::GATEWAY_TIMEOUT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{fixture, TOKEN};
    use crate::{configure, router, AUTH};
    use axum::body::Body;
    use axum::Router;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    const LATEST: &str = "us.anthropic.claude-haiku-4-5-20251001-v1:0";
    const PRIOR: &str = "us.anthropic.claude-haiku-4-5-20250601-v1:0";
    const SONNET: &str = "global.anthropic.claude-sonnet-4-6";
    fn settings(name: &str) -> Option<String> {
        match name {
            "HEADROOM_BEDROCK_NATIVE_DISCOVERY" | "HEADROOM_BEDROCK_NATIVE_COUNT_TOKENS" => {
                Some("true".into())
            }
            "HEADROOM_BEDROCK_NATIVE_MODELS" => Some(format!("{LATEST},{PRIOR},{SONNET}")),
            "HEADROOM_BEDROCK_MODEL_MAP" => Some(format!("ops-local={SONNET},not-allowed=unknown")),
            _ => fixture(name),
        }
    }

    async fn send(
        app: &Router,
        path: &str,
        token: &'static str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> Value {
        let method = if body.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(AUTH, token)
            .header("authorization", "Bearer stale")
            .header("x-amz-security-token", "stale-session")
            .body(Body::from(body.map(|v| v.to_string()).unwrap_or_default()))
            .unwrap();
        let result = app.clone().oneshot(req).await.unwrap();
        assert_eq!(result.status(), expected);
        serde_json::from_slice(&to_bytes(result.into_body(), 1024 * 1024).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn discovery_and_counting_require_separate_explicit_opt_ins() {
        let signer = configure(fixture).await.unwrap();
        assert!(signer.metadata.endpoint.is_none());
        let app = router(signer);
        send(
            &app,
            "/v1/messages/count_tokens",
            TOKEN,
            Some(json!({})),
            StatusCode::NOT_FOUND,
        )
        .await;
        let offline = configure(|key| {
            if key == "HEADROOM_OFFLINE" {
                Some("1".into())
            } else {
                settings(key)
            }
        })
        .await
        .unwrap();
        assert!(offline.metadata.endpoint.is_none());
        let names = offline.metadata.catalog(&offline).await.unwrap();
        assert_eq!(
            offline
                .metadata
                .resolve(&names, "claude-haiku-4-5")
                .unwrap()
                .1,
            LATEST
        );
        assert_eq!(
            offline.metadata.resolve(&names, "ops-local").unwrap().1,
            SONNET
        );
        assert!(offline.metadata.resolve(&names, "not-allowed").is_none());
        assert_eq!(page(&names, "after_id=gone")["has_more"], false);
        assert_eq!(
            page(&names, "before_id=ops-local&limit=1")["first_id"],
            "claude-sonnet-4-6"
        );
    }

    #[tokio::test]
    async fn discovery_pagination_no_token_leaks_and_signed_count_tokens() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mock=Router::new().fallback(move|r:Request|{
            let tx=tx.clone();
            async move{
                let (parts,body)=r.into_parts();
                let path=parts.uri.to_string();
                tx.send((parts,to_bytes(body,16384).await.unwrap())).unwrap();
                if path.starts_with("/inference-profiles?"){
                    if path.contains("nextToken") {
                        Json(json!({"inferenceProfileSummaries":[{"inferenceProfileId":LATEST,"type":"SYSTEM_DEFINED"},
                            {"inferenceProfileId":SONNET}]})).into_response()
                    }else{
                        Json(json!({"inferenceProfileSummaries":[{"inferenceProfileId":PRIOR},
                            {"inferenceProfileId":"us.anthropic.claude-hidden-v1"}],
                            "nextToken":"page/+=="})).into_response()
                    }
                }else if path.contains("sonnet"){
                    (StatusCode::FORBIDDEN,"private provider diagnostic").into_response()
                }else{
                    Json(json!({"inputTokens":42})).into_response()
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let mut signer = configure(settings).await.unwrap();
        assert_eq!(
            signer.metadata.endpoint.as_ref().unwrap().host_str(),
            Some("bedrock.us-east-1.amazonaws.com")
        );
        signer.endpoint = Url::parse(&format!("http://{addr}/")).unwrap();
        signer.metadata.endpoint = Some(signer.endpoint.join("inference-profiles").unwrap());
        let app = router(signer);
        send(&app, "/v1/models", "wrong", None, StatusCode::UNAUTHORIZED).await;
        assert!(rx.try_recv().is_err());
        let first = send(&app, "/v1/models?limit=2", TOKEN, None, StatusCode::OK).await;
        assert_eq!(first["has_more"], true);
        assert_eq!(first["last_id"], "claude-haiku-4-5-20251001");
        let full = send(&app, "/v1/models", TOKEN, None, StatusCode::OK).await;
        assert_eq!(full["data"].as_array().unwrap().len(), 4);
        assert!(!full.to_string().contains("hidden"));
        send(
            &app,
            "/v1/models/claude-haiku-4-5%5B1m%5D",
            TOKEN,
            None,
            StatusCode::OK,
        )
        .await;
        send(
            &app,
            "/v1/models/claude-sonnet-4",
            TOKEN,
            None,
            StatusCode::NOT_FOUND,
        )
        .await;
        let count = "/v1/messages/count_tokens";
        let resp = send(
            &app,
            count,
            TOKEN,
            Some(json!({"model":"claude-haiku-4-5","messages":[],
            "system":"rules","thinking":{"budget_tokens":1024,"display":"omitted"},
            "context_management":{},"tools":[]})),
            StatusCode::OK,
        )
        .await;
        assert_eq!(resp, json!({"input_tokens":42}));
        let denied = send(
            &app,
            count,
            TOKEN,
            Some(json!({"model":"ops-local"})),
            StatusCode::FORBIDDEN,
        )
        .await;
        assert_eq!(denied["error"]["type"], "permission_error");
        assert!(!denied.to_string().contains("private"));
        send(
            &app,
            count,
            TOKEN,
            Some(json!({"model":"unauthorized"})),
            StatusCode::BAD_REQUEST,
        )
        .await;
        for n in 0..4 {
            let (parts, b) = rx.try_recv().unwrap();
            let h = parts.headers;
            assert!(h["authorization"]
                .to_str()
                .unwrap()
                .starts_with("AWS4-HMAC-SHA256 Credential=SYNTHETIC/"));
            assert_eq!(h["x-amz-security-token"], "synthetic-session");
            assert!(!h.contains_key(AUTH));
            assert_eq!(h["x-amz-content-sha256"], hex::encode(Sha256::digest(&b)));
            if n < 2 {
                assert_eq!(parts.method, Method::GET);
                let q = parts.uri.query().unwrap();
                assert!(q.contains("type=SYSTEM_DEFINED"));
                assert_eq!(q.contains("nextToken=page%2F%2B%3D%3D"), n == 1);
            } else if n == 2 {
                assert_eq!(
                    parts.uri.path(),
                    "/model/anthropic.claude-haiku-4-5-20251001-v1:0/count-tokens"
                );
                let envelope = serde_json::from_slice::<Value>(&b).unwrap();
                let raw = STANDARD
                    .decode(envelope["input"]["invokeModel"]["body"].as_str().unwrap())
                    .unwrap();
                let body: Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(body["max_tokens"], 1025);
                assert_eq!(body["system"], "rules");
                assert_eq!(body["anthropic_version"], "bedrock-2023-05-31");
                assert!(body["thinking"].get("display").is_none());
                assert!(body.get("model").is_none() && body.get("context_management").is_none());
            }
        }
        assert!(rx.try_recv().is_err());
        task.abort();
    }
}
