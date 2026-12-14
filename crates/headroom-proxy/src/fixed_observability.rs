//! Fixed-origin observability. Wire contracts: headroomlabs-ai/headroom
//! af9f752c, crates/headroom-proxy/src/{config,observability/*}.rs.
//! This listener is loopback-only. Install INSIDE its host and token guards.
//! No provider requests, credentials, request bodies, raw IDs or conversation
//! paths enter the ledger. Persistence contains aggregates, never the feed.
use super::{Request, Response, SharedState};
use crate::sse::{SseEvent, SseFramer};
use axum::{
    body::Body,
    extract::{RawQuery, State},
    http::{HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse},
    routing::get,
    Extension, Json, Router,
};
use futures_util::{stream, StreamExt};
use headroom_core::{
    auth_mode::{classify, AuthMode},
    compression_policy::CompressionPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{self, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const HOURS: usize = 48;
const DAYS: usize = 400;
const RECENT: usize = 100;
const MAX_CAPTURE: usize = 2 * 1024 * 1024;
const MAX_LEDGER: usize = 2 * 1024 * 1024;
const MAX_TOKENS: u64 = 50_000_000;
const FORMAT: &str = "headroom-native-stats";

#[derive(Clone)]
pub(super) struct Observability {
    stats: Option<Arc<Ledger>>,
    conversations: bool,
    info: bool,
    conversation_info: bool,
    policy_debug: bool,
    warn: bool,
}

/// Static subset of v0.46.0's RUST_LOG-style filter.
pub(super) fn level_for(level: &str, target: &str) -> u8 {
    event_level(level, target, &[])
}

/// Event fields are compile-time labels only. No request data, span filters,
/// regexes or value comparisons are involved. Evaluate once at startup.
pub(super) fn event_level(level: &str, target: &str, fields: &[&str]) -> u8 {
    fn rank(name: &str) -> Option<u8> {
        ["off", "error", "warn", "info", "debug", "trace"]
            .iter()
            .position(|level| level.eq_ignore_ascii_case(name))
            .map(|i| i as u8)
            .or_else(|| name.parse::<u8>().ok().filter(|n| *n <= 5))
    }

    let mut selected = 0;
    let mut specificity = (0, "");
    for rule in level.split(',').filter(|rule| !rule.is_empty()) {
        let (prefix, field, value) = if let Some((prefix, selector)) = rule.split_once('[') {
            let Some((field, suffix)) = selector.strip_prefix('{').and_then(|s| s.split_once("}]"))
            else {
                continue;
            };
            if !fields.contains(&field) {
                continue;
            }
            let value = match suffix {
                "" | "=" => 5,
                _ => match suffix.strip_prefix('=').and_then(rank) {
                    Some(value) => value,
                    None => return 3,
                },
            };
            (prefix, field, value)
        } else {
            // The official binary falls back to INFO on an invalid filter,
            // even if the malformed directive targeted another module.
            if !rule
                .trim_start()
                .starts_with(|c: char| c.is_alphanumeric() || "-_:".contains(c))
            {
                return 3;
            }
            match rule.split_once('=') {
                Some((prefix, _)) if prefix.starts_with(char::is_whitespace) => return 3,
                Some((prefix, "")) => (prefix, "", 5),
                Some((prefix, name)) => match rank(name) {
                    Some(value) => (prefix, "", value),
                    None => return 3,
                },
                None => rank(rule).map_or((rule, "", 5), |value| ("", "", value)),
            }
        };
        // Longest target prefix wins. A matching field takes priority
        // within a target, then lexical field order, then the last duplicate.
        if target.starts_with(prefix) && (prefix.len(), field) >= specificity {
            specificity = (prefix.len(), field);
            selected = value;
        }
    }
    selected
}

impl Observability {
    pub(super) fn new(
        stats: bool,
        path: Option<PathBuf>,
        conversations: bool,
        level: &str,
    ) -> io::Result<Self> {
        let level_for = |target: &str| level_for(level, target);
        if stats && path.as_ref().is_some_and(|p| p.file_name().is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid native stats file",
            ));
        }
        let stats = stats.then(|| Ledger::open(path.or_else(default_path)));
        Ok(Self {
            stats,
            conversations,
            info: level_for("headroom_proxy") >= 3,
            policy_debug: level_for("headroom_proxy::proxy") >= 4,
            warn: level_for("headroom_proxy") >= 2,
            conversation_info: level_for("headroom_proxy::handlers::conversations") >= 3,
        })
    }

    pub(super) fn wrap(&self, app: Router<SharedState>) -> Router<SharedState> {
        let app = if let Some(ledger) = &self.stats {
            app.route("/stats", get(snapshot))
                .route("/stats/timeseries", get(timeseries))
                .route("/stats/events", get(events))
                .route("/dashboard", get(dashboard))
                .layer(Extension(ledger.clone()))
        } else {
            app
        };
        app.layer(middleware::from_fn_with_state(self.clone(), observe))
    }

    pub(super) fn announce(&self, listen: SocketAddr) {
        if self.info {
            eprintln!(
                "{}",
                json!({"level":"INFO","fields":{"event":"proxy_listening",
                "message":format!("headroom-proxy listening on http://{listen} (fixed origin)"),
                "stats":self.stats.is_some()}})
            );
        }
        if !self.conversations && self.warn {
            eprintln!(
                "{}",
                json!({"level":"WARN","fields":{"event":"conversations_passthrough_disabled"}})
            );
        }
    }
    pub(super) fn flush(&self) {
        if let Some(ledger) = &self.stats {
            ledger.flush();
        }
    }
}

