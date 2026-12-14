// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Bounded adaptation of v0.46.0 (af9f752) proxy.rs, compression/mod.rs,
// cache_stabilization/{openai_cache_key,beta_sticky}.rs and core auth_mode.rs.
// The off interceptor does not run a compressor. It still has a body admission
// policy, Anthropic CLI model normalization and OpenAI cache metadata.

#[path = "fixed_cache_control.rs"]
mod fixed_cache_control;
#[path = "fixed_tables.rs"]
mod fixed_tables;
pub(super) use fixed_tables::table as reversible_table;
#[path = "fixed_tool_text.rs"]
pub(super) mod fixed_tool_text;

use super::{HeaderMap, Method};
use axum::body::Bytes;
use axum::http::HeaderValue;
use fixed_cache_control::EmptyDecision;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// No interceptor unless explicitly supplied to run_with_interceptor.
#[derive(Debug, Copy, Clone)]
pub enum Interceptor {
    /// Buffer selected JSON POSTs, apply metadata only. No live-zone dispatch.
    Off {
        max_body_bytes: Option<usize>,
        beta_header_sticky: bool,
    },
}

#[derive(Clone)]
pub(super) struct Policy {
    pub(super) max: usize,
    ceiling: usize,
    local_tables: bool,
    frozen: Option<fixed_cache_control::Frozen>,
    empty: Option<EmptyDecision>,
    sessions: Option<Arc<Mutex<VecDeque<Session>>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lane {
    Anthropic,
    Chat,
    Responses,
}

impl Policy {
    pub(super) fn new(config: Interceptor, ceiling: usize, level: &str) -> std::io::Result<Self> {
        let Interceptor::Off {
            max_body_bytes,
            beta_header_sticky,
        } = config;
        let max = max_body_bytes.unwrap_or(ceiling).min(ceiling);
        if max == 0 {
            return Err(super::invalid("compression body limit must be positive"));
        }
        Ok(Self {
            max,
            ceiling,
            local_tables: false,
            frozen: None,
            empty: EmptyDecision::Off.selected(level),
            sessions: beta_header_sticky.then(Default::default),
        })
    }

    pub(super) fn tables_enabled(&self) -> bool {
        self.local_tables
    }

    pub(super) fn configure_local(&mut self, tables: bool, auto_frozen: bool, level: &str) {
        self.local_tables = tables;
        self.empty = if tables {
            EmptyDecision::Tables
        } else {
            EmptyDecision::Archived
        }
        .selected(level);
        self.frozen = Some(fixed_cache_control::Frozen::new(auto_frozen, level));
    }

    pub(super) fn select(method: &Method, path: &str, headers: &HeaderMap) -> Option<Lane> {
        if method != Method::POST
            || !headers.get_all("content-type").iter().any(|v| {
                v.to_str()
                    .ok()
                    .and_then(|s| s.split(';').next())
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
            })
        {
            return None;
        }
        match path {
            "/v1/messages" => Some(Lane::Anthropic),
            "/v1/chat/completions" => Some(Lane::Chat),
            "/v1/responses" => Some(Lane::Responses),
            _ => None,
        }
    }

