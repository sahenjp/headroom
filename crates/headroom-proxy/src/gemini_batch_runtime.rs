//! Explicit operator opt-in for v0.46.0 Google inline batch postprocessing.
//! Each router owns one bounded pool. Only the caller's authenticated GET can
//! trigger a continuation; there is no poller, persisted auth or global CCR lookup.

use super::{
    base_for, bypass, can_parse, compact_history, parse_provider_body, quota, upstream_path, Bytes,
    CompressionSummary, ForwardOptions, HeaderMap, HeaderValue, Method, Operation, Preparation,
    Provider, ProxyState, Request, Response, Route, SharedState, StatusCode, Value,
};
use crate::gemini_batch::{
    key, model_matches, requests, resolve, text, text_answer, valid_batch, valid_model, Completed,
    Wire046, MAX_ROUNDS, RETRIEVE,
};
use axum::body::Body;
use futures_util::{stream, StreamExt};
use headroom_core::{ccr::contains_ccr_marker, tokens::EstimatingTokenCounter};
use headroom_store::ccr::CompressionStore;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const TTL: Duration = Duration::from_secs(86_400);
const MAX_CONTEXTS: usize = 128;
const POOL_BYTES: usize = 64 * 1024 * 1024;
const CREATE_LIMIT: usize = 2 * 1024 * 1024;
const RESULT_LIMIT: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(120);

type Scope = [u8; 32];
type Key = (Scope, String);
type Headers = Vec<(String, String)>;

#[derive(Clone, Default)]
pub(in crate::server) struct BatchRuntime {
    pool: Option<Arc<Pool>>,
    fallback: Fallback,
}

// Formatting never creates a continuation pool or a cache entry. A
// rejected explicit profile must not fall through to regular optimization.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Fallback {
    #[default]
    Optimize,
    DefaultInline,
    Preserve,
    Format,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WireProfile {
    Off,
    EnrolledArrays,
    Single,
    Extended,
}

impl WireProfile {
    fn explicit(self) -> bool {
        matches!(self, Self::Single | Self::Extended)
    }
}

struct Pool {
    base: String,
    salt: Scope,
    by_name: Mutex<HashMap<Key, Arc<Submission>>>,
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    readers: Arc<Semaphore>,
    inspections: Semaphore,
    max_rounds: u8,
    user_arrays: bool,
    wire: WireProfile,
}

// Neither poll headers nor the submitting credential enter this structure.
// Permits also cover concurrent, failed and cancelled creates, and all
// outstanding references after removal from the lookup table.
struct Submission {
    created: Instant,
    model: String,
    keys: HashSet<String>,
    check_annotations: bool,
    _slot: OwnedSemaphorePermit,
    // Serialize only requests for this principal + batch, never hold the
    // registry lock over a network operation or while waiting for another poll.
    phase: tokio::sync::Mutex<Phase>,
}

enum Phase {
    Pending {
        original: Bytes,
        sent: Bytes,
        wire: Option<Box<Wire046>>,
        _bytes: OwnedSemaphorePermit,
    },
    // Set before the first possible POST. Cancellation cannot reopen a job.
    Spent,
    Cached {
        done: Completed,
        _bytes: OwnedSemaphorePermit,
    },
}

struct Reservation {
    _slot: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

impl Pool {
    fn new(base: String, salt: Scope) -> Self {
        Self {
            base,
            salt,
            by_name: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_CONTEXTS)),
            bytes: Arc::new(Semaphore::new(POOL_BYTES)),
            readers: Arc::new(Semaphore::new(32)),
            inspections: Semaphore::new(4),
            max_rounds: 1,
            user_arrays: false,
            wire: WireProfile::Off,
        }
    }

    // Only evict inactive completions, never pending work. Losing a cache
    // entry degrades to upstream passthrough, not another paid request.
    fn make_room(&self, bytes: usize, need_slot: bool) -> Option<()> {
        let mut map = self.by_name.lock().ok()?;
        while self.bytes.available_permits() < bytes
            || (need_slot && self.slots.available_permits() == 0)
        {
            let key = map
                .iter()
                .filter(|(_, job)| {
                    Arc::strong_count(job) == 1
                        && job
                            .phase
                            .try_lock()
                            .is_ok_and(|phase| !matches!(*phase, Phase::Pending { .. }))
                })
                .min_by_key(|(_, job)| job.created)?
                .0
                .clone();
            map.remove(&key);
        }
        Some(())
    }

    fn reserve(&self, len: usize) -> Option<Reservation> {
        if len == 0 || len > CREATE_LIMIT {
            return None;
        }
        self.make_room(2 * len, true)?;
        Some(Reservation {
            _slot: self.slots.clone().try_acquire_owned().ok()?,
            // A replacement must be strictly smaller than the original.
            _bytes: self
                .bytes
                .clone()
                .try_acquire_many_owned((2 * len) as u32)
                .ok()?,
        })
    }
}

enum Action {
    Create,
    Read(String, Headers),
    Forget(String),
}

pub(super) struct Candidate {
    pool: Arc<Pool>,
    scope: Scope,
    action: Action,
}

pub(super) struct Transaction {
    request: Candidate,
    submission: Arc<Submission>,
    _reader: Option<OwnedSemaphorePermit>,
}

