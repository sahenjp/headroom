//! Explicit, caller-authorized Vertex Anthropic publisher profile.
//!
//! Compare headroomlabs-ai/headroom af9f752, crates/headroom-proxy/src/
//! vertex/{mod,envelope,raw_predict}.rs. Unlike the ADC-backed handler,
//! this listener never discovers or substitutes an account. It has a
//! narrower policy: one origin, one project and location, no other relay.
use super::{filtered, fixed_observability::RequestModel, invalid, Request, Response, Target};
use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use std::sync::Arc;

#[path = "fixed_vertex_headers.rs"]
mod metadata;
#[path = "fixed_vertex_tables.rs"]
mod tables;

/// Configuration for a dedicated Vertex listener. No live rewrites.
/// Remote traffic requires the exact regional Google HTTPS origin.
/// A local fixture is explicit and accepts synthetic bearers only.
pub struct VertexCaller {
    pub project: String,
    pub region: String,
    pub loopback_fixture: bool,
    pub max_body_bytes: Option<usize>,
}

#[derive(Clone)]
pub(super) struct Scope {
    prefix: Arc<str>,
    fixture: bool,
    limit: usize,
}

const MAX_ENVELOPE: usize = 2 * 1024 * 1024;

fn project_id(s: &str) -> bool {
    let ident = (6..=30).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ident || ((6..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
}

fn region_id(s: &str) -> bool {
    let name = s.trim_end_matches(|ch: char| ch.is_ascii_digit());
    let letters = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase());
    s.len() <= 40
        && (1..=2).contains(&(s.len() - name.len()))
        && name
            .split_once('-')
            .is_some_and(|(a, b)| letters(a) && letters(b))
}

fn model_id(s: &str) -> bool {
    let Some(name) = s.strip_prefix("claude-") else {
        return false;
    };
    let name = match name.split_once('@') {
        Some((name, version))
            if version.len() == 8 && version.bytes().all(|b| b.is_ascii_digit()) =>
        {
            name
        }
        Some(_) => return false,
        None => name,
    };
    s.len() <= 128
        && name.split(['-', '.']).all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

// RFC 6750 b64token. Invalid, ambiguous or listener-only credentials
// must never be replaced with an ambient credential or forwarded anyway.
fn bearer(auth: &str, fixture: bool) -> bool {
    let Some((scheme, raw)) = auth.split_once(' ') else {
        return false;
    };
    let token = raw.trim_start_matches(' ').trim_end_matches('=');
    scheme.eq_ignore_ascii_case("bearer")
        && !token.is_empty()
        && auth.len() <= 8192
        && token.starts_with("fixture-only.") == fixture
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

fn error(status: StatusCode, reason: &'static str) -> Response {
    let mut response = Response::new(Body::from(reason));
    *response.status_mut() = status;
    response
}

impl Scope {
    pub(super) fn new(config: VertexCaller, raw: &str, ceiling: usize) -> std::io::Result<Self> {
        let VertexCaller {
            project,
            region,
            loopback_fixture: fixture,
            max_body_bytes,
        } = config;
        if !project_id(&project) || !region_id(&region) {
            return Err(invalid("invalid Vertex project or region"));
        }
        // Compare the *operator string*, before any URL normalization.
        // No aliases, prefixes, userinfo, alternate ports or DNS names in fixtures.
        let origin = raw.strip_suffix('/').unwrap_or(raw);
        let allowed = if fixture {
            ["http://127.0.0.1:", "http://[::1]:"].iter().any(|prefix| {
                origin.strip_prefix(prefix).is_some_and(|suffix| {
                    suffix
                        .parse::<u16>()
                        .is_ok_and(|n| n > 0 && suffix == n.to_string())
                })
            })
        } else {
            origin == format!("https://{region}-aiplatform.googleapis.com")
        };
        if !allowed {
            return Err(invalid(
                "Vertex requires its exact regional HTTPS origin or an explicit loopback fixture",
            ));
        }
        let limit = max_body_bytes
            .unwrap_or(ceiling)
            .min(ceiling)
            .min(MAX_ENVELOPE);
        if limit == 0 {
            return Err(invalid("Vertex body limit must be positive"));
        }
        Ok(Self {
            prefix: format!(
                "/v1beta1/projects/{project}/locations/{region}/publishers/anthropic/models/"
            )
            .into(),
            fixture,
            limit,
        })
    }

    pub(super) fn is_fixture(&self) -> bool {
        self.fixture
    }

    pub(super) fn matches(&self, path: &str) -> bool {
        path.starts_with(self.prefix.as_ref())
    }

    pub(super) async fn forward(&self, target: &Target, req: Request) -> Response {
        let (parts, body) = req.into_parts();
        let path = parts.uri.path();
        let Some(action) = path.strip_prefix(self.prefix.as_ref()) else {
            return error(StatusCode::NOT_FOUND, "outside Vertex scope");
        };
        if parts.method != Method::POST {
            return error(StatusCode::METHOD_NOT_ALLOWED, "");
        }
        let Some((model, verb)) = action.rsplit_once(':') else {
            return error(StatusCode::NOT_FOUND, "vertex path: bad model_action");
        };
        if !matches!(verb, "rawPredict" | "streamRawPredict") {
            return error(StatusCode::NOT_FOUND, "vertex: unknown verb");
        }
        if !model_id(model)
            || !matches!(
                (verb, parts.uri.query()),
                (_, None)
                    | ("streamRawPredict", Some("alt=sse"))
                    | ("rawPredict", Some("alt=json"))
            )
        {
            return error(StatusCode::BAD_REQUEST, "invalid Vertex resource");
        }
        if parts.headers.contains_key(header::UPGRADE)
            || parts.headers.contains_key(header::CONTENT_ENCODING)
            || parts.headers.contains_key("x-goog-user-project")
            || parts.headers.contains_key("x-goog-api-key")
            || parts.headers.contains_key("x-api-key")
        {
            return error(StatusCode::BAD_REQUEST, "unsupported Vertex headers");
        }
        // Apply Connection exclusions first; then use a positive allowlist.
        // This also drops cookies and all user-controlled routing metadata.
        let filtered = filtered(&parts.headers);
        let Some(auth) = one(&filtered, "authorization")
            .filter(|h| h.to_str().is_ok_and(|s| bearer(s, self.fixture)))
        else {
            return error(StatusCode::UNAUTHORIZED, "Vertex caller bearer required");
        };
        let Some(content_type) = one(&filtered, "content-type").filter(|h| {
            h.to_str().is_ok_and(|s| {
                let mut fields = s.split(';').map(str::trim);
                fields
                    .next()
                    .is_some_and(|x| x.eq_ignore_ascii_case("application/json"))
                    && fields
                        .next()
                        .is_none_or(|x| x.eq_ignore_ascii_case("charset=utf-8"))
                    && fields.next().is_none()
            })
        }) else {
            return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Vertex requires JSON");
        };
        // Only the synthetic fixture profile may reach this transform.
        // Honor both limits even for library callers with distinct ceilings.
        let tables = target
            .interceptor
            .as_ref()
            .filter(|p| self.fixture && p.tables_enabled());
        let limit = tables.map_or(self.limit, |p| p.max.min(self.limit));
        let too_large = || {
            error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds buffer limit",
            )
        };
        if parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|n| n > limit as u64)
        {
            return too_large();
        }
        let Ok(bytes) = to_bytes(body, limit).await else {
            return too_large();
        };
        let bytes = {
            let Some(envelope) = super::super::parse_provider_body(&bytes)
                .filter(|v| v.get("anthropic_version").is_some() && v.get("model").is_none())
            else {
                return error(StatusCode::BAD_REQUEST, "vertex envelope invalid");
            };
            if tables.is_some()
                && std::env::var_os("HEADROOM_LIVE_ZONE_DISABLE_ARMS").is_none_or(|s| s.is_empty())
            {
                tables::rewrite(model, verb, &parts.headers, &bytes, envelope).unwrap_or(bytes)
            } else {
                bytes
            }
        };

        let mut url = target.base.clone();
        url.set_path(path);
        url.set_query(parts.uri.query());
        if url.origin() != target.base.origin()
            || url.path() != path
            || url.query() != parts.uri.query()
        {
            return error(StatusCode::BAD_REQUEST, "invalid Vertex resource");
        }
        let mut auth = auth.clone();
        auth.set_sensitive(true);
        let Some(request_id) = metadata::request_id(&filtered) else {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Vertex request ID unavailable",
            );
        };
        let outbound = target
            .client
            .post(url)
            .header(header::AUTHORIZATION, auth)
            .header(header::CONTENT_TYPE, content_type)
            .header("x-request-id", &request_id)
            .headers(metadata::negotiation(&filtered, verb == "streamRawPredict"));
        let Ok(reply) = outbound.body(bytes).send().await else {
            return error(StatusCode::BAD_GATEWAY, "vertex upstream error");
        };
        // Never forward a redirect that might cause a client to replay its
        // authenticated request or body at another destination.
        if reply.status().is_redirection() {
            return error(StatusCode::BAD_GATEWAY, "Vertex redirects are disabled");
        }
        let status = reply.status();
        let headers = super::filtered(reply.headers());
        let mut out = Response::new(Body::from_stream(reply.bytes_stream()));
        *out.status_mut() = status;
        for name in [
            header::CONTENT_TYPE,
            header::CONTENT_ENCODING,
            header::RETRY_AFTER,
            header::CACHE_CONTROL,
        ] {
            for value in headers.get_all(&name) {
                out.headers_mut().append(name.clone(), value.clone());
            }
        }
        out.headers_mut().insert("x-request-id", request_id);
        out.extensions_mut().insert(RequestModel::new(model));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(fixture: bool) -> VertexCaller {
        VertexCaller {
            project: "test-scope".into(),
            region: "asia-northeast1".into(),
            loopback_fixture: fixture,
            max_body_bytes: None,
        }
    }
    #[test]
    fn exact_origin_not_a_suffix_or_normalized_url() {
        let origin = "https://asia-northeast1-aiplatform.googleapis.com";
        let live = Scope::new(config(false), origin, MAX_ENVELOPE + 1).unwrap();
        assert_eq!(live.limit, MAX_ENVELOPE);
        assert!(Scope::new(config(false), &format!("{origin}/"), 64).is_ok());
        assert!(Scope::new(config(false), origin, 0).is_err());
        for bad in [
            "https://aiplatform.googleapis.com",
            "https://us-central1-aiplatform.googleapis.com",
            "http://asia-northeast1-aiplatform.googleapis.com",
            "https://asia-northeast1-aiplatform.googleapis.com.other.invalid",
            "https://asia-northeast1-aiplatform.googleapis.com:443",
            "https://asia-northeast1-aiplatform.googleapis.com@other.invalid",
            "https://user@asia-northeast1-aiplatform.googleapis.com",
            "https://asia-northeast1-aiplatform.googleapis.com/other/..",
            "https://asia-northeast1-aiplatform.googleapis.com?token=example",
            "http://127.0.0.1:9000",
        ] {
            assert!(Scope::new(config(false), bad, 1024).is_err());
        }
    }

    #[test]
    fn loopback_profile_has_no_names_or_public_destinations() {
        for good in ["http://127.0.0.1:8443", "http://[::1]:5000/"] {
            let mut cfg = config(true);
            cfg.max_body_bytes = Some(123);
            assert_eq!(Scope::new(cfg, good, 1024).unwrap().limit, 123);
        }
        for bad in [
            "http://127.1:8080",
            "http://localhost:8080",
            "http://127.0.0.1:0",
            "http://127.0.0.1:80/path",
            "http://[::]:8080",
            "http://127.0.0.1",
            "https://asia-northeast1-aiplatform.googleapis.com",
        ] {
            assert!(Scope::new(config(true), bad, 1024).is_err());
        }
    }

    #[test]
    fn validate_resource_components_before_dispatch() {
        for name in ["test-project-12345", "123456789012"] {
            assert!(project_id(name));
        }
        for bad in [
            "a",
            "invalid-",
            "a/other",
            "../project",
            "upperCase",
            "x%2fslash",
        ] {
            assert!(!project_id(bad));
        }
        for name in ["us-central1", "europe-west12", "asia-northeast1"] {
            assert!(region_id(name));
        }
        for bad in ["a.b-1", "global", "us-central1.a", "a\0-b1"] {
            assert!(!region_id(bad));
        }
        for id in [
            "claude-3-5-sonnet@20240620",
            "claude-opus-4-6",
            "claude-sonnet-4.5",
        ] {
            assert!(model_id(id));
        }
        for bad in [
            "claude-",
            "claude-:a",
            "claude-../a",
            "claude-a%2fb",
            "claude-a@1",
            "claude-a@20240101@20240102",
            "claude-a..b",
            "unknown",
        ] {
            assert!(!model_id(bad));
        }
    }

    #[test]
    fn real_and_synthetic_credential_scopes_cannot_overlap() {
        assert!(bearer("Bearer fixture-only.example", true));
        assert!(!bearer("Bearer fixture-only.example", false));
        for valid in ["Bearer example.opaque", "bearer a+b/c==", "BEARER  a-Z_0~"] {
            assert!(bearer(valid, false));
            assert!(!bearer(valid, true));
        }
        for bad in [
            "Basic abc",
            "Bearer ",
            "Bearer ===",
            "Bearer a=b",
            "Bearer abc,abc",
            "Bearer abc def",
            "Bearer\tabc",
            "Bearer abc\r\nX: bad",
        ] {
            assert!(!bearer(bad, false));
        }
        let mut map = HeaderMap::new();
        map.append("authorization", HeaderValue::from_static("Bearer sample"));
        map.append("authorization", HeaderValue::from_static("Bearer sample"));
        assert!(one(&map, "authorization").is_none());
    }
}