// Use only finite, literal route names for logs. In particular, don't include
// the URI, query, item id, upstream origin, user agent, or any caller headers.
fn conversation(path: &str, method: &Method) -> Option<&'static str> {
    let path = path.strip_prefix("/v1/conversations")?;
    let mut parts = path.split('/');
    let route = match (
        parts.next()?,
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        ("", None, None, None, None) if method == Method::POST => "conversations.create",
        ("", Some(id), None, None, None) if !id.is_empty() => match *method {
            Method::GET | Method::HEAD => "conversations.get",
            Method::POST => "conversations.update",
            Method::DELETE => "conversations.delete",
            _ => return None,
        },
        ("", Some(id), Some("items"), None, None) if !id.is_empty() => match *method {
            Method::GET | Method::HEAD => "conversations.items.list",
            Method::POST => "conversations.items.create",
            _ => return None,
        },
        ("", Some(id), Some("items"), Some(item), None) if !id.is_empty() && !item.is_empty() => {
            match *method {
                Method::GET | Method::HEAD => "conversations.items.get",
                Method::DELETE => "conversations.items.delete",
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(route)
}

/// The selected policy and the classified mode are intentionally
/// independent. Neither carries a credential or a user identifier.
#[derive(Clone, Copy)]
pub(super) struct ModeDecision {
    pub(super) auth: AuthMode,
    pub(super) policy: CompressionPolicy,
}

impl ModeDecision {
    pub(super) fn new(headers: &super::HeaderMap, enforce: bool) -> Self {
        let auth = classify(headers);
        let policy = CompressionPolicy::for_mode(if enforce { auth } else { AuthMode::Payg });
        Self { auth, policy }
    }

    fn trace(self, enforce: bool) {
        // Use only a bounded vocabulary. No paths, account hints other
        // than the coarse class, headers, request IDs or text.
        eprintln!(
            "{}",
            json!({"level":"DEBUG","fields":{
                "event":"policy_selected",
                "auth_mode":self.auth.as_str(),
                "enforcement":if enforce {"enabled"} else {"disabled"},
                "live_zone_only":self.policy.live_zone_only,
                "cache_aligner_enabled":self.policy.cache_aligner_enabled,
                "volatile_token_threshold":self.policy.volatile_token_threshold,
                "max_lossy_ratio":self.policy.max_lossy_ratio as f64,
                "toin_read_only":self.policy.toin_read_only,
            }})
        );
    }
}

async fn observe(State(obs): State<Observability>, mut req: Request, next: Next) -> Response {
    if req.method() == Method::POST
        && matches!(
            req.uri().path(),
            "/v1/chat/completions" | "/v1/responses" | "/v1/messages"
        )
    {
        if let Some(target) = req
            .extensions()
            .get::<super::Target>()
            .filter(|t| t.vertex.is_none())
        {
            let enforce = target.enforce_auth_mode_policy;
            let mode = ModeDecision::new(req.headers(), enforce);
            if obs.policy_debug {
                mode.trace(enforce);
            }
            req.extensions_mut().insert(mode);
        }
    }
    let path = req.uri().path();
    if obs.conversations && obs.conversation_info {
        if let Some(route) = conversation(path, req.method()) {
            eprintln!(
                "{}",
                json!({"level":"INFO","fields":{"event":"conversations_passthrough_pr_c4",
                "method":req.method().as_str(),"route":route,"passthrough_only":true,"compression_in_scope":false}})
            );
        }
    }
    let Some(ledger) = obs.stats else {
        return next.run(req).await;
    };
    // The dedicated Vertex listener never bills catch-all traffic.
    // Keep the project, region and arbitrary model labels out of stats.
    let selected = match req
        .extensions()
        .get::<super::Target>()
        .and_then(|t| t.vertex.as_ref())
    {
        Some(scope) => {
            (req.method() == Method::POST && scope.matches(path)).then_some(("vertex", "unknown"))
        }
        None => lane(req.method(), path),
    };
    let Some(lane) = selected else {
        return next.run(req).await;
    };
    if req.headers().get_all("content-type").iter().count() != 1
        || !req.headers()["content-type"].to_str().is_ok_and(|s| {
            s.split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        return next.run(req).await;
    }
    // Respect the fixed listener's rollout switch as well as --stats.
    // With Responses streaming disabled, count the request once but never
    // inspect its SSE content. Other providers and JSON stay independent.
    let inspect_sse = match lane.0 {
        "vertex" => path.ends_with(":streamRawPredict"),
        "openai_responses" => req
            .extensions()
            .get::<super::Target>()
            .is_none_or(|t| t.enable_responses_streaming),
        _ => true,
    };
    let started = Instant::now();
    let mut response = next.run(req).await;
    let mut pending = Pending::new(ledger, lane, started);
    if let Some(model) = response.extensions().get::<RequestModel>() {
        pending.model = model.0;
    }
    if !response.status().is_success() {
        pending.failed = true;
        return response;
    }
    let Some(permit) = pending.ledger.readers.clone().try_acquire_owned().ok() else {
        // Under pressure still count the request. Never wait for telemetry.
        return response;
    };
    let h = response.headers();
    if h.contains_key("content-encoding") || h.get_all("content-type").iter().count() != 1 {
        return response;
    }
    let mime = h["content-type"]
        .to_str()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    pending.decoder = match mime.as_str() {
        "application/json" => Decoder::Json(Vec::new()),
        "text/event-stream" if inspect_sse && lane.0 == "vertex" => {
            Decoder::Sse(SseFramer::native_frames())
        }
        "text/event-stream" if inspect_sse => Decoder::Sse(SseFramer::new()),
        _ if mime.ends_with("+json") => Decoder::Json(Vec::new()),
        _ => return response,
    };
    pending.permit = Some(permit);
    let stream = std::mem::take(response.body_mut()).into_data_stream();
    *response.body_mut() = Body::from_stream(stream::unfold(
        (stream, pending),
        |(mut stream, mut pending)| async move {
            let chunk = stream.next().await?;
            match &chunk {
                Ok(bytes) => pending.feed(bytes),
                Err(_) => pending.failed = true,
            }
            Some((chunk, (stream, pending)))
        },
    ));
    response
}

type Lane = (&'static str, &'static str);
fn lane(method: &Method, path: &str) -> Option<Lane> {
    if method != Method::POST {
        return None;
    }
    Some(match path {
        "/v1/messages" => ("anthropic", "unknown"),
        "/v1/chat/completions" => ("openai_chat", "unknown"),
        "/v1/responses" => ("openai_responses", "unknown"),
        _ => return None,
    })
}

// Reviewed cards, USD per million tokens [input, output, read, write].
// Not live prices. v0.46.0 crates/headroom-proxy/data/model_prices_and_context_window.json
// SHA256 7af81eb522eb30e121964c1b6e540a4b04a8c4faffe309f92df8fa3556af9147.
// Do not guess unknown prices, or retain a client-controlled model string.
const CARDS: &[(&str, [f64; 4])] = &[
    ("claude-sonnet-4-5", [3., 15., 0.3, 3.75]),
    ("claude-sonnet-4-5-20250929", [3., 15., 0.3, 3.75]),
    ("claude-sonnet-4-6", [3., 15., 0.3, 3.75]),
    ("claude-opus-4-6", [5., 25., 0.5, 6.25]),
    ("claude-haiku-4-5", [1., 5., 0.1, 1.25]),
    ("claude-haiku-4-5-20251001", [1., 5., 0.1, 1.25]),
    ("claude-haiku-5-5", [0.1, 0.5, 0.01, 0.125]),
    ("gpt-4o", [2.5, 10., 1.25, 2.5]),
    ("gpt-4o-mini", [0.15, 0.60, 0.075, 0.15]),
    ("gpt-5", [1.25, 10., 0.125, 1.25]),
    ("gpt-5.1", [1.25, 10., 0.125, 1.25]),
    ("gpt-5.2", [1.75, 14., 0.175, 1.75]),
    ("gpt-5-mini", [0.25, 2., 0.025, 0.25]),
];
// The optional metadata interceptor can report an allowlisted request
// label to the response observer without retaining any caller string.
#[derive(Clone, Copy)]
pub(super) struct RequestModel(&'static str);

impl RequestModel {
    pub(super) fn new(label: &str) -> Self {
        Self(known_model(label))
    }
}

fn known_model(model: &str) -> &'static str {
    let model = model.trim();
    // Only canonical IDs may be persisted. The pinned catalog has no distinct
    // OpenAI route or numeric-revision cards for these GPT IDs. Never strip
    // arbitrary providers, nested routes or textual billing tiers.
    let (key, routed) = match model.split_once('/') {
        None => (model, false),
        Some((provider, tail)) if provider.eq_ignore_ascii_case("openai") && model.len() <= 120 => {
            let key = match tail.rsplit_once(':') {
                Some((bare, rev)) if !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()) => {
                    bare
                }
                _ => tail,
            };
            (key, true)
        }
        Some(_) => return "unknown",
    };
    CARDS
        .iter()
        .find(|(name, _)| (!routed || name.starts_with("gpt-")) && name.eq_ignore_ascii_case(key))
        .map_or("unknown", |c| c.0)
}
fn prices(model: &str, total: u64) -> Option<[f64; 4]> {
    if total > 100_000 && model == "claude-haiku-5-5" {
        return Some([0.5, 2.5, 0.05, 0.625]);
    }
    if total > 200_000 && matches!(model, "claude-sonnet-4-5" | "claude-sonnet-4-5-20250929") {
        return Some([6., 22.5, 0.6, 7.5]);
    }
    CARDS.iter().find(|(name, _)| *name == model).map(|c| c.1)
}

#[derive(Default)]
enum Decoder {
    #[default]
    None,
    Json(Vec<u8>),
    Sse(SseFramer),
}

struct Pending {
    ledger: Arc<Ledger>,
    provider: &'static str,
    model: &'static str,
    started: Instant,
    failed: bool,
    usage: Option<[u64; 4]>,
    decoder: Decoder,
    permit: Option<OwnedSemaphorePermit>,
}

impl Pending {
    fn new(ledger: Arc<Ledger>, (provider, model): Lane, started: Instant) -> Self {
        Self {
            ledger,
            provider,
            model,
            started,
            failed: false,
            usage: None,
            decoder: Decoder::None,
            permit: None,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        match &mut self.decoder {
            Decoder::None => (),
            Decoder::Json(buf) => {
                if chunk.len() > MAX_CAPTURE - buf.len() {
                    self.decoder = Decoder::None;
                } else {
                    buf.extend_from_slice(chunk);
                }
            }
            Decoder::Sse(_) => {
                for chunk in chunk.chunks(16 * 1024) {
                    let Decoder::Sse(framer) = &mut self.decoder else {
                        break;
                    };
                    framer.push(chunk);
                    loop {
                        let Decoder::Sse(framer) = &mut self.decoder else {
                            break;
                        };
                        match framer.next_event() {
                            Some(Ok(frame)) => self.frame(frame),
                            Some(Err(_)) => continue,
                            None => break,
                        }
                    }
                }
            }
        }
    }

    fn frame(&mut self, frame: SseEvent) {
        if frame.is_done_sentinel() || frame.data.len() > MAX_CAPTURE {
            return;
        }
        let event = frame.event_name.as_deref();
        if matches!(
            event,
            Some("error" | "response.failed" | "response.incomplete")
        ) {
            self.failed = true;
            return;
        }
        // Match native SSE state machines without accumulating generated
        // text, tool arguments, or IDs. Ignore unrelated or unnamed frames.
        let Ok(v) = serde_json::from_slice::<Value>(&frame.data) else {
            return;
        };
        match (self.provider, event) {
            ("openai_responses", Some("response.created")) => self.model(&v["response"]),
            ("openai_responses", Some("response.completed")) => self.tokens(&v["response"]),
            ("anthropic" | "vertex", Some("message_start")) => {
                self.model(&v["message"]);
                self.tokens(&v["message"]);
            }
            ("anthropic" | "vertex", Some("message_delta")) => self.tokens(&v),
            ("openai_chat", _) => {
                self.model(&v);
                self.tokens(&v);
            }
            _ => (),
        }
    }

    fn model(&mut self, v: &Value) {
        if self.model == "unknown" {
            if let Some(label) = v["model"].as_str() {
                self.model = known_model(label);
            }
        }
    }

    fn tokens(&mut self, v: &Value) {
        let Some(values) = usage(self.provider, &v["usage"]) else {
            return;
        };
        if matches!(self.provider, "anthropic" | "vertex") {
            // Anthropic usage is cumulative; the delta can omit input.
            let acc = self.usage.get_or_insert([0; 4]);
            for (slot, n) in acc.iter_mut().zip(values) {
                *slot = (*slot).max(n);
            }
        } else {
            self.usage = Some(values);
        }
    }

    fn payload(&mut self, raw: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(raw) else {
            return;
        };
        if value.get("error").is_some_and(|v| !v.is_null())
            || matches!(
                value["type"].as_str(),
                Some("error" | "response.failed" | "response.incomplete")
            )
            || matches!(value["status"].as_str(), Some("failed" | "incomplete"))
        {
            self.failed = true;
        }
        self.model(&value);
        self.tokens(&value);
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        match std::mem::take(&mut self.decoder) {
            Decoder::Json(raw) => self.payload(&raw),
            Decoder::Sse(mut parser) => {
                if let Ok(Some(frame)) = parser.take_tail() {
                    self.frame(frame);
                }
            }
            Decoder::None => (),
        }
        self.ledger.record(self);
    }
}

fn usage(provider: &str, v: &Value) -> Option<[u64; 4]> {
    let n = |s: &str| v.get(s).and_then(Value::as_u64);
    let raw = match provider {
        "openai_chat" | "openai_responses" => {
            let (input, output, details) = if provider == "openai_chat" {
                (
                    "prompt_tokens",
                    "completion_tokens",
                    "prompt_tokens_details",
                )
            } else {
                ("input_tokens", "output_tokens", "input_tokens_details")
            };
            let total = n(input)?;
            let read = v[details]["cached_tokens"].as_u64().unwrap_or(0).min(total);
            [total - read, n(output).unwrap_or(0), read, 0]
        }
        _ => {
            n("input_tokens").or(n("output_tokens"))?;
            [
                n("input_tokens").unwrap_or(0),
                n("output_tokens").unwrap_or(0),
                n("cache_read_input_tokens").unwrap_or(0),
                n("cache_creation_input_tokens").unwrap_or(0),
            ]
        }
    };
    Some(raw.map(|i| i.min(MAX_TOKENS)))
}

type TotalsMap = BTreeMap<String, Totals>;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Totals {
    requests: u64,
    failed: u64,
    compressed: u64,
    cached: u64,
    tokens_before: u64,
    tokens_after: u64,
    tokens_saved: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    compression_savings_usd: f64,
    cache_savings_usd: f64,
    input_cost_usd: f64,
    output_cost_usd: f64,
    latency_sum_ms: u64,
    latency_count: u64,
}

impl Totals {
    fn event(p: &Pending) -> Self {
        let ms = p.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let mut t = Self {
            requests: 1,
            latency_sum_ms: ms,
            latency_count: u64::from(ms > 0),
            ..Self::default()
        };
        if p.failed {
            t.failed = 1;
            return t;
        }
        let [input, output, read, write] = p.usage.unwrap_or_default();
        t.input_tokens = input;
        t.output_tokens = output;
        t.cache_read_tokens = read;
        t.cache_write_tokens = write;
        t.cached = u64::from(read > 0);
        if let Some([i, o, r, w]) = prices(p.model, input + read + write) {
            t.input_cost_usd = (input as f64 * i + read as f64 * r + write as f64 * w) / 1e6;
            t.output_cost_usd = output as f64 * o / 1e6;
            t.cache_savings_usd =
                ((read as f64 * (i - r).max(0.) - write as f64 * (w - i).max(0.)) / 1e6).max(0.);
        }
        t
    }

    fn add(&mut self, v: &Self) {
        macro_rules! counters {
            ($($name:ident),*)=>{$(self.$name=self.$name.saturating_add(v.$name);)*};
        }
        counters!(
            requests,
            failed,
            compressed,
            cached,
            tokens_before,
            tokens_after,
            tokens_saved,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            latency_sum_ms,
            latency_count
        );
        self.compression_savings_usd += v.compression_savings_usd;
        self.cache_savings_usd += v.cache_savings_usd;
        self.input_cost_usd += v.input_cost_usd;
        self.output_cost_usd += v.output_cost_usd;
    }

    fn valid(&self) -> bool {
        [
            self.compression_savings_usd,
            self.cache_savings_usd,
            self.input_cost_usd,
            self.output_cost_usd,
        ]
        .iter()
        .all(|n| n.is_finite() && (0.0..=1e25).contains(n))
    }

    fn view(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        let input = self
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        let percent = |a: u64, b: u64| {
            if b == 0 {
                0.
            } else {
                // Divide before scaling, as in v0.46.0's ledger JSON view.
                (a as f64 / b as f64) * 100.0
            }
        };
        v["savings_usd"] = json!(self.compression_savings_usd + self.cache_savings_usd);
        v["total_cost_usd"] = json!(self.input_cost_usd + self.output_cost_usd);
        v["savings_percent"] = json!(percent(
            self.tokens_saved,
            input.saturating_add(self.tokens_saved)
        ));
        v["compression_percent"] = json!(percent(self.tokens_saved, self.tokens_before));
        v["cache_hit_percent"] = json!(percent(self.cache_read_tokens, input));
        v["average_latency_ms"] = json!(if self.latency_count == 0 {
            0.
        } else {
            self.latency_sum_ms as f64 / self.latency_count as f64
        });
        v
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    format: String,
    version: u32,
    first_seen_at: Option<String>,
    lifetime: Totals,
    per_provider: TotalsMap,
    per_model: TotalsMap,
    days: TotalsMap,
    hours: TotalsMap,
}

impl Saved {
    fn fresh() -> Self {
        Self {
            format: FORMAT.to_owned(),
            version: 1,
            ..Self::default()
        }
    }
    fn valid(&self) -> bool {
        self.format == FORMAT
            && self.version == 1
            && self.lifetime.valid()
            && self.first_seen_at.as_deref().is_none_or(valid_timestamp)
            && self.days.len() <= DAYS
            && self.hours.len() <= HOURS
            && self.days.keys().all(|s| parse_day(s).is_some())
            && self.hours.keys().all(|s| {
                s.len() == 13
                    && s.get(..10).and_then(parse_day).is_some()
                    && s.as_bytes()[10] == b'T'
                    && s.get(11..).is_some_and(|v| valid_field(v, 23))
            })
            && self.per_model.len() <= 101
            && self
                .per_model
                .keys()
                .all(|m| matches!(m.as_str(), "unknown" | "other") || known_model(m) == m)
            && self.per_provider.keys().all(|p| {
                matches!(
                    p.as_str(),
                    "anthropic" | "openai_chat" | "openai_responses" | "bedrock" | "vertex"
                )
            })
            && [&self.days, &self.hours, &self.per_model, &self.per_provider]
                .into_iter()
                .all(|m| m.values().all(Totals::valid))
    }
}

struct Counters {
    saved: Saved,
    session: Totals,
    providers: TotalsMap,
    recent: VecDeque<Value>,
    dirty: bool,
    healthy: bool,
}

struct Ledger {
    counters: Mutex<Counters>,
    path: Option<PathBuf>,
    file: Mutex<Option<Disk>>,
    started: Instant,
    timestamp: String,
    readers: Arc<Semaphore>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn trim(map: &mut TotalsMap, n: usize) {
    while map.len() > n {
        map.pop_first();
    }
}

impl Ledger {
    fn open(path: Option<PathBuf>) -> Arc<Self> {
        let (saved, file, healthy) = match path.as_deref().map(Disk::load) {
            None => (Saved::fresh(), None, true),
            Some(Ok((saved, disk))) => (saved, Some(disk), true),
            // Never overwrite or rename an unreadable, foreign, or newer
            // file. Continue in memory, exposing the persistence error.
            Some(Err(_)) => (Saved::fresh(), None, false),
        };
        let ledger = Arc::new(Self {
            counters: Mutex::new(Counters {
                saved,
                session: Totals::default(),
                providers: TotalsMap::new(),
                recent: VecDeque::new(),
                dirty: false,
                healthy,
            }),
            path,
            file: Mutex::new(file),
            started: Instant::now(),
            timestamp: now(),
            readers: Arc::new(Semaphore::new(8)),
        });
        if healthy && ledger.path.is_some() {
            let weak = Arc::downgrade(&ledger);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        let Some(ledger) = weak.upgrade() else { break };
                        if lock(&ledger.counters).dirty {
                            let _ = tokio::task::spawn_blocking(move || ledger.flush()).await;
                        }
                    }
                });
            }
        }
        ledger
    }

    fn record(&self, p: &Pending) {
        let t = Totals::event(p);
        let ts = now();
        let [input, output, read, write] = p.usage.unwrap_or_default();
        let recent = json!({
            "request_id":"","timestamp":ts,"provider":p.provider,"model":p.model,
            "tokens_before":0,"tokens_after":0,"tokens_saved":0,
            "input_tokens":input,"output_tokens":output,"cache_read_tokens":read,"cache_write_tokens":write,
            "compression_savings_usd":0.0,"cache_savings_usd":t.cache_savings_usd,
            "compression_percent":0.0,"latency_ms":t.latency_sum_ms,"failed":p.failed,
            "transforms":[],"priced":prices(p.model,0).is_some(),"usage_observed":p.usage.is_some()
        });
        let mut c = lock(&self.counters);
        c.session.add(&t);
        c.providers.entry(p.provider.into()).or_default().add(&t);
        let s = &mut c.saved;
        s.first_seen_at.get_or_insert_with(|| ts.clone());
        s.lifetime.add(&t);
        s.per_provider.entry(p.provider.into()).or_default().add(&t);
        s.per_model.entry(p.model.into()).or_default().add(&t);
        s.days.entry(ts[..10].into()).or_default().add(&t);
        s.hours.entry(ts[..13].into()).or_default().add(&t);
        trim(&mut s.days, DAYS);
        trim(&mut s.hours, HOURS);
        c.recent.push_front(recent);
        c.recent.truncate(RECENT);
        c.dirty = self.path.is_some();
    }

    fn flush(&self) {
        let Some(path) = &self.path else { return };
        let mut file = lock(&self.file);
        let Some(disk) = file.as_mut() else { return };
        let saved = {
            let mut c = lock(&self.counters);
            if !std::mem::take(&mut c.dirty) {
                return;
            }
            c.saved.clone()
        };
        let ok = disk.save(path, &saved).is_ok();
        let mut c = lock(&self.counters);
        c.healthy = ok;
        c.dirty |= !ok;
    }

    fn snapshot(&self) -> Value {
        let (s, providers, p, tail, healthy, dirty) = {
            let c = lock(&self.counters);
            (
                c.session.clone(),
                c.providers.clone(),
                c.saved.clone(),
                c.recent.iter().take(10).cloned().collect::<Vec<_>>(),
                c.healthy,
                c.dirty,
            )
        };
        let views = |map: &TotalsMap| {
            Value::Object(
                map.iter()
                    .map(|(name, t)| (name.clone(), t.view()))
                    .collect(),
            )
        };
        json!({
            "proxy":"headroom-rust","version":env!("CARGO_PKG_VERSION"),"started_at":self.timestamp,
            "uptime_seconds":self.started.elapsed().as_secs(),"first_seen_at":p.first_seen_at,
            "summary":{"api_requests":s.requests},
            "requests":{"total":s.requests,"failed":s.failed,"compressed":s.compressed,"cached":s.cached},
            "tokens":{"input":s.input_tokens,"output":s.output_tokens,"cache_read":s.cache_read_tokens,
                "cache_write":s.cache_write_tokens,"saved":s.tokens_saved,"proxy_compression_saved":s.tokens_saved},
            "session":s.view(),"session_by_provider":views(&providers),"lifetime":p.lifetime.view(),
            "lifetime_by_provider":views(&p.per_provider),"lifetime_by_model":views(&p.per_model),
            "recent_requests":tail,"pricing":{"basis":"v0.46.0-subset","unknown":"unpriced"},
            "persistence":{"enabled":self.path.is_some(),"path":self.path.as_ref().map(|p|p.display().to_string()),
                "healthy":healthy,"dirty":dirty,
                "error":(!healthy).then_some("native stats file refused or unavailable; in-memory statistics only")}
        })
    }
}

fn default_path() -> Option<PathBuf> {
    let home = || {
        std::env::var("HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("USERPROFILE")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .map(PathBuf::from)
    };
    let workspace = std::env::var("HEADROOM_WORKSPACE_DIR").unwrap_or_default();
    let dir = match workspace.trim() {
        "" => home()?.join(".headroom"),
        s if s.starts_with("~/") => home()?.join(s[2..].trim_start_matches('/')),
        s => PathBuf::from(s),
    };
    Some(dir.join("native_stats.json"))
}

// Pin prior file contents to avoid overwriting an unrelated file, another
// instance's ledger or an operator's replacement. Never follow a file symlink.
struct Disk {
    prior: Option<[u8; 32]>,
}
fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "native stats file refused")
}