impl BatchRuntime {
    pub(in crate::server) fn from_env(state: &ProxyState) -> Self {
        // Do not turn previously unsupported rows into billable calls on
        // existing =1 deployments. A misspelled profile also fails closed.
        let wire = match std::env::var("HEADROOM_GEMINI_BATCH_WIRE_046").as_deref() {
            // Only the on-wire representation may change for previously
            // eligible arrays. Neither user arrays nor calls are opt-out.
            Err(std::env::VarError::NotPresent) => WireProfile::EnrolledArrays,
            Ok("" | "0") => WireProfile::Off,
            Ok("1") => WireProfile::Single,
            Ok("extended") => WireProfile::Extended,
            Ok("format") if !state.config.lossless && state.config.frozen_message_count == 0 => {
                return Self {
                    pool: None,
                    fallback: Fallback::Format,
                }
            }
            _ => {
                return Self {
                    pool: None,
                    fallback: Fallback::Preserve,
                }
            }
        };
        // The release supplies the implicit user role even without a
        // compressor. Never broaden eligibility on configured listeners.
        if wire == WireProfile::EnrolledArrays
            && !state.config.lossless
            && state.config.frozen_message_count == 0
            && std::env::var_os("HEADROOM_GEMINI_BATCH_CONTINUATION").is_none()
            && std::env::var_os("HEADROOM_GEMINI_BATCH_USER_ARRAYS").is_none()
            && std::env::var_os("HEADROOM_GEMINI_BATCH_MAX_ROUNDS").is_none()
        {
            return Self {
                pool: None,
                fallback: Fallback::DefaultInline,
            };
        }
        Self {
            pool: Self::enable(state, wire),
            fallback: if wire.explicit() {
                Fallback::Preserve
            } else {
                Fallback::Optimize
            },
        }
    }

    pub(super) fn fallback(req: &Request, path_query: &str, route: Route<'_>) -> Fallback {
        if route.op != Operation::Batch {
            return Fallback::Optimize;
        }
        let mode = req
            .extensions()
            .get::<Self>()
            .map(|s| s.fallback)
            .unwrap_or_default();
        let path = path_query.strip_suffix("?alt=json").unwrap_or(path_query);
        if mode == Fallback::Format && !Self::plain(path, req.headers()) {
            return Fallback::Preserve;
        }
        if mode == Fallback::DefaultInline
            && (!Self::plain(path, req.headers())
                || req.headers().keys().any(|key| {
                    key.as_str().contains("signature") || key.as_str().starts_with("x-amz-")
                }))
        {
            return Fallback::Optimize;
        }
        mode
    }

    fn enable(state: &ProxyState, wire: WireProfile) -> Option<Arc<Pool>> {
        if state.config.lossless
            || state.store.is_none()
            || std::env::var("HEADROOM_GEMINI_BATCH_CONTINUATION").as_deref() != Ok("1")
        {
            return None;
        }
        let base = base_for(Provider::Gemini, false)?;
        let mut salt = [0; 32];
        if rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut salt)
            .is_err()
        {
            return None;
        }
        let mut pool = Pool::new(base, salt);
        // Existing one-round deployments never incur additional calls unless
        // the operator explicitly opts in to a larger per-row ceiling.
        pool.max_rounds = match std::env::var("HEADROOM_GEMINI_BATCH_MAX_ROUNDS") {
            Err(std::env::VarError::NotPresent) => 1,
            Ok(raw) => match raw.parse::<u8>() {
                Ok(n @ 1..=MAX_ROUNDS) if raw.len() == 1 => n,
                _ => return None,
            },
            _ => return None,
        };
        pool.user_arrays = std::env::var("HEADROOM_GEMINI_BATCH_USER_ARRAYS").as_deref() == Ok("1");
        if wire.explicit() && !pool.user_arrays {
            return None;
        }
        pool.wire = wire;
        Some(Arc::new(pool))
    }

    fn plain(path: &str, headers: &HeaderMap) -> bool {
        if path.contains('?')
            || !can_parse(headers)
            || headers.get_all("content-type").iter().count() > 1
            || super::super::immutable_body(headers)
            || bypass(headers)
            || headers.get_all("x-headroom-bypass").iter().count() > 1
            || [
                "x-headroom-base-url",
                "x-headroom-mode",
                "cookie",
                "x-api-key",
                "x-goog-request-params",
                "x-goog-authuser",
                "x-goog-quota-user",
                "proxy-authorization",
                "range",
                "if-range",
                "if-none-match",
                "if-modified-since",
                "repr-digest",
                "x-goog-hash",
            ]
            .iter()
            .any(|k| headers.contains_key(*k))
        {
            return false;
        }
        true
    }

    pub(super) fn capture(req: &Request, path_query: &str, route: Route<'_>) -> Option<Candidate> {
        let pool = req.extensions().get::<Self>()?.pool.as_ref()?;
        if route.provider != Provider::Gemini
            || (route.op != Operation::Batch && !path_query.starts_with("/v1beta/batches/"))
        {
            return None;
        }
        let path = path_query.strip_suffix("?alt=json").unwrap_or(path_query);
        let headers = req.headers();
        if !Self::plain(path, headers) {
            return None;
        }
        let project_prefix = req.uri().path().strip_suffix(path)?;
        let (scope, replay) = identity(pool, headers, project_prefix)?;
        let action = if route.op == Operation::Batch && valid_model(route.model) {
            Action::Create
        } else {
            let name = path.strip_prefix("/v1beta/")?;
            match *req.method() {
                Method::GET if valid_batch(name) => Action::Read(name.into(), replay),
                Method::DELETE if valid_batch(name) => Action::Forget(name.into()),
                Method::POST => {
                    let name = name.strip_suffix(":cancel")?;
                    if !valid_batch(name) {
                        return None;
                    }
                    Action::Forget(name.into())
                }
                _ => return None,
            }
        };
        // Never mix an old submission with a reconfigured destination.
        if base_for(Provider::Gemini, false)? != pool.base {
            return None;
        }
        pool.by_name
            .lock()
            .ok()?
            .retain(|_, entry| entry.created.elapsed() < TTL);
        Some(Candidate {
            pool: pool.clone(),
            scope,
            action,
        })
    }
}