    /// Never persist raw account/session identifiers. The policy is scoped to
    /// this one fixed listener; no fallback to IP, UA or guessed conversation.
    fn merge(&self, lane: Lane, incoming: &HeaderMap, outgoing: &mut HeaderMap) {
        let Some(sessions) = &self.sessions else {
            return;
        };
        let Some(id) = one(incoming, "x-headroom-session-id")
            .filter(|v| !v.trim().is_empty() && v.len() <= 256)
        else {
            return;
        };
        let Some((kind, credential)) =
            ["authorization", "x-api-key"].into_iter().find_map(|name| {
                one(outgoing, name)
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| (name, v))
            })
        else {
            return;
        };
        let header = if lane == Lane::Anthropic {
            "anthropic-beta"
        } else {
            "openai-beta"
        };
        // A Connection nomination suppresses the field even on a prior cache hit.
        for value in incoming.get_all("connection") {
            let Ok(value) = value.to_str() else { return };
            if value
                .split(',')
                .any(|name| name.trim().eq_ignore_ascii_case(header))
            {
                return;
            }
        }
        let mut identity = Sha256::new()
            .chain_update(header)
            .chain_update([0])
            .chain_update(kind)
            .chain_update([0])
            .chain_update(credential)
            .chain_update([0])
            .chain_update(id);
        for name in [
            "openai-project",
            "openai-organization",
            "anthropic-organization",
        ] {
            if incoming.contains_key(name) {
                let Some(scope) = one(outgoing, name) else {
                    return;
                };
                identity.update([0]);
                identity.update(name);
                identity.update([0]);
                identity.update(scope);
            }
        }
        let key: [u8; 32] = identity.finalize().into();
        let mut current = String::new();
        for part in outgoing.get_all(header) {
            let Ok(part) = part.to_str() else { return };
            if current.len() + part.len() + 1 > MAX_BETAS {
                return;
            }
            if !current.is_empty() {
                current.push(',');
            }
            current.push_str(part);
        }
        let Ok(mut cache) = sessions.lock() else {
            return;
        };
        let pos = cache.iter().position(|entry| entry.key == key);
        let mut union = pos.map(|i| cache[i].union.clone()).unwrap_or_default();
        for token in current.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if token.len() > 128
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._=/+:".contains(&b))
            {
                return;
            }
            if union
                .split(',')
                .any(|previous| previous.eq_ignore_ascii_case(token))
            {
                continue;
            }
            if union.len() + token.len() + 1 > MAX_BETAS {
                return;
            }
            if !union.is_empty() {
                union.push(',');
            }
            union.push_str(token);
        }
        if union.is_empty() {
            return;
        }
        if union != current {
            let Ok(value) = HeaderValue::from_str(&union) else {
                return;
            };
            outgoing.insert(header, value);
        }
        if let Some(index) = pos {
            cache.remove(index);
        }
        if cache.len() == MAX_SESSIONS {
            cache.pop_front();
        }
        cache.push_back(Session { key, union });
    }

    /// Returns the wire, admitted model, and whether the final slot is outside
    /// the frozen prefix. Unknown, skipped or protected bodies are never live.
    pub(super) fn apply(
        &self,
        lane: Lane,
        incoming: &HeaderMap,
        outgoing: &mut HeaderMap,
        original: Bytes,
        mode: headroom_core::auth_mode::AuthMode,
    ) -> (
        Bytes,
        Option<super::fixed_observability::RequestModel>,
        bool,
    ) {
        // Admission above and parsing are deliberately different limits.
        // Don't multiply the global ceiling by the cost of constructing a
        // JSON tree for every concurrent upload, or break integrity schemes.
        if original.len() > MAX_METADATA
            || one(incoming, "content-type").is_none()
            || incoming.get_all("x-headroom-bypass").iter().count() > 1
            || super::super::immutable_body(incoming)
            || super::super::bypass(incoming)
            || incoming.keys().any(|h| {
                h.as_str().starts_with("x-amz-")
                    || matches!(
                        h.as_str(),
                        "x-goog-api-key"
                            | "x-goog-credential"
                            | "x-goog-signature"
                            | "x-signature"
                            | "x-api-signature"
                            | "cookie"
                            | "trailer"
                    )
            })
        {
            return (original, None, false);
        }
        let Some(payg) = payg(incoming, mode) else {
            return (original, None, false);
        };
        let Some(mut body) = super::super::parse_provider_body(&original).filter(Value::is_object)
        else {
            return (original, None, false);
        };
        let live_tail =
            lane != Lane::Anthropic || !self.frozen.is_some_and(|gate| gate.freezes_tail(&body));
        if lane == Lane::Anthropic {
            if let Some(decision) = self.empty {
                decision.report(&body, original.len());
            }
        }
        let changed = match lane {
            Lane::Anthropic => {
                if let Some(Value::String(model)) = body.get_mut("model") {
                    let n = model.trim_end_matches("[1m]").len();
                    let changed = n != model.len();
                    model.truncate(n);
                    changed
                } else {
                    false
                }
            }
            Lane::Chat | Lane::Responses => {
                if payg
                    && body
                        .get("prompt_cache_key")
                        .is_none_or(|key| key.is_null() || key.as_str() == Some(""))
                {
                    body["prompt_cache_key"] = Value::String(cache_key(lane, &body));
                    true
                } else {
                    false
                }
            }
        };
        let local_table = live_tail && self.local_tables && original.len() <= 196_608;
        let transformed = local_table && fixed_tables::apply(lane, &mut body);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .map(super::fixed_observability::RequestModel::new);
        let bytes = if changed || transformed {
            match serde_json::to_vec(&body) {
                Ok(wire) if wire.len() <= self.ceiling => Bytes::from(wire),
                _ => return (original, None, false),
            }
        } else if local_table && lane == Lane::Anthropic {
            fixed_tables::paired_table(&original, &body)
                .filter(|wire| wire.len() <= self.ceiling)
                .map(Bytes::from)
                .unwrap_or(original)
        } else {
            original
        };
        self.merge(lane, incoming, outgoing);
        (bytes, model, live_tail)
    }
}