fn read_regular(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= MAX_LEDGER as u64 => (),
        _ => return Err(refused()),
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((MAX_LEDGER + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_LEDGER {
        return Err(refused());
    }
    Ok(Some(bytes))
}

impl Disk {
    fn load(path: &Path) -> io::Result<(Saved, Self)> {
        let Some(bytes) = read_regular(path)? else {
            return Ok((Saved::fresh(), Self { prior: None }));
        };
        let saved: Saved = serde_json::from_slice(&bytes).map_err(|_| refused())?;
        if !saved.valid() {
            return Err(refused());
        }
        Ok((
            saved,
            Self {
                prior: Some(Sha256::digest(bytes).into()),
            },
        ))
    }

    fn save(&mut self, path: &Path, saved: &Saved) -> io::Result<()> {
        let body = serde_json::to_vec(saved)?;
        if body.len() > MAX_LEDGER {
            return Err(refused());
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let temp = parent.join(format!(
            ".native_stats.{}.{:x}.tmp",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut out = options.open(&temp)?;
        let result = (|| {
            out.write_all(&body)?;
            out.sync_all()?;
            drop(out);
            if let Some(hash) = self.prior {
                let bytes = read_regular(path)?.ok_or_else(refused)?;
                if <[u8; 32]>::from(Sha256::digest(bytes)) != hash {
                    return Err(refused());
                }
                fs::rename(&temp, path)?;
            } else {
                // Unlike rename, a fresh install must never clobber an
                // unrelated file that appeared since process startup.
                fs::hard_link(&temp, path)?;
            }
            self.prior = Some(Sha256::digest(body).into());
            Ok(())
        })();
        let _ = fs::remove_file(temp);
        result
    }
}

// UTC Gregorian day arithmetic, independent of process timezone or locale.
// Keep generated labels four-digit-year and byte-slice safe.
fn origin(y: u64) -> u64 {
    let n = y - 1;
    365 * n + n / 4 - n / 100 + n / 400
}
fn months(y: u64) -> [u64; 12] {
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    [
        31,
        28 + u64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
}
fn label(day: u64) -> String {
    let d = origin(1970) + day.min(origin(10000) - origin(1970) - 1);
    let (mut y, mut upper) = (1970, 10000);
    while y + 1 < upper {
        let mid = (y + upper) / 2;
        if origin(mid) <= d {
            y = mid
        } else {
            upper = mid
        }
    }
    let mut day = d - origin(y);
    let mut month = 1;
    for count in months(y) {
        if day < count {
            break;
        }
        day -= count;
        month += 1;
    }
    format!("{y:04}-{month:02}-{:02}", day + 1)
}
fn now() -> String {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        label(t / 86400),
        t / 3600 % 24,
        t / 60 % 60,
        t % 60
    )
}
fn parse_day(day: &str) -> Option<u64> {
    if day.len() != 10 || !day.is_ascii() || day.as_bytes()[4] != b'-' || day.as_bytes()[7] != b'-'
    {
        return None;
    }
    let y = day[..4].parse::<u64>().ok()?;
    let m = day[5..7].parse::<usize>().ok()?;
    let d = day[8..].parse::<u64>().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=months(y)[m - 1]).contains(&d)
    {
        return None;
    }
    let n = origin(y) - origin(1970) + months(y)[..m - 1].iter().sum::<u64>() + d - 1;
    (label(n) == day).then_some(n)
}
fn valid_field(s: &str, max: u8) -> bool {
    s.len() == 2 && s.bytes().all(|c| c.is_ascii_digit()) && s.parse::<u8>().is_ok_and(|v| v <= max)
}
fn valid_timestamp(s: &str) -> bool {
    s.len() == 20
        && s.is_ascii()
        && parse_day(&s[..10]).is_some()
        && &s[10..11] == "T"
        && valid_field(&s[11..13], 23)
        && &s[13..14] == ":"
        && valid_field(&s[14..16], 59)
        && &s[16..17] == ":"
        && valid_field(&s[17..19], 59)
        && s.ends_with('Z')
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        "cache-control",
        HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn snapshot(Extension(ledger): Extension<Arc<Ledger>>) -> Response {
    no_store(Json(ledger.snapshot()).into_response())
}
fn param(query: &RawQuery, key: &str) -> Result<Option<String>, StatusCode> {
    let mut matches = url::form_urlencoded::parse(query.0.as_deref().unwrap_or("").as_bytes())
        .filter(|(k, _)| k == key);
    let value = matches.next().map(|(_, v)| v.into_owned());
    if matches.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(value)
}

async fn timeseries(
    Extension(ledger): Extension<Arc<Ledger>>,
    query: RawQuery,
) -> Result<Response, StatusCode> {
    let bucket = param(&query, "bucket")?.unwrap_or_else(|| "day".into());
    let source = {
        let c = lock(&ledger.counters);
        match bucket.as_str() {
            "hour" => c.saved.hours.clone(),
            "day" | "week" | "month" => c.saved.days.clone(),
            _ => {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"type":"unknown_bucket",
                "message":"bucket must be one of: hour, day, week, month"}})),
                )
                    .into_response())
            }
        }
    };
    let mut totals = TotalsMap::new();
    for (key, total) in source {
        let k = match bucket.as_str() {
            "hour" => format!("{key}:00:00Z"),
            "month" => key[..7].to_string(),
            "week" => {
                let Some(day) = parse_day(&key) else { continue };
                label(day.saturating_sub((day + 3) % 7))
            }
            _ => key,
        };
        totals.entry(k).or_default().add(&total);
    }
    let points = totals
        .into_iter()
        .map(|(label, t)| {
            let mut v = t.view();
            v["timestamp"] = json!(label);
            v
        })
        .collect::<Vec<_>>();
    Ok(no_store(
        Json(json!({"bucket":bucket,"points":points,"retention":{"hours":HOURS,"days":DAYS}}))
            .into_response(),
    ))
}