// af9f752c _gemini_contents_to_messages defaults a missing role to
// "user". Only admit an otherwise complete single text turn. Reuse
// format_inline's envelope, key, text, marker and byte limits; do not
// merge text parts, rewrite policy, add tools or enroll a continuation.
pub(super) fn default_role(body: &Value, len: usize) -> Option<Bytes> {
    if len > CREATE_LIMIT {
        return None;
    }
    let [row] = body["batch"]["input_config"]["requests"]["requests"]
        .as_array()?
        .as_slice()
    else {
        return None;
    };
    let request = row.get("request")?;
    let [turn] = request["contents"].as_array()?.as_slice() else {
        return None;
    };
    if row["metadata"].as_object()?.len() != 1
        || request.get("systemInstruction").is_some()
        || request
            .get("tools")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        || turn.get("role").is_some()
        || turn["parts"].as_array()?.len() != 1
    {
        return None;
    }
    let text = turn["parts"][0]["text"].as_str()?;
    if text.contains("<<ccr:") || text.contains("__dropped:") || text.contains("_ccr_dropped") {
        return None;
    }
    format_inline(body.clone(), len)
}

// Mirrors the af9f752 text-only message round trip, independently of
// SmartCrusher. Validate the whole envelope before emitting any change.
// No synthetic tool, storage key, savings claim, or extra upstream call.
pub(super) fn format_inline(mut body: Value, len: usize) -> Option<Bytes> {
    if len > CREATE_LIMIT || body.as_object()?.len() != 1 || body["batch"].as_object()?.len() != 1 {
        return None;
    }
    requests(&body)?;
    let rows = body
        .get_mut("batch")?
        .get_mut("input_config")?
        .get_mut("requests")?
        .get_mut("requests")?
        .as_array_mut()?;
    let mut changed = false;
    for row in rows {
        let id = key(row)?;
        if row.as_object()?.len() != 2
            || !Wire046::valid_annotations(&row["metadata"])
            || id.len() > 256
            || id.trim() != id
            || id.chars().any(char::is_control)
        {
            return None;
        }
        let request = row.get("request")?;
        let normalized = Wire046::format_text(request)?;
        changed |= *request != normalized;
        // Match batch.py's row field order when rewriting a batch.
        *row = json!({"request":normalized,"metadata":row["metadata"]});
    }
    if !changed {
        return None;
    }
    let bytes = serde_json::to_vec(&body).ok()?;
    (bytes.len() <= CREATE_LIMIT).then(|| Bytes::from(bytes))
}

// Authenticate against exactly the header channel used on both requests.
// No truncation/sanitization of project names before hashing. Length framing
// avoids identity collisions; a per-listener salt keeps digests unlinkable.
fn identity(pool: &Pool, h: &HeaderMap, prefix: &str) -> Option<(Scope, Headers)> {
    const GOOGLE: &str = "x-goog-api-key";
    const BEARER: &str = "authorization";
    const BILLING: &str = "x-goog-user-project";
    const PROJECT: &str = "x-headroom-project";
    let auth = match (h.contains_key(GOOGLE), h.contains_key(BEARER)) {
        (true, false) => GOOGLE,
        (false, true) => BEARER,
        _ => return None,
    };
    for value in h.get_all("connection") {
        if value.to_str().ok()?.split(',').any(|part| {
            [auth, BILLING, PROJECT, "content-type"]
                .iter()
                .any(|k| part.trim().eq_ignore_ascii_case(k))
        }) {
            return None;
        }
    }
    let mut digest = Sha256::new();
    digest.update(pool.salt);
    let mut replay = vec![
        ("content-type".into(), "application/json".into()),
        ("accept-encoding".into(), "identity".into()),
    ];
    let mut field = |s: &str| {
        digest.update((s.len() as u64).to_be_bytes());
        digest.update(s.as_bytes());
    };
    field(prefix);
    for name in [auth, BILLING, PROJECT] {
        let mut all = h.get_all(name).iter();
        let Some(first) = all.next() else { continue };
        let v = first.to_str().ok()?;
        if all.next().is_some() || v.is_empty() || v.len() > 8192 || v.trim() != v {
            return None;
        }
        let token = if name == BEARER {
            let (scheme, token) = v.split_once(' ')?;
            if !scheme.eq_ignore_ascii_case("bearer") {
                return None;
            }
            token
        } else {
            v
        };
        if name != PROJECT {
            if token.is_empty()
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
            {
                return None;
            }
            replay.push((name.into(), v.into()));
        }
        field(name);
        field(v);
    }
    Some((digest.finalize().into(), replay))
}