// Signed query schemes must see the original bytes. Decode parameter
// names only, and never log keys, signatures or query values.
pub(super) fn protected_query(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        query.split(['&', ';']).any(|pair| {
            let name = pair.split('=').next().unwrap_or_default();
            let Ok(name) = percent_encoding::percent_decode_str(name).decode_utf8() else {
                return true;
            };
            let name = name.to_ascii_lowercase();
            name.starts_with("x-amz-")
                || name.starts_with("x-goog-")
                || name.contains("signature")
                || name.contains("token")
                || matches!(
                    name.as_str(),
                    "key" | "api_key" | "api-key" | "sig" | "authorization"
                )
        })
    })
}

const MAX_METADATA: usize = 2 * 1024 * 1024;
const MAX_BETAS: usize = 2048;
const MAX_SESSIONS: usize = 1000;

struct Session {
    key: [u8; 32],
    union: String,
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut entries = headers.get_all(name).iter();
    let value = entries.next()?.to_str().ok()?;
    entries.next().is_none().then_some(value)
}

/// Some(false) for recognized non-PAYG clients; None rejects all metadata
/// edits for ambiguous, opaque or signed authorization. Never log a value.
fn payg(headers: &HeaderMap, mode: headroom_core::auth_mode::AuthMode) -> Option<bool> {
    if headers.contains_key("x-api-key") && headers.contains_key("authorization") {
        return None;
    }
    if headers.contains_key("user-agent") {
        one(headers, "user-agent")?;
    }
    if headers.contains_key("authorization") {
        let auth = one(headers, "authorization")?;
        let (scheme, token) = auth.split_once(' ')?;
        let token = token.trim_start();
        if !scheme.eq_ignore_ascii_case("Bearer")
            || token.is_empty()
            || token.bytes().any(|b| b.is_ascii_whitespace())
        {
            return None;
        }
        if token.starts_with("sk-ant-oat") || token.split('.').count() >= 3 {
            return Some(false);
        }
        if !token.starts_with("sk-") {
            return None;
        }
    } else if headers.contains_key("x-api-key") {
        one(headers, "x-api-key").filter(|v| !v.trim().is_empty())?;
    }
    // The v0.46 prompt-key gate uses the raw classification, *not*
    // the compression-policy override. Unknown credentials stay opaque.
    Some(mode == headroom_core::auth_mode::AuthMode::Payg)
}