async fn events(
    Extension(ledger): Extension<Arc<Ledger>>,
    query: RawQuery,
) -> Result<Response, StatusCode> {
    let limit = param(&query, "limit")?
        .map(|s| s.parse::<usize>())
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .unwrap_or(50)
        .clamp(1, RECENT);
    let rows = lock(&ledger.counters)
        .recent
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>();
    Ok(no_store(
        Json(json!({"events":rows,"capacity":RECENT})).into_response(),
    ))
}

async fn dashboard(Extension(ledger): Extension<Arc<Ledger>>) -> Response {
    // Interpolate only pre-typed numbers, never caller-controlled text.
    let (t, l) = {
        let c = lock(&ledger.counters);
        (c.session.clone(), c.saved.lifetime.clone())
    };
    let mut page=no_store(Html(format!(r#"<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Headroom Proxy — Savings</title><style>
body{{margin:6vh auto;max-width:44rem;padding:1rem;font:1rem/1.6 system-ui;color:#18352f;background:#fbfaf5}}
table{{width:100%;text-align:right;font-variant-numeric:tabular-nums}}th,td{{padding:.65rem;border-bottom:1px solid #ccd5cc}}
th:first-child{{text-align:left}}p{{color:#4d655d}}a{{color:#075b48}}
</style><h1>Headroom Proxy — Savings</h1>
<table><tr><th>Metric</th><th>Session</th><th>Lifetime</th></tr>
<tr><th>Requests</th><td>{}</td><td>{}</td></tr>
<tr><th>Failed</th><td>{}</td><td>{}</td></tr>
<tr><th>Cached requests</th><td>{}</td><td>{}</td></tr>
<tr><th>Uncached input tokens</th><td>{}</td><td>{}</td></tr>
<tr><th>Output tokens</th><td>{}</td><td>{}</td></tr>
<tr><th>Estimated cache savings</th><td>USD {:.6}</td><td>USD {:.6}</td></tr></table>
<p>Fixed-origin passthrough does not compress requests. Estimates use a subset of v0.46.0 prices; unpriced models contribute no dollar amount. Reload to update.</p>
<a href="/stats">JSON snapshot</a> · <a href="/stats/timeseries">Daily totals</a> · <a href="/stats/events">Recent events</a></html>"#,
        t.requests,l.requests,t.failed,l.failed,t.cached,l.cached,t.input_tokens,l.input_tokens,
        t.output_tokens,l.output_tokens,t.cache_savings_usd,l.cache_savings_usd)).into_response());
    page.headers_mut().insert("content-security-policy",HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"));
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tower::ServiceExt;

    fn row(l: &Arc<Ledger>, name: &'static str, body: &[u8]) {
        let mut p = Pending::new(l.clone(), (name, "unknown"), Instant::now());
        p.decoder = Decoder::Json(Vec::new());
        for chunk in body.chunks(7) {
            p.feed(chunk);
        }
    }

    #[test]
    fn one_static_field_can_narrow_a_target_but_cannot_match_values() {
        let choose = |filter| {
            event_level(
                filter,
                "headroom_core::cache_control",
                &["message", "field", "rule"],
            )
        };
        assert_eq!(choose("[{rule}]=warn"), 2);
        assert_eq!(choose("debug,[{rule}]=off"), 0);
        assert_eq!(choose("debug,[{unknown}]=off"), 4);
        assert_eq!(choose("headroom_core=off,[{message}]=debug"), 0);
        assert_eq!(choose("headroom_core=off,headroom_core[{rule}]=warn"), 2);
        assert_eq!(choose("[{rule}]=warn,[{field}]=off"), 2);
        assert_eq!(choose("[{field}]=warn,[{rule}]=off"), 0);
        assert_eq!(choose("[{rule}]=warn,[{rule}]=off"), 0);
        assert_eq!(choose("[{rule=secret}]=trace"), 0);
        assert_eq!(choose("headroom_core[span{rule}]=trace"), 0);
        assert_eq!(level_for("[{rule}]=trace", "headroom_core"), 0);
    }

    #[test]
    fn static_log_targets_and_numeric_levels() {
        const PROXY: &str = "headroom_proxy::compression::anthropic";
        const CORE: &str = "headroom_core::cache_control";
        for (filter, proxy, core) in [
            ("headroom_proxy", 5, 0),
            ("headroom_core::cache=", 0, 5),
            ("unrelated", 0, 0),
            ("headroom=4", 4, 4),
            ("debug,,headroom_proxy::=off,", 0, 4),
            ("headroom_proxy=5,headroom_proxy=0", 0, 0),
            (
                "off,headroom_proxy::compression=trace,headroom_proxy=info",
                5,
                0,
            ),
            ("0,headroom_proxy::compression::anth=DeBuG", 4, 0),
            ("warn,headroom_core::cache=1", 2, 1),
            ("debug,elsewhere=invalid", 3, 3),
            ("error,headroom_proxy[span]=debug", 1, 1),
            ("", 0, 0),
        ] {
            assert_eq!(level_for(filter, PROXY), proxy, "{filter}");
            assert_eq!(level_for(filter, CORE), core, "{filter}");
        }
    }

    #[test]
    fn top_level_flags_and_redacted_conversation_routes() {
        let off = Observability::new(false, Some(PathBuf::new()), false, "off").unwrap();
        assert!(off.stats.is_none() && !off.info && !off.warn && !off.conversation_info);
        let cfg = Observability::new(
            false,
            None,
            true,
            "warn,headroom_proxy::handlers::conversations=info",
        )
        .unwrap();
        assert!(cfg.stats.is_none() && !cfg.info && cfg.conversation_info && cfg.warn);
        assert_eq!(
            conversation("/v1/conversations/private/items/hidden", &Method::DELETE),
            Some("conversations.items.delete")
        );
        assert!(conversation("/v1/conversations/private/items", &Method::DELETE).is_none());
        assert!(
            conversation("/v1/conversations/private/items/hidden/extra", &Method::GET).is_none()
        );
        assert!(lane(&Method::POST, "/model/id/invoke").is_none());
        assert!(lane(&Method::GET, "/v1/responses").is_none());
    }

    #[test]
    fn routed_gpt_uses_only_reviewed_canonical_keys() {
        for alias in ["openai/gpt-4o", "OPENAI/GPT-4O:2", " openai/gpt-4o:012 "] {
            assert_eq!(known_model(alias), "gpt-4o");
            let mut saved = Saved::fresh();
            saved.per_model.insert(alias.into(), Totals::default());
            assert!(!saved.valid());
        }
        for unknown in [
            "openai/gpt-4o:free",
            "openai/gpt-4o:",
            "openai/gpt-4o:２",
            "openai/gpt-4o:2:3",
            "openai/other/gpt-4o",
            "other/gpt-4o",
            "openai/claude-haiku-5-5",
            "openai/ gpt-4o",
            "gpt-4o:not-listed",
        ] {
            assert_eq!(known_model(unknown), "unknown");
        }
        let long = format!("openai/gpt-4o:{}", "1".repeat(120));
        assert_eq!(known_model(&long), "unknown");
        let ledger = Ledger::open(None);
        row(
            &ledger,
            "openai_chat",
            br#"{"model":"openai/gpt-4o:2","usage":{"prompt_tokens":90,"completion_tokens":12,"prompt_tokens_details":{"cached_tokens":60}}}"#,
        );
        let s = ledger.snapshot();
        assert_eq!(s["lifetime_by_model"]["gpt-4o"]["requests"], 1);
        assert_eq!(s["recent_requests"][0]["priced"], true);
        assert_eq!(s["session"]["input_cost_usd"], 0.00015);
        assert_eq!(s["session"]["output_cost_usd"], 0.00012);
        assert_eq!(s["session"]["cache_savings_usd"], 0.000075);
        assert!(!s.to_string().contains("openai/gpt-4o"));
    }

    #[tokio::test]
    async fn cache_hit_percent_uses_the_native_json_number_in_every_scope() {
        // af9f752c observability/ledger.rs:359. No tolerance: changing the
        // operation order changes the actual JSON number, not just a KPI.
        for (input, read, write, expected) in [
            (0, 0, 0, "0.0"),
            (13, 0, 0, "0.0"),
            (1, 1, 1, "33.33333333333333"),
            (1, 2, 0, "66.66666666666666"),
            (6, 1, 0, "14.285714285714285"),
            (18, 17, 2, "45.94594594594595"),
            (0, 37, 0, "100.0"),
        ] {
            let ledger = Ledger::open(None);
            let body = json!({"model":"claude-haiku-4-5","usage":{
                "input_tokens":input, "cache_read_input_tokens":read,
                "cache_creation_input_tokens":write
            }});
            row(&ledger, "anthropic", body.to_string().as_bytes());
            let response = snapshot(Extension(ledger)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let raw = to_bytes(response.into_body(), MAX_CAPTURE).await.unwrap();
            let stats: Value = serde_json::from_slice(&raw).unwrap();
            for scope in [
                &stats["session"],
                &stats["session_by_provider"]["anthropic"],
                &stats["lifetime"],
                &stats["lifetime_by_provider"]["anthropic"],
                &stats["lifetime_by_model"]["claude-haiku-4-5"],
            ] {
                assert_eq!(scope["cache_hit_percent"].to_string(), expected);
            }
        }
        let totals = Totals {
            input_tokens: 2,
            tokens_saved: 1,
            tokens_before: 3,
            tokens_after: 2,
            ..Default::default()
        };
        for field in ["savings_percent", "compression_percent"] {
            assert_eq!(totals.view()[field].to_string(), "33.33333333333333");
        }
    }

    #[tokio::test]
    async fn hourly_points_expand_utc_labels_only_on_the_wire() {
        let ledger = Ledger::open(None);
        let keys = ["2023-12-31T23", "2024-01-01T00", "2024-02-29T05"];
        {
            let mut counters = lock(&ledger.counters);
            for hour in keys {
                let totals = Totals {
                    requests: 1,
                    input_tokens: 2,
                    cache_read_tokens: 1,
                    ..Default::default()
                };
                counters.saved.hours.insert(hour.into(), totals.clone());
                counters.saved.days.insert(hour[..10].into(), totals);
            }
            assert!(counters.saved.valid());
        }
        for (bucket, labels) in [
            ("hour", ["2023-12-31T23:00:00Z", "2024-01-01T00:00:00Z", "2024-02-29T05:00:00Z"]),
            ("day", ["2023-12-31", "2024-01-01", "2024-02-29"]),
            ("week", ["2023-12-25", "2024-01-01", "2024-02-26"]),
            ("month", ["2023-12", "2024-01", "2024-02"]),
        ] {
            let query = RawQuery(Some(format!("bucket={bucket}")));
            let response = timeseries(Extension(ledger.clone()), query).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            let raw = to_bytes(response.into_body(), MAX_CAPTURE).await.unwrap();
            let series: Value = serde_json::from_slice(&raw).unwrap();
            let points = series["points"].as_array().unwrap();
            assert_eq!(points.len(), labels.len());
            for (point, label) in points.iter().zip(labels) {
                assert_eq!(point["timestamp"], label);
                assert_eq!(point["requests"], 1);
                assert_eq!(point["cache_hit_percent"].to_string(), "33.33333333333333");
            }
        }
        let counters = lock(&ledger.counters);
        assert!(counters.saved.valid());
        assert!(counters.saved.hours.keys().map(String::as_str).eq(keys));
    }

    #[test]
    fn haiku_context_includes_reads_and_writes_before_pricing_all_buckets() {
        for (input, read, write, expected) in [
            (99_839, 150, 10, [9_986_650, 6_000, 13_250]),
            (99_796, 4, 200, [10_004_640, 6_000, 0]),
            (99_986, 10, 5, [49_996_625, 30_000, 3_875]),
        ] {
            let ledger = Ledger::open(None);
            let body = json!({"model":"claude-haiku-5-5","usage":{
                "input_tokens":input, "output_tokens":12,
                "cache_read_input_tokens":read, "cache_creation_input_tokens":write
            }});
            row(&ledger, "anthropic", body.to_string().as_bytes());
            let s = ledger.snapshot();
            assert_eq!(s["recent_requests"][0]["priced"], true);
            let fields = ["input_cost_usd", "output_cost_usd", "cache_savings_usd"];
            for (field, n) in fields.into_iter().zip(expected) {
                let nanos = s["session"][field].as_f64().unwrap() * 1e9;
                assert!((nanos - f64::from(n)).abs() < 1e-4, "{field} for {input}");
            }
        }
    }

    #[test]
    fn usage_pricing_boundaries_malformed_and_unknown_records() {
        let ledger = Ledger::open(None);
        row(&ledger,"anthropic",br#"{"model":"claude-sonnet-4-5-20250929","usage":{"input_tokens":100,"output_tokens":25,"cache_read_input_tokens":40,"cache_creation_input_tokens":10}}"#);
        let s = ledger.snapshot();
        assert_eq!(
            s["tokens"],
            json!({"input":100,"output":25,"cache_read":40,"cache_write":10,"saved":0,"proxy_compression_saved":0})
        );
        assert_eq!(s["session_by_provider"]["anthropic"]["requests"], 1);
        assert_eq!(s["requests"]["cached"], 1);
        assert_eq!(s["session"]["input_cost_usd"], 0.0003495);
        assert!(s["session"]["cache_savings_usd"].as_f64().unwrap() > 0.0);
        assert_eq!(prices("claude-sonnet-4-5", 200000).unwrap()[0], 3.);
        assert_eq!(prices("claude-sonnet-4-5", 200001).unwrap()[0], 6.);
        row(&ledger,"openai_chat",br#"{"model":"gpt-4o","usage":{"prompt_tokens":90,"prompt_tokens_details":{"cached_tokens":60},"completion_tokens":12}}"#);
        row(&ledger,"openai_responses",br#"{"model":"sk-synthetic","usage":{"input_tokens":9,"output_tokens":4,"input_tokens_details":{"cached_tokens":12}}}"#);
        let s = ledger.snapshot();
        assert_eq!(s["tokens"]["input"], 130);
        assert_eq!(s["tokens"]["cache_read"], 109);
        assert_eq!(s["lifetime_by_model"]["unknown"]["input_cost_usd"], 0.);
        assert!(!s.to_string().contains("sk-synthetic"));
        assert_eq!(s["recent_requests"][0]["priced"], false);
        row(&ledger,"anthropic",br#"{"usage":{"input_tokens":18446744073709551615,"output_tokens":18446744073709551615}}"#);
        assert_eq!(ledger.snapshot()["tokens"]["input"], 50_000_130u64);
        row(
            &ledger,
            "anthropic",
            br#"{"error":{"message":"do not log"},"usage":{"input_tokens":2345}}"#,
        );
        let s = ledger.snapshot();
        assert_eq!(s["requests"]["failed"], 1);
        assert_eq!(s["tokens"]["input"], 50_000_130u64);
        assert!(!s.to_string().contains("do not log"));
    }

    #[test]
    fn streaming_usage_is_cumulative_and_in_band_error_is_free() {
        let ledger = Ledger::open(None);
        let bytes=concat!(
            "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-haiku-4-5\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":12}}}\r\n\r\n",
            "event: message_delta\ndata: {\"usage\":{\"output_tokens\":4}}\n\n",
            "event: message_delta\ndata: {\"usage\":{\"output_tokens\":8}}\n\n");
        for fail in [false, true] {
            let mut p = Pending::new(ledger.clone(), ("anthropic", "unknown"), Instant::now());
            p.decoder = Decoder::Sse(SseFramer::new());
            for chunk in bytes.as_bytes().chunks(1) {
                p.feed(chunk);
            }
            if fail {
                p.feed(b"event: error\ndata: {\"type\":\"error\"}\n\n");
            }
        }
        let s = ledger.snapshot();
        assert_eq!(s["requests"]["total"], 2);
        assert_eq!(s["requests"]["failed"], 1);
        assert_eq!(s["tokens"]["input"], 50);
        assert_eq!(s["tokens"]["cache_read"], 12);
        assert_eq!(s["tokens"]["output"], 8);
        assert_eq!(s["recent_requests"][0]["failed"], true);
        assert_eq!(s["recent_requests"][0]["cache_savings_usd"], 0.);
    }

    #[test]
    fn responses_stream_price_requires_created_and_incomplete_is_not_a_success() {
        let ledger = Ledger::open(None);
        for (created, end) in [
            (false, "completed"),
            (true, "completed"),
            (true, "incomplete"),
            (true, "failed"),
        ] {
            let mut p = Pending::new(
                ledger.clone(),
                ("openai_responses", "unknown"),
                Instant::now(),
            );
            p.decoder = Decoder::Sse(SseFramer::new());
            if created {
                p.feed(b"event: response.created\ndata: {\"response\":{\"model\":\"gpt-5\"}}\n\n");
            }
            p.feed(format!("event: response.{end}\ndata: ").as_bytes());
            p.feed(b"{\"response\":{\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":90,\"input_tokens_details\":{\"cached_tokens\":10},\"output_tokens\":20}}}\n\n");
        }
        let s = ledger.snapshot();
        assert_eq!(s["requests"]["total"], 4);
        assert_eq!(s["requests"]["failed"], 2);
        assert_eq!(s["tokens"]["input"], 160);
        assert_eq!(s["tokens"]["output"], 40);
        assert_eq!(s["lifetime_by_model"]["unknown"]["requests"], 1);
        assert_eq!(s["lifetime_by_model"]["unknown"]["total_cost_usd"], 0.);
        assert_eq!(s["session"]["input_cost_usd"], 0.00010125);
        assert_eq!(s["session"]["output_cost_usd"], 0.0002);
    }

    #[test]
    fn oversized_capture_and_ring_are_bounded() {
        let l = Ledger::open(None);
        let mut p = Pending::new(l.clone(), ("anthropic", "unknown"), Instant::now());
        p.decoder = Decoder::Json(Vec::new());
        p.feed(&vec![b' '; MAX_CAPTURE]);
        p.feed(br#"{"usage":{"input_tokens":100}}"#);
        assert!(matches!(p.decoder, Decoder::None));
        drop(p);
        for _ in 0..120 {
            row(&l, "openai_chat", b"{}");
        }
        assert_eq!(l.snapshot()["tokens"]["input"], 0);
        assert_eq!(l.snapshot()["requests"]["total"], 121);
        assert_eq!(lock(&l.counters).recent.len(), RECENT);
        assert_eq!(
            l.snapshot()["recent_requests"].as_array().unwrap().len(),
            10
        );
        for d in [
            "1970-01-01",
            "1999-12-31",
            "2000-02-29",
            "2026-12-13",
            "9999-12-31",
        ] {
            assert_eq!(label(parse_day(d).unwrap()), d);
        }
        for d in [
            "éö-01-01",
            "2024-02-31",
            "2024-2-18",
            "2100-02-29",
            "1970-00-00",
        ] {
            assert!(parse_day(d).is_none());
        }
        assert!(valid_timestamp(&now()));
    }

    #[test]
    fn restart_loads_only_aggregates_and_refuses_to_replace_other_files() {
        let dir = std::env::temp_dir().join(format!(
            "native-ledger-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("stats.json");
        let ledger = Ledger::open(Some(path.clone()));
        row(&ledger,"anthropic",br#"{"model":"claude-sonnet-4-5","id":"sensitive-id","content":"no user data","usage":{"input_tokens":60}}"#);
        ledger.flush();
        let saved = fs::read_to_string(&path).unwrap();
        for private in [
            "sensitive-id",
            "no user data",
            "recent_requests",
            "request_id",
        ] {
            assert!(!saved.contains(private));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let l = Ledger::open(Some(path.clone()));
        let snapshot = l.snapshot();
        assert_eq!(snapshot["session"]["requests"], 0);
        assert_eq!(snapshot["lifetime"]["input_tokens"], 60);
        assert_eq!(snapshot["recent_requests"], json!([]));
        row(&l, "anthropic", b"{}");
        l.flush();
        assert_eq!(
            Ledger::open(Some(path.clone())).snapshot()["lifetime"]["requests"],
            2
        );
        fs::write(&path, "unrelated file").unwrap();
        for l in [l, Ledger::open(Some(path.clone()))] {
            row(&l, "anthropic", b"{}");
            l.flush();
            assert_eq!(l.snapshot()["persistence"]["healthy"], false);
            assert_eq!(fs::read_to_string(&path).unwrap(), "unrelated file");
        }
        #[cfg(unix)]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(Disk::load(&link).is_err());
            fs::remove_file(link).unwrap();
        }
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn only_eligible_json_posts_record_and_stats_routes_are_local_only_when_enabled() {
        let app = |obs: &Observability| {
            let router = Router::new().fallback(axum::routing::any(|| async {
                Json(json!({"model":"gpt-4o","usage":{"input_tokens":8,"output_tokens":3}}))
            }));
            obs.wrap(router)
                .with_state::<()>(Arc::new(super::super::ProxyState::new(
                    super::super::ProxyConfig {
                        stateless: true,
                        ..Default::default()
                    },
                )))
        };
        async fn call(r: &Router, method: Method, path: &str, kind: &str) -> (StatusCode, Vec<u8>) {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", kind)
                .body(Body::empty())
                .unwrap();
            let res = r.clone().oneshot(req).await.unwrap();
            (
                res.status(),
                to_bytes(res.into_body(), MAX_CAPTURE)
                    .await
                    .unwrap()
                    .to_vec(),
            )
        }
        let obs = Observability::new(false, None, true, "off").unwrap();
        let disabled = app(&obs);
        let (_, raw) = call(&disabled, Method::GET, "/stats", "").await;
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap()["model"],
            "gpt-4o"
        );
        let enabled = app(&Observability {
            stats: Some(Ledger::open(None)),
            ..obs
        });
        for (path, media) in [
            ("/v1/responses", "Application/JSON; charset=utf-8"),
            ("/v1/responses", "text/plain"),
            ("/v1/conversations", "application/json"),
        ] {
            assert_eq!(call(&enabled, Method::POST, path, media).await.1, raw);
        }
        let (_, content) = call(&enabled, Method::GET, "/stats", "").await;
        let s: Value = serde_json::from_slice(&content).unwrap();
        assert_eq!(s["summary"]["api_requests"], 1);
        assert_eq!(s["tokens"]["input"], 8);
        for bucket in ["hour", "day", "week", "month"] {
            let (status, bytes) = call(
                &enabled,
                Method::GET,
                &format!("/stats/timeseries?bucket={bucket}"),
                "",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let ts: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(ts["bucket"], bucket);
            assert_eq!(ts["points"][0]["requests"], 1);
        }
        for path in [
            "/stats/timeseries?bucket=bad",
            "/stats/events?limit=-1",
            "/stats/events?limit=3&limit=4",
        ] {
            assert_eq!(
                call(&enabled, Method::GET, path, "").await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let (_, page) = call(&enabled, Method::GET, "/dashboard", "").await;
        let page = String::from_utf8(page).unwrap();
        assert!(page.contains("Headroom Proxy — Savings"));
        assert!(!page.contains("src=") && !page.contains("http:") && !page.contains("https:"));
    }
}