impl Candidate {
    pub(super) fn lookup(self, body: &Bytes) -> Option<Transaction> {
        let (name, reader) = match &self.action {
            Action::Read(name, _) if body.is_empty() => (
                name,
                Some(self.pool.readers.clone().try_acquire_owned().ok()?),
            ),
            Action::Forget(name) => (name, None),
            _ => return None,
        };
        let submission = self
            .pool
            .by_name
            .lock()
            .ok()?
            .get(&(self.scope, name.clone()))?
            .clone();
        Some(Transaction {
            request: self,
            submission,
            _reader: reader,
        })
    }

    // Called inside the same spawn_blocking boundary as the default compressor.
    pub(super) fn submit(
        self,
        state: &ProxyState,
        original: &Bytes,
        value: &Value,
        model: &str,
    ) -> Option<Preparation> {
        if !matches!(self.action, Action::Create)
            || !model_matches(value, model)
            || !model_matches(&value["batch"], model)
        {
            return None;
        }
        let reserved = self.pool.reserve(original.len())?;
        let source = requests(value)?;
        if (self.pool.wire == WireProfile::Single && source.len() != 1)
            || source.keys().any(|k| k.len() > 256 || k.trim().is_empty())
            || source
                .values()
                .any(|v| !v.is_object() || !model_matches(v, model))
        {
            return None;
        }
        // Classify this submission, never the whole listener. A normal
        // model-history batch keeps its existing full-key replay contract.
        let enrolled = self.pool.wire == WireProfile::EnrolledArrays
            && self.pool.user_arrays
            && source.values().all(|r| Wire046::single_user(r));
        let mut sent = value.clone();
        let batch = sent.get_mut("batch")?;
        let field = if batch.get("input_config").is_some() {
            "input_config"
        } else {
            "inputConfig"
        };
        let rows = batch
            .get_mut(field)?
            .get_mut("requests")?
            .get_mut("requests")?
            .as_array_mut()?;
        let store = CompressionStore::open_memory().ok()?;
        let mut summary = CompressionSummary::default();
        for row in rows {
            let request = row.get_mut("request")?;
            if self.pool.wire == WireProfile::Extended && !Wire046::normalize(request)? {
                continue; // A short text row is not a retrieval target.
            }
            if let Some((new, local)) = prepare_row(state, request, model, &store, &self.pool) {
                *request = new;
                summary.ccr_hashes.extend(local.ccr_hashes);
                summary.strategies.extend(local.strategies);
            } else if self.pool.wire == WireProfile::Extended {
                // Never send a partly normalized or ambiguous submission.
                return None;
            }
        }
        if summary.ccr_hashes.is_empty() || !summary.markers_available(Some(&store)) {
            return None;
        }
        let counter = EstimatingTokenCounter::default();
        summary.tokens_before = counter.count_text(std::str::from_utf8(original).ok()?) as i64;
        let mut encode = |payload: &Value| {
            let bytes = serde_json::to_vec(payload).ok()?;
            summary.tokens_after = counter.count_text(std::str::from_utf8(&bytes).ok()?) as i64;
            (bytes.len() < original.len() && summary.tokens_saved() > 0).then_some(bytes)
        };
        let mut bytes = encode(&sent)?;
        if enrolled {
            // Every legacy size, token, store and shape gate already passed.
            // A shorter label must never make an additional row billable.
            Wire046::promote(value, &mut sent)?;
            bytes = encode(&sent)?;
        }
        let check_annotations = enrolled || self.pool.wire == WireProfile::Extended;
        let wire = if enrolled || self.pool.wire.explicit() {
            // The pre-existing shape, marker and savings gates must pass
            // before changing the sample. Re-bind the actual sent bytes.
            Wire046::capture(value, original, &bytes, check_annotations)?.resample(
                value,
                &mut sent,
                |view| {
                    let checked = encode(view)?;
                    Wire046::capture(value, original, &checked, check_annotations)?;
                    Some(())
                },
            )?;
            bytes = encode(&sent)?;
            Some(Box::new(Wire046::capture(
                value,
                original,
                &bytes,
                check_annotations,
            )?))
        } else {
            None
        };
        let sent = Bytes::from(bytes.into_boxed_slice());
        let submission = Arc::new(Submission {
            created: Instant::now(),
            model: model.into(),
            keys: source.keys().map(|k| k.to_string()).collect(),
            check_annotations,
            _slot: reserved._slot,
            phase: tokio::sync::Mutex::new(Phase::Pending {
                original: Bytes::copy_from_slice(original),
                sent: sent.clone(),
                wire,
                _bytes: reserved._bytes,
            }),
        });
        Some(Preparation {
            model: Some(model.into()),
            daily: false,
            replacement: Some((sent, summary)),
            batch: Some(Transaction {
                request: self,
                submission,
                _reader: None,
            }),
            ..Preparation::default()
        })
    }
}