fn cache_key(lane: Lane, body: &Value) -> String {
    fn system(items: &Value) -> Option<&Value> {
        items
            .as_array()?
            .iter()
            .find(|m| m["role"] == "system")
            .map(|m| &m["content"])
    }
    fn fingerprint(value: &Value) -> String {
        let encoded = serde_json::to_vec(value).expect("a parsed JSON value serializes");
        format!("{:x}", Sha256::digest(encoded))
    }
    let prefix = match lane {
        Lane::Responses => body.get("instructions").or_else(|| system(&body["input"])),
        _ => None,
    }
    .or_else(|| system(&body["messages"]))
    .unwrap_or(&Value::Null);
    let model = body["model"].as_str().unwrap_or_default();
    let digest = Sha256::new()
        .chain_update(model.as_bytes())
        .chain_update([0])
        .chain_update(fingerprint(prefix))
        .chain_update([0])
        .chain_update(fingerprint(&body["tools"]))
        .finalize();
    format!("{digest:x}")[..32].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(sticky: bool) -> Policy {
        Policy::new(
            Interceptor::Off {
                max_body_bytes: None,
                beta_header_sticky: sticky,
            },
            4096,
            "off",
        )
        .unwrap()
    }
    fn sample() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            "content-type",
            HeaderValue::from_static("Application/Json; charset=UTF-8"),
        );
        h.insert("authorization", HeaderValue::from_static("Bearer sk-test"));
        h.insert("x-headroom-session-id", HeaderValue::from_static("one"));
        h
    }
    fn apply(p: &Policy, lane: Lane, h: &HeaderMap, body: &[u8]) -> (Bytes, HeaderMap) {
        let mut out = super::super::filtered(h);
        let (wire, _, _) = p.apply(
            lane,
            h,
            &mut out,
            Bytes::copy_from_slice(body),
            headroom_core::auth_mode::classify(h),
        );
        (wire, out)
    }
    #[test]
    fn selects_exact_post_json_shapes_without_increasing_global_cap() {
        let h = sample();
        for name in ["/v1/messages", "/v1/chat/completions", "/v1/responses"] {
            assert!(Policy::select(&Method::POST, name, &h).is_some());
            assert!(Policy::select(&Method::GET, name, &h).is_none());
            assert!(Policy::select(&Method::POST, &format!("{name}/"), &h).is_none());
        }
        assert!(Policy::select(&Method::POST, "/v1/messages/count_tokens", &h).is_none());
        let mut h = h;
        h.insert(
            "content-type",
            HeaderValue::from_static("application/jsonx"),
        );
        assert!(Policy::select(&Method::POST, "/v1/messages", &h).is_none());
        for (max, expected) in [(None, 100), (Some(150), 100), (Some(50), 50)] {
            let c = Interceptor::Off {
                max_body_bytes: max,
                beta_header_sticky: false,
            };
            assert_eq!(Policy::new(c, 100, "off").unwrap().max, expected);
        }
        let c = Interceptor::Off {
            max_body_bytes: Some(0),
            beta_header_sticky: false,
        };
        assert!(Policy::new(c, 100, "off").is_err());
    }

    #[test]
    fn off_mode_uses_only_the_canonical_system_and_tools_for_cache_keys() {
        let p = policy(true);
        let h = sample();
        let raw=br#"{ "model":"m[1m]", "messages":[{"role":"system","content":{"b":1,"a":2}}],"input":"x","stream":true}"#;
        let (body, _) = apply(&p, Lane::Chat, &h, raw);
        let mut parsed: Value = serde_json::from_slice(&body).unwrap();
        let key = "179e2f506ab912ca3925acdd4fa6f3e9";
        assert_eq!(parsed["prompt_cache_key"], key);
        assert_eq!(parsed["model"], "m[1m]");
        assert_eq!(apply(&p, Lane::Chat, &h, &body).0, body);
        assert_eq!(
            serde_json::from_slice::<Value>(&apply(&p, Lane::Anthropic, &h, raw).0).unwrap()
                ["model"],
            "m"
        );
        parsed["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"turn two"}));
        assert_eq!(cache_key(Lane::Chat, &parsed), key);
        parsed["instructions"] = json!("other");
        assert_ne!(cache_key(Lane::Responses, &parsed), key);
        parsed["tools"] = json!([{"name":"test"}]);
        assert_ne!(cache_key(Lane::Chat, &parsed), key);
        for value in [
            br#"{ "n":3,"prompt_cache_key":"client"}"#.as_slice(),
            br#"{ "prompt_cache_key": {"unsupported":"shape"} }"#,
            br#"{ "model":"a", "\u006dodel":"b" }"#,
            b"broken",
            b"[]",
        ] {
            assert_eq!(&apply(&p, Lane::Chat, &h, value).0[..], value);
        }
    }

    fn paired_table_fixture() -> Value {
        let rows: Vec<Value> = (0..10)
            .map(|i| json!({"id":i,"kind":"row","value":format!("repeat-{}", i % 5),"status":"ok"}))
            .collect();
        json!({"model":"claude-3-5-sonnet-20241022","max_tokens":128,"messages":[
            {"role":"user","content":"first prompt"},
            {"role":"assistant","content":"previous answer"},
            {"role":"user","content":"show rows"},
            {"role":"assistant","content":[
                {"type":"tool_use","name":"get_rows","id":"t1","input":{"key":"value"}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"t1","content":serde_json::to_string(&rows).unwrap()}
            ]}
        ]})
    }

    #[test]
    fn local_tables_change_only_the_unmarked_paired_result_string() {
        let body = paired_table_fixture();
        let text = body["messages"][4]["content"][0]["content"].as_str().unwrap();
        let encoded = serde_json::to_string(text).unwrap();
        let compact = serde_json::to_string(&fixed_tables::table(text).unwrap()).unwrap();
        let raw = serde_json::to_string_pretty(&body)
            .unwrap()
            .replace("first prompt", r"first\u0020prompt")
            .replace(r#""value""#, r#""valu\u0065""#)
            .replace('\n', "\r\n");
        let expected = raw.replacen(&encoded, &compact, 1);
        assert!(expected.len() < raw.len());
        let h = sample();
        let mut p = policy(false);
        assert_eq!(
            apply(&p, Lane::Anthropic, &h, raw.as_bytes()).0.as_ref(),
            raw.as_bytes()
        );
        for auto_frozen in [true, false] {
            p.configure_local(true, auto_frozen, "off");
            let wire = apply(&p, Lane::Anthropic, &h, raw.as_bytes()).0;
            assert_eq!(wire.as_ref(), expected.as_bytes());
            assert_eq!(apply(&p, Lane::Anthropic, &h, &wire).0, wire);
            p.configure_local(false, auto_frozen, "off");
            assert_eq!(
                apply(&p, Lane::Anthropic, &h, raw.as_bytes()).0.as_ref(),
                raw.as_bytes()
            );
        }
    }

    #[test]
    fn paired_tables_decline_protected_ambiguous_and_unmatched_turns() {
        let base = paired_table_fixture();
        let h = sample();
        let mut p = policy(false);
        for auto_frozen in [true, false] {
            p.configure_local(true, auto_frozen, "off");
            let unchanged = |wire: &str| {
                assert_eq!(
                    apply(&p, Lane::Anthropic, &h, wire.as_bytes()).0.as_ref(),
                    wire.as_bytes()
                );
            };
            for (path, value) in [
                ("/messages/0/role", json!("assistant")),
                ("/messages/0/content", json!([{"type":"text","text":"prefix","cache_control":{}}])),
                ("/messages/3/content/0/name", json!("local_HEADROOM_RETRIEVE")),
                ("/messages/3/content/0/id", json!("other")),
                ("/messages/3/content/0/input", json!(null)),
                ("/messages/4/content/0/tool_use_id", json!("")),
                ("/messages/4/content/0/content", json!("short")),
                ("/messages/0/content", base["messages"][4]["content"][0]["content"].clone()),
            ] {
                let mut body = base.clone();
                *body.pointer_mut(path).unwrap() = value;
                unchanged(&body.to_string());
            }
            for path in ["", "/messages/0", "/messages/3/content/0", "/messages/4/content/0"] {
                let mut body = base.clone();
                body.pointer_mut(path).unwrap()["cache_control"] = Value::Null;
                unchanged(&body.to_string());
            }
            for i in [3, 4] {
                let mut body = base.clone();
                let blocks = body["messages"][i]["content"].as_array_mut().unwrap();
                blocks.push(blocks[0].clone());
                unchanged(&body.to_string());
            }
            let raw = base.to_string();
            unchanged(&raw.replace("get_rows", "get_rows\",\"name\":\"get_rows"));
            unchanged(&raw.replace("repeat-", r"r\u0065peat-"));
            let other = &base["messages"][4]["content"][0]["content"];
            let shadow = raw
                .replace("repeat-", r"r\u0065peat-")
                .replace(r#""first prompt""#, &other.to_string());
            unchanged(&shadow);
            for key in ["content-digest", "x-headroom-bypass"] {
                let mut protected = h.clone();
                protected.insert(key, HeaderValue::from_static("true"));
                let wire = apply(&p, Lane::Anthropic, &protected, raw.as_bytes()).0;
                assert_eq!(wire.as_ref(), raw.as_bytes());
            }
        }
    }

    #[test]
    fn signed_bypassed_ambiguous_and_compressed_bodies_stay_exact() {
        let p = policy(true);
        let raw = br#"{ "model":"m[1m]", "messages":[] }"#;
        for (name, v) in [
            ("content-encoding", "gzip"),
            ("signature", "sig"),
            ("content-digest", "unchanged"),
            ("x-amz-content-sha256", "sig"),
            ("x-headroom-bypass", "true"),
            ("x-api-key", "other"),
            ("content-type", "application/json"),
            ("user-agent", "second"),
            ("authorization", "Bearer sk-ambiguous"),
        ] {
            let mut h = sample();
            if name == "user-agent" {
                h.insert(name, HeaderValue::from_static("first"));
            }
            h.append(name, HeaderValue::from_static(v));
            for lane in [Lane::Anthropic, Lane::Responses, Lane::Chat] {
                assert_eq!(&apply(&p, lane, &h, raw).0[..], raw, "{name}");
            }
        }
        for v in [
            "Bearer sk-ant-oat-example",
            "Bearer a.b.c",
            "Basic mock",
            "AWS4-HMAC-SHA256 fixture",
            "Bearer opaque",
        ] {
            let mut h = sample();
            h.insert("authorization", HeaderValue::from_static(v));
            assert_eq!(&apply(&p, Lane::Chat, &h, raw).0[..], raw);
        }
        let mut h = sample();
        h.insert("user-agent", HeaderValue::from_static("demo Cursor/1"));
        assert_eq!(&apply(&p, Lane::Responses, &h, raw).0[..], raw);
        let too_large = Bytes::from(format!("{{}}{}", " ".repeat(MAX_METADATA)));
        assert_eq!(
            apply(&p, Lane::Responses, &sample(), &too_large).0,
            too_large
        );
    }

    #[test]
    fn beta_union_scopes_credentials_tenant_provider_and_explicit_session() {
        let p = policy(true);
        let mut h = sample();
        h.append("openai-beta", HeaderValue::from_static("A, beta"));
        h.append("openai-beta", HeaderValue::from_static("a,Next=V2"));
        let header =
            |h: &HeaderMap, lane: Lane| apply(&p, lane, h, b"{}").1.get("openai-beta").cloned();
        let want = Some(HeaderValue::from_static("A,beta,Next=V2"));
        assert_eq!(header(&h, Lane::Chat), want);
        h.remove("openai-beta");
        assert_eq!(header(&h, Lane::Responses), want);
        assert_eq!(header(&h, Lane::Anthropic), None);
        for (name, changed) in [
            ("authorization", "Bearer sk-different"),
            ("x-headroom-session-id", "other"),
            ("openai-project", "other"),
            ("openai-organization", "other"),
            ("connection", "OPENAI-BETA"),
            ("x-headroom-bypass", "true"),
        ] {
            let mut alternate = h.clone();
            alternate.insert(name, HeaderValue::from_static(changed));
            assert_eq!(header(&alternate, Lane::Responses), None, "{name}");
        }
        for name in ["authorization", "x-headroom-session-id"] {
            let mut alternate = h.clone();
            alternate.remove(name);
            assert_eq!(header(&alternate, Lane::Responses), None);
        }
        assert_eq!(header(&h, Lane::Responses), want);
        assert!(apply(&policy(false), Lane::Responses, &h, b"{}")
            .1
            .get("openai-beta")
            .is_none());
    }

    #[test]
    fn session_store_has_per_header_and_total_caps() {
        let p = policy(true);
        for i in 0..=MAX_SESSIONS {
            let mut h = sample();
            h.insert("x-headroom-session-id", i.to_string().parse().unwrap());
            h.insert("openai-beta", HeaderValue::from_static("one"));
            apply(&p, Lane::Chat, &h, b"{}");
        }
        let mut h = sample();
        h.insert("x-headroom-session-id", HeaderValue::from_static("0"));
        assert!(apply(&p, Lane::Chat, &h, b"{}")
            .1
            .get("openai-beta")
            .is_none());
        h.insert("x-headroom-session-id", HeaderValue::from_static("1"));
        let over: HeaderValue = "x".repeat(MAX_BETAS + 1).parse().unwrap();
        h.insert("openai-beta", over.clone());
        assert_eq!(apply(&p, Lane::Chat, &h, b"{}").1["openai-beta"], over);
        h.remove("openai-beta");
        assert_eq!(apply(&p, Lane::Chat, &h, b"{}").1["openai-beta"], "one");
        assert_eq!(p.sessions.unwrap().lock().unwrap().len(), MAX_SESSIONS);
    }
}