// Only synthesize the native tool when every turn can be replayed faithfully.
// Client-owned retrieval tools, opaque turns and restrictions we cannot replay
// are not eligible. Preserve siblings (e.g. Google Search / code execution).
fn prepare_row(
    state: &ProxyState,
    original: &Value,
    model: &str,
    store: &CompressionStore,
    pool: &Pool,
) -> Option<(Value, CompressionSummary)> {
    if !original.as_object()?.keys().all(|k| {
        matches!(
            k.as_str(),
            "contents" | "tools" | "systemInstruction" | "model"
        )
    }) {
        return None;
    }
    for turn in original["contents"].as_array()? {
        if !turn
            .as_object()?
            .keys()
            .all(|k| matches!(k.as_str(), "role" | "parts"))
            || turn
                .get("role")
                .is_some_and(|r| r != "user" && r != "model")
            || contains_ccr_marker(&text(turn)?)
        {
            return None;
        }
    }
    if let Some(system) = original.get("systemInstruction") {
        if !system
            .as_object()?
            .keys()
            .all(|k| matches!(k.as_str(), "role" | "parts"))
            || contains_ccr_marker(&text(system)?)
        {
            return None;
        }
    }
    let mut request = original.clone();
    let mut local = CompressionSummary::default();
    if !pool.wire.explicit() {
        compact_history(
            state,
            &mut request,
            model,
            Operation::Batch,
            &mut local,
            Some(store),
        )?;
    }
    if local.ccr_hashes.is_empty() && pool.user_arrays {
        compact_user_array(state, &mut request, store, &mut local, pool.wire.explicit())?;
    }
    if local.ccr_hashes.is_empty() {
        return None;
    }
    let tools = request
        .as_object_mut()?
        .entry("tools")
        .or_insert_with(|| json!([]))
        .as_array_mut()?;
    let mut position = None;
    for (idx, tool) in tools.iter().enumerate() {
        let object = tool.as_object()?;
        if object.contains_key("function_declarations") {
            return None;
        }
        if let Some(declarations) = tool.get("functionDeclarations") {
            if position.replace(idx).is_some() {
                return None;
            }
            for decl in declarations.as_array()? {
                let name = decl.get("name")?.as_str()?;
                if name.is_empty() || name.eq_ignore_ascii_case(RETRIEVE) {
                    return None;
                }
            }
        }
    }
    let description = if pool.wire.explicit() {
        Wire046::TOOL_DESCRIPTION
    } else {
        "Retrieve the original content using a hash from a compression marker."
    };
    let definition = json!({
        "name":RETRIEVE,
        "description":description,
        "parameters":{"type":"object","properties":{"hash":{"type":"string","description":"Hash key from the compression marker"}},"required":["hash"]}
    });
    match position {
        Some(idx) => tools[idx]
            .get_mut("functionDeclarations")?
            .as_array_mut()?
            .push(definition),
        None => tools.push(json!({"functionDeclarations":[definition]})),
    }
    Some((request, local))
}

// The upstream native-tools fixture explicitly disables user-message
// protection for an entire JSON list of string records. Keep ordinary prompts
// and the default protected-user profile untouched. This additional opt-in
// never widens access to shared CCR storage or accepts a client-made marker.
fn compact_user_array(
    state: &ProxyState,
    request: &mut Value,
    store: &CompressionStore,
    summary: &mut CompressionSummary,
    wire_only: bool,
) -> Option<()> {
    use headroom_core::{
        ccr::{ccr_hash, scalar_sentinel},
        compaction::parses_faithfully,
        transforms::smart_crusher::{SmartCrusher, SmartCrusherConfig},
    };
    if state.config.lossless || state.config.frozen_message_count != 0 {
        return None;
    }
    let [turn] = request.get_mut("contents")?.as_array_mut()?.as_mut_slice() else {
        return None;
    };
    if turn.get("role").is_some_and(|role| role != "user") {
        return None;
    }
    let [part] = turn.get_mut("parts")?.as_array_mut()?.as_mut_slice() else {
        return None;
    };
    let Value::String(source) = part.get_mut("text")? else {
        return None;
    };
    if source.len() > 128 * 1024
        || source.len() < state.config.min_chars_for_block_compression
        || !source.trim_start().starts_with('[')
        || !parses_faithfully(source)
    {
        return None;
    }
    let items = serde_json::from_str::<Vec<Value>>(source).ok()?;
    if items.len() > 4096
        || !items
            .iter()
            .all(|item| item.as_str().is_some_and(|s| !contains_ccr_marker(s)))
    {
        return None;
    }
    let counter = EstimatingTokenCounter::default();
    let before = counter.count_text(source);
    if before < state.config.min_tokens_to_compress {
        return None;
    }
    let mut result = SmartCrusher::new(SmartCrusherConfig {
        max_items_after_crush: 12,
        ..Default::default()
    })
    .crush_array(&items, "", 1.0);
    if result.strategy != "lossy" {
        return None;
    }
    let reduced = result.compressed.as_array_mut()?;
    let dropped = items.len().checked_sub(reduced.len().checked_sub(1)?)?;
    let marker = reduced.last_mut()?;
    if dropped == 0 || *marker != scalar_sentinel(dropped, result.cache_key.as_deref()?, dropped) {
        return None;
    }
    // Never index storage or the summary under a short alias. The
    // two-switch enrollment must first qualify with the full marker.
    let hash = ccr_hash(source);
    if !wire_only {
        *marker = Value::String(scalar_sentinel(dropped, &hash, dropped));
    } else {
        let compact = serde_json::to_string(&items).ok()?;
        let alias = headroom_core::ccr::ccr_hash12(&compact);
        if result.cache_key.as_deref()? != alias
            || source.contains(&alias)
            || compact.contains(&alias)
        {
            return None;
        }
    }
    let wire = serde_json::to_string(reduced).ok()?;
    let after = counter.count_text(&wire);
    if wire.len() >= source.len()
        || after >= before
        || store
            .store_original(
                source,
                &wire,
                before as i64,
                after as i64,
                None,
                Some("smart_crusher"),
            )
            .ok()?
            != hash
    {
        return None;
    }
    *source = wire;
    summary.ccr_hashes.push(hash);
    summary.strategies.push("smart_crusher".into());
    Some(())
}

impl Transaction {
    pub(super) fn base(&self) -> &str {
        &self.request.pool.base
    }

    // Every new turn and every delivered answer still requires a live binding.
    fn active(&self, name: &str) -> bool {
        self.submission.created.elapsed() < TTL
            && self.request.pool.by_name.lock().is_ok_and(|map| {
                map.get(&(self.request.scope, name.into()))
                    .is_some_and(|v| Arc::ptr_eq(v, &self.submission))
            })
    }

    // Terminal states, cancellation and duplicate name invalidation must
    // never remove a newly bound submission for a reused name.
    fn claim(&self, name: &str) -> bool {
        self.claim_at(name, Instant::now())
    }

    fn claim_at(&self, name: &str, now: Instant) -> bool {
        let Ok(mut map) = self.request.pool.by_name.lock() else {
            return false;
        };
        let key = (self.request.scope, name.to_owned());
        if map
            .get(&key)
            .is_some_and(|v| Arc::ptr_eq(v, &self.submission))
        {
            map.remove(&key);
            return now.saturating_duration_since(self.submission.created) < TTL;
        }
        false
    }

    fn bind(&self, status: &Value) -> Option<()> {
        let batch = status.get("name")?.as_str()?;
        if !valid_batch(batch)
            || status.get("error").is_some()
            || status.get("done").is_some_and(|v| !v.is_boolean())
            || status.get("metadata").is_some_and(|m| !m.is_object())
            || status["metadata"]
                .get("state")
                .is_some_and(|v| !v.is_string())
            || !model_matches(status, &self.submission.model)
            || !model_matches(&status["metadata"], &self.submission.model)
            || matches!(
                status["metadata"]["state"].as_str(),
                Some("FAILED" | "CANCELLED" | "EXPIRED")
            )
        {
            return None;
        }
        let mut map = self.request.pool.by_name.lock().ok()?;
        match map.entry((self.request.scope, batch.into())) {
            Entry::Vacant(entry) => {
                entry.insert(self.submission.clone());
            }
            // An upstream name collision must not silently rebind an old batch.
            Entry::Occupied(entry) => {
                entry.remove();
            }
        }
        Some(())
    }

    fn ready(&self, status: &Value, name: &str) -> bool {
        let sub = &self.submission;
        if status["name"] != name
            || !model_matches(status, &sub.model)
            || !model_matches(&status["metadata"], &sub.model)
        {
            return false;
        }
        if matches!(
            status["metadata"]["state"].as_str(),
            Some("FAILED" | "CANCELLED" | "EXPIRED")
        ) {
            self.claim(name);
            return false;
        }
        if status["metadata"]["state"] != "SUCCEEDED"
            || status.get("done").is_some_and(|v| v != true)
            || status.get("error").is_some()
            || status["response"].get("error").is_some()
            || !model_matches(&status["response"], &sub.model)
        {
            return false;
        }
        let Some(rows) = status["response"]["responses"].as_array() else {
            return false;
        };
        if rows.len() != sub.keys.len() {
            return false;
        }
        // Verify the complete binding before spending quota on the first row.
        let mut observed = HashSet::new();
        let mut needs_review = false;
        for row in rows {
            // Providers may omit or echo optional annotations. Reject an
            // unsupported map before a new call *or* a cached substitution.
            if !key(row).is_some_and(|k| sub.keys.contains(k) && observed.insert(k))
                || (sub.check_annotations && !Wire046::valid_annotations(&row["metadata"]))
                || ![row, &row["metadata"], &row["response"]]
                    .iter()
                    .all(|v| model_matches(v, &sub.model))
            {
                return false;
            }
            match (row.get("response"), row.get("error")) {
                (Some(response), None)
                    if response.is_object() && response.get("error").is_none() =>
                {
                    needs_review |= !text_answer(response, &sub.model);
                }
                (None, Some(error)) if error.is_object() => (),
                _ => return false,
            }
        }
        if !needs_review {
            // Terminal text and error rows need no retrieval: release memory now.
            self.claim(name);
        }
        needs_review
    }

    // Check the *original* provider headers: downstream sanitization can
    // coalesce duplicate fields and drop Connection-nominated headers.
    pub(super) fn accepts(&self, response: &reqwest::Response) -> bool {
        matches!(self.request.action, Action::Forget(_))
            || (json_ok(response.status(), response.headers())
                && response
                    .content_length()
                    .is_none_or(|n| n <= RESULT_LIMIT as u64))
    }

    pub(super) async fn finish(&self, state: &SharedState, mut out: Response) -> Response {
        if let Action::Forget(name) = &self.request.action {
            if out.status().is_success() {
                self.claim(name);
            }
            return out;
        }
        // Bound parsed poll bodies as well as outbound continuations. Other
        // admitted readers wait on their original provider response streams;
        // a DELETE/cancel never waits behind a running continuation.
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        let _inspection = if matches!(self.request.action, Action::Read(..)) {
            let Ok(Ok(permit)) =
                tokio::time::timeout_at(deadline, self.request.pool.inspections.acquire()).await
            else {
                return out;
            };
            Some(permit)
        } else {
            None
        };
        let Some(raw) = buffer(&mut out).await else {
            return out;
        };
        let Some(status) = parse_provider_body(&raw) else {
            return out;
        };
        match &self.request.action {
            Action::Create => {
                self.bind(&status);
            }
            Action::Read(name, headers) => {
                if !self.ready(&status, name) {
                    return out;
                }
                if let Some(answer) = self
                    .continue_poll(state, name, headers, &status, &raw, deadline)
                    .await
                {
                    *out.body_mut() = Body::from(answer);
                    for field in [
                        "content-length",
                        "etag",
                        "last-modified",
                        "expires",
                        "age",
                        "accept-ranges",
                    ] {
                        out.headers_mut().remove(field);
                    }
                    out.headers_mut().insert(
                        "cache-control",
                        HeaderValue::from_static("private, no-store"),
                    );
                }
            }
            Action::Forget(_) => unreachable!(),
        }
        out
    }

    async fn continue_poll(
        &self,
        state: &SharedState,
        name: &str,
        headers: &Headers,
        status: &Value,
        raw: &[u8],
        deadline: tokio::time::Instant,
    ) -> Option<Vec<u8>> {
        use tokio::time::{timeout_at, Instant as Clock};

        let pool = &self.request.pool;
        let sub = &self.submission;
        let mut phase = timeout_at(deadline, sub.phase.lock()).await.ok()?;
        if !self.active(name) {
            return None;
        }
        match &*phase {
            Phase::Spent => return None,
            Phase::Cached { done, .. } => {
                let answer = done.render(status, raw)?;
                if !self.active(name) {
                    return None;
                }
                state
                    .metrics
                    .inc("headroom_gemini_batch_cache_hits_total", &[]);
                return Some(answer);
            }
            Phase::Pending { .. } => (),
        }
        let Phase::Pending {
            original,
            sent,
            wire,
            _bytes,
        } = std::mem::replace(&mut *phase, Phase::Spent)
        else {
            return None;
        };
        let mut attempted = false;
        let done = resolve(
            &sub.model,
            name,
            (&original, &sent),
            status,
            pool.max_rounds,
            wire.as_deref(),
            |path, body| {
                attempted = true;
                async move {
                    if Clock::now() >= deadline || !self.active(name) {
                        return None;
                    }
                    timeout_at(deadline, self.generate(state, headers, path, body))
                        .await
                        .ok()?
                }
            },
        )
        .await;
        if !attempted {
            // A malformed, unrelated or mixed tool result did not authorize
            // even one turn. A later valid GET may still complete this batch.
            *phase = Phase::Pending {
                original,
                sent,
                wire,
                _bytes,
            };
            return None;
        }
        drop((original, sent, _bytes));
        let Some(done) = done else {
            self.claim(name);
            return None;
        };
        let answer = done.render(status, raw)?;
        if !self.active(name) {
            return None;
        }
        // Admission may fail under memory pressure; still return this reply,
        // but never release an attempted row back to Pending.
        let size = done.bytes();
        if let Some(bytes) = pool
            .make_room(size, false)
            .and_then(|()| pool.bytes.clone().try_acquire_many_owned(size as u32).ok())
        {
            *phase = Phase::Cached {
                done,
                _bytes: bytes,
            };
        } else {
            self.claim(name);
        }
        state
            .metrics
            .inc("headroom_gemini_batches_continued_total", &[]);
        Some(answer)
    }

    async fn generate(
        &self,
        state: &SharedState,
        headers: &Headers,
        path: String,
        body: Vec<u8>,
    ) -> Option<Vec<u8>> {
        if quota(state, Operation::Generate, body.len()).is_some() {
            return None;
        }
        let route = super::route(&Method::POST, &path)?;
        let path = upstream_path(route, &path, self.base());
        state
            .metrics
            .inc("headroom_gemini_continuation_attempts_total", &[]);
        let mut reply = state
            .upstream
            .forward_once(
                Method::POST,
                self.base(),
                &path,
                headers,
                Bytes::from(body),
                ForwardOptions::default(),
            )
            .await
            .ok()?;
        if !json_ok(reply.status(), reply.headers()) {
            return None;
        }
        let mut answer = Vec::new();
        while let Some(chunk) = reply.chunk().await.ok()? {
            if chunk.len() > RESULT_LIMIT - answer.len() {
                return None;
            }
            answer.extend_from_slice(&chunk);
        }
        Some(answer)
    }
}

fn json_ok(status: StatusCode, headers: &HeaderMap) -> bool {
    status == StatusCode::OK
        && headers.get_all("content-type").iter().count() == 1
        && can_parse(headers)
        && !super::super::immutable_body(headers)
        && !["content-range", "repr-digest", "x-goog-hash"]
            .iter()
            .any(|name| headers.contains_key(*name))
}

// Even a chunked, oversized or truncated upstream response retains every
// original byte (and its transport error) on fallback.
async fn buffer(out: &mut Response) -> Option<Bytes> {
    let body = std::mem::take(out.body_mut());
    let mut chunks = body.into_data_stream();
    let mut bytes = bytes::BytesMut::new();
    while let Some(item) = chunks.next().await {
        match item {
            Ok(chunk) if chunk.len() <= RESULT_LIMIT - bytes.len() => {
                bytes.extend_from_slice(&chunk)
            }
            other => {
                let prefix = stream::iter([Ok(bytes.freeze()), other]);
                *out.body_mut() = Body::from_stream(prefix.chain(chunks));
                return None;
            }
        }
    }
    let bytes = bytes.freeze();
    *out.body_mut() = Body::from(bytes.clone());
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_cover_inflight_bytes_slots_and_release_on_failure() {
        let pool = Pool::new(String::new(), [0; 32]);
        assert!(pool.reserve(CREATE_LIMIT + 1).is_none());
        let jobs: Vec<_> = (0..POOL_BYTES / (2 * CREATE_LIMIT))
            .map(|_| pool.reserve(CREATE_LIMIT).unwrap())
            .collect();
        assert!(pool.reserve(1).is_none());
        drop(jobs);
        let jobs: Vec<_> = (0..MAX_CONTEXTS)
            .map(|_| pool.reserve(1).unwrap())
            .collect();
        assert!(pool.reserve(1).is_none());
        drop(jobs);
        assert_eq!(pool.slots.available_permits(), MAX_CONTEXTS);
        assert_eq!(pool.bytes.available_permits(), POOL_BYTES);
    }

    #[test]
    fn pressure_evicts_idle_spent_entries_but_not_pending_or_active_work() {
        let pool = Pool::new(String::new(), [1; 32]);
        let mut active = None;
        for i in 0..MAX_CONTEXTS {
            let reserved = pool.reserve(1).unwrap();
            let phase = if i == 0 {
                Phase::Spent
            } else {
                Phase::Pending {
                    original: Bytes::new(),
                    sent: Bytes::new(),
                    wire: None,
                    _bytes: reserved._bytes,
                }
            };
            let job = Arc::new(Submission {
                created: Instant::now(),
                model: "gemini-test".into(),
                keys: HashSet::new(),
                check_annotations: false,
                _slot: reserved._slot,
                phase: tokio::sync::Mutex::new(phase),
            });
            if i == 0 {
                active = Some(job.clone());
            }
            pool.by_name
                .lock()
                .unwrap()
                .insert(([1; 32], i.to_string()), job);
        }
        assert!(pool.reserve(1).is_none());
        drop(active);
        let _new = pool.reserve(1).unwrap();
        let map = pool.by_name.lock().unwrap();
        assert_eq!(map.len(), MAX_CONTEXTS - 1);
        assert!(!map.contains_key(&([1; 32], "0".to_owned())));
    }

    #[test]
    fn expired_claim_never_authorizes_a_callback() {
        let pool = Arc::new(Pool::new(String::new(), [1; 32]));
        let submission = Arc::new(Submission {
            created: Instant::now(),
            model: "gemini-test".into(),
            keys: HashSet::new(),
            check_annotations: false,
            _slot: pool.reserve(1).unwrap()._slot,
            phase: tokio::sync::Mutex::new(Phase::Spent),
        });
        let name = "batches/id";
        let scope = [2; 32];
        pool.by_name
            .lock()
            .unwrap()
            .insert((scope, name.into()), submission.clone());
        let task = Transaction {
            request: Candidate {
                pool: pool.clone(),
                scope,
                action: Action::Read(name.into(), Vec::new()),
            },
            submission,
            _reader: None,
        };
        assert!(!task.claim_at(name, task.submission.created + TTL));
        assert!(pool.by_name.lock().unwrap().is_empty());
        assert_eq!(pool.slots.available_permits(), MAX_CONTEXTS - 1);
        drop(task);
        assert_eq!(pool.slots.available_permits(), MAX_CONTEXTS);
    }

    #[test]
    fn identity_binds_unsanitized_prefix_project_billing_and_channel() {
        let pool = Pool::new(String::new(), [1; 32]);
        let mut headers = HeaderMap::new();
        headers.insert("x-goog-api-key", HeaderValue::from_static("example-only"));
        headers.insert("x-goog-user-project", HeaderValue::from_static("a"));
        let project = "p".repeat(128);
        headers.insert(
            "x-headroom-project",
            HeaderValue::from_str(&project).unwrap(),
        );
        let principal = identity(&pool, &headers, "/p/example").unwrap().0;
        assert_ne!(principal, identity(&pool, &headers, "/p/other").unwrap().0);
        let mut changed = headers.clone();
        changed.insert(
            "x-headroom-project",
            HeaderValue::from_str(&format!("{project}b")).unwrap(),
        );
        assert_ne!(
            principal,
            identity(&pool, &changed, "/p/example").unwrap().0
        );
        changed = headers.clone();
        changed.insert("x-goog-user-project", HeaderValue::from_static("b"));
        assert_ne!(
            principal,
            identity(&pool, &changed, "/p/example").unwrap().0
        );
        changed = headers;
        changed.remove("x-goog-api-key");
        changed.insert(
            "authorization",
            HeaderValue::from_static("Bearer example-only"),
        );
        assert_ne!(
            principal,
            identity(&pool, &changed, "/p/example").unwrap().0
        );
    }
}
