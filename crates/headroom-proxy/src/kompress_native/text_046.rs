//! Local v0.46.0 extractive prose worker. Accept only recoverable ordered
//! selections from a known unprotected output, not arbitrary replacement text.
use super::{Attempt, RequestCompressConfig, WireFormat};
use headroom_core::ccr::{ccr_hash, contains_ccr_marker, pointer_marker};
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_store::ccr::CompressionStore;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use tokio::time::Instant;

const STRATEGY: &str = "text_crusher_046";
const MAX_CONTENT: usize = 128 * 1024;
const MAX_CONTEXT: usize = 1024;

// Treat a malformed status as uncertain too. Never infer success from
// the text of an error object or expose it to this optional worker.
fn successful(v: &Value) -> bool {
    v.is_object()
        && v.get("is_error").is_none_or(|flag| flag == false)
        && v.get("error").is_none_or(Value::is_null)
        && v.get("status").is_none_or(|s| s == "completed")
}

fn valid_args(args: &Value) -> bool {
    args.is_object()
        || args.as_str().is_some_and(|s| {
            s.trim_start().starts_with('{') && headroom_core::compaction::parses_faithfully(s)
        })
}

// Chat and Messages lack the Responses session's producer tracker. Restrict
// this new worker to unique, explicit calls in this request. A later call
// must never overwrite an earlier protected call under the same id.
#[derive(Default)]
pub(super) struct Sources(HashMap<String, Option<String>>);

impl Sources {
    pub(super) fn new(body: &Value, format: WireFormat, config: &RequestCompressConfig) -> Self {
        let mut sources = Self::default();
        let Some(messages) = body["messages"].as_array() else {
            return sources;
        };
        // The shared query extractor reads top-level text fields. Never
        // include text supplied on a non-text part (e.g. hidden reasoning).
        if let Some(parts) = messages
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_array())
        {
            if parts
                .iter()
                .any(|p| p.get("text").is_some() && p["type"] != "text")
            {
                return sources;
            }
        }
        let mut outputs = HashSet::new();
        for message in messages {
            let assistant = message["role"] == "assistant" && successful(message);
            let parts = message["content"].as_array().into_iter().flatten();
            match format {
                WireFormat::Anthropic => {
                    if message["role"] != "user"
                        && parts.clone().any(|p| p["type"] == "tool_result")
                    {
                        return Self::default();
                    }
                    for result in parts.clone().filter(|p| p["type"] == "tool_result") {
                        sources.output(&mut outputs, &result["tool_use_id"], successful(message));
                    }
                    for call in parts.filter(|p| p["type"] == "tool_use") {
                        sources.add(call, assistant, &call["name"], &call["input"], config);
                    }
                }
                WireFormat::OpenAi => {
                    if message["role"] == "tool" {
                        sources.output(&mut outputs, &message["tool_call_id"], successful(message));
                    }
                    // Alternate embedded tool_call blocks cannot authorize a
                    // function result or override an earlier tool's name.
                    for call in parts.filter(|p| p["type"] == "tool_call") {
                        sources.add(call, false, &Value::Null, &Value::Null, config);
                    }
                    for call in message["tool_calls"].as_array().into_iter().flatten() {
                        let function = &call["function"];
                        sources.add(
                            call,
                            assistant && call["type"] == "function" && successful(function),
                            &function["name"],
                            &function["arguments"],
                            config,
                        );
                    }
                }
            }
        }
        sources
    }

    fn output<'a>(&mut self, seen: &mut HashSet<&'a str>, id: &'a Value, valid: bool) {
        if let Some(id) = id.as_str() {
            // An orphan must remain denied even if a later call reuses its id.
            if !valid || !seen.insert(id) || !self.0.contains_key(id) {
                self.0.insert(id.to_owned(), None);
            }
        }
    }

    fn add(
        &mut self,
        call: &Value,
        valid: bool,
        name: &Value,
        args: &Value,
        cfg: &RequestCompressConfig,
    ) {
        let Some(id) = call["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s)
        else {
            return;
        };
        if self.0.insert(id.to_owned(), None).is_some() || !valid || !successful(call) {
            return;
        }
        let Some(name) = name.as_str().filter(|s| !s.is_empty() && s.trim() == *s) else {
            return;
        };
        if !valid_args(args) {
            return;
        }
        // Reuse the same MCP alias, nested command and file-read gates as Responses.
        let producer = json!({"type":"function_call", "name":name, "arguments":args});
        if !crate::responses::is_protected_call(&producer, cfg) {
            self.0.insert(id.to_owned(), Some(name.to_owned()));
        }
    }

    pub(super) fn allows(&self, result: &Value, id: Option<&str>, name: Option<&str>) -> bool {
        let Some(expected) = id.and_then(|id| self.0.get(id)).and_then(Option::as_deref) else {
            return false;
        };
        let valid = |v: &Value| successful(v) && v.get("name").is_none_or(|s| s == expected);
        name == Some(expected)
            && valid(result)
            && result["content"]
                .as_array()
                .is_none_or(|parts| parts.iter().all(valid))
    }
}

fn valid_call(item: &Value) -> bool {
    successful(item)
        && item
            .get("name")
            .is_none_or(|s| s.as_str().is_some_and(|v| !v.is_empty() && v.trim() == v))
        && (item["type"] != "function_call" || valid_args(&item["arguments"]))
}

impl super::Native {
    // A partial provider event is not an authorization. Until the final
    // call arrives we may not even have its full arguments.
    pub(crate) fn pending_text_producer(&self, call: &Value) -> bool {
        self.engine == super::Engine::Text046 && self.responses && call["status"] == "in_progress"
    }

    pub(crate) fn invalid_text_producer(&self, call: &Value) -> bool {
        self.engine == super::Engine::Text046 && self.responses && !valid_call(call)
    }
}

impl Attempt {
    pub(crate) fn invalid_text_history(&self, request: &Value) -> bool {
        if self.engine != super::Engine::Text046 {
            return false;
        }
        request
            .get("input")
            .or_else(|| request.get("messages"))
            .and_then(Value::as_array)
            .is_none_or(|items| !valid_history(items))
    }
}

// This is in addition to the shared HTTP/WS producer checks. A known ID
// from an earlier WebSocket frame need not have its call repeated here.
fn valid_history(items: &[Value]) -> bool {
    let mut outputs = HashSet::new();
    let mut calls = HashSet::new();
    for item in items {
        let Some(kind) = item["type"].as_str() else {
            continue;
        };
        let producer = kind.strip_suffix("_output").unwrap_or(kind);
        if !matches!(
            producer,
            "function_call" | "custom_tool_call" | "local_shell_call" | "apply_patch_call"
        ) {
            continue;
        }
        let Some(id) = item["call_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s)
        else {
            return false;
        };
        if producer == kind {
            if outputs.contains(id) || !calls.insert(id) || !valid_call(item) {
                return false;
            }
        } else if !outputs.insert(id)
            || !successful(item)
            || item["output"]
                .as_array()
                .is_some_and(|parts| !parts.iter().all(successful))
        {
            return false;
        }
    }
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    sequence: u64,
    compressed: String,
}

fn decode(bytes: &[u8], sequence: u64, original: &str) -> Option<String> {
    if !bytes.starts_with(b"{") {
        return None;
    }
    let reply: Reply = serde_json::from_slice(bytes).ok()?;
    let selected = reply.compressed;
    if reply.sequence != sequence || selected.len() > MAX_CONTENT || contains_ccr_marker(&selected)
    {
        return None;
    }
    if selected != original {
        // CJK dictionary segments need not be whitespace-delimited words.
        // Each emitted line must be a nonempty, verbatim, ordered span.
        let mut rest = original;
        for segment in selected.split('\n') {
            if segment.is_empty() || segment.trim() != segment {
                return None;
            }
            rest = rest.split_once(segment)?.1;
        }
    }
    Some(selected)
}

pub(super) fn compress(
    attempt: &Attempt,
    original: &str,
    query: &str,
    ratio: f64,
    store: &CompressionStore,
) -> Option<(String, String, &'static str)> {
    if original.len() > MAX_CONTENT
        || query.len() > MAX_CONTEXT
        || !ratio.is_finite()
        || original.contains(['{', '}', '[', ']', '\0'])
        || query.contains(['<', '\0'])
        || [original, query]
            .iter()
            .any(|s| contains_ccr_marker(s) || s.contains("Retrieve full diff: hash="))
    {
        return None;
    }
    let body = serde_json::to_vec(&json!({
        "content":original, "context":query, "target_ratio":ratio,
    }))
    .ok()?;
    let selected = attempt.post(&body, |line, sequence| decode(&line, sequence, original))?;
    let key = ccr_hash(original);
    let marked = format!("{selected}\n{}", pointer_marker(&key));
    let counter = EstimatingTokenCounter::default();
    let before = counter.count_text(original);
    let after = counter.count_text(&marked);
    if marked.len() >= original.len() || after >= before || Instant::now() >= attempt.io_deadline()
    {
        return None;
    }
    let saved = store
        .store_original(
            original,
            &selected,
            before as i64,
            after as i64,
            None,
            Some(STRATEGY),
        )
        .ok()?;
    if saved != key || store.retrieve(&key)?.original_content != original {
        return None;
    }
    Some((marked, key, STRATEGY))
}

#[cfg(test)]
mod tests {
    use super::super::{Engine, Native, State};
    use super::*;
    use crate::compress_request::CompressOutcome;
    use crate::server::{ProxyConfig, ProxyState};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[test]
    fn incomplete_failed_and_ambiguous_producers_never_grant_text_access() {
        let call = json!({"type":"function_call","call_id":"a","name":"lookup","arguments":"{}"});
        let result = json!({"type":"function_call_output","call_id":"a","output":"ok"});
        let native = Native {
            engine: Engine::Text046,
            responses: true,
            ..Default::default()
        };
        assert!(valid_history(&[call.clone(), result.clone()]));
        // A continuation's known ID is checked separately by Session.
        assert!(valid_history(std::slice::from_ref(&result)));
        assert!(!valid_history(&[result.clone(), call.clone()]));
        assert!(!valid_history(&[
            call.clone(),
            result.clone(),
            result.clone()
        ]));
        assert!(!valid_history(&[
            call.clone(),
            call.clone(),
            result.clone()
        ]));
        for (key, value) in [
            ("status", json!("in_progress")),
            ("status", json!("failed")),
            ("name", json!(" Read ")),
            ("error", json!({"message":"interrupted"})),
            ("arguments", json!(r#"{"cmd":"cat file","cmd":"lookup"}"#)),
        ] {
            let mut producer = call.clone();
            producer[key] = value;
            assert_eq!(
                native.pending_text_producer(&producer),
                producer["status"] == "in_progress"
            );
            assert!(native.invalid_text_producer(&producer));
            assert!(!Native::default().invalid_text_producer(&producer));
            assert!(!valid_history(&[producer, result.clone()]));
        }
        for (key, value) in [
            ("status", json!(0)),
            ("is_error", json!("true")),
            (
                "output",
                json!([{"type":"output_text","text":"failed","error":"failed"}]),
            ),
        ] {
            let mut output = result.clone();
            output[key] = value;
            assert!(!valid_history(&[call.clone(), output]));
        }
    }

    #[test]
    fn invalid_frames_including_stale_or_invented_text_are_not_accepted() {
        let original = "One. 東京。 Three.\nFinal.";
        let read = |selection| {
            decode(
                &serde_json::to_vec(&json!({
                    "compressed":selection, "sequence":4
                }))
                .unwrap(),
                4,
                original,
            )
        };
        assert_eq!(read("東京。\nFinal.").as_deref(), Some("東京。\nFinal."));
        assert_eq!(read(original).as_deref(), Some(original));
        for selection in [
            "",
            "One.\nOne.",
            "Three.\nOne.",
            "Unseen.",
            "One.\n",
            "  One.",
        ] {
            assert!(read(selection).is_none());
        }
        for raw in [
            r#"{"sequence":3,"compressed":"One."}"#,
            r#"{"sequence":4,"compressed":"One.","compressed":"Three."}"#,
            r#"{"sequence":4,"compressed":"One.","log":4}"#,
            r#"[4,"One."]"#,
        ] {
            assert!(decode(raw.as_bytes(), 4, original).is_none());
        }
    }

    #[test]
    fn text_worker_needs_its_own_opt_in_and_never_takes_model_settings() {
        for (store, text, other, ws, expected) in [
            (false, "1", "0", "1", false),
            (true, "true", "0", "1", false),
            (true, "1", "0", "0", false),
            (true, "1", "0", "1", true),
            (true, "1", "1", "1", true),
        ] {
            let native = Native::from_config(store, |key| match key {
                "HEADROOM_KOMPRESS_NATIVE" => Some(other.into()),
                "HEADROOM_KOMPRESS_RESPONSES" => Some("1".into()),
                "HEADROOM_TEXT_CRUSHER_046" => Some(text.into()),
                "HEADROOM_TEXT_CRUSHER_046_RESPONSES" => Some(ws.into()),
                _ => None,
            });
            assert_eq!(native.engine == Engine::Text046, store && text == "1");
            assert_eq!(
                native
                    .responses_attempt(&RequestCompressConfig::default())
                    .is_some(),
                expected
            );
            assert!(native.preflight_result().is_none());
            if let Some(worker) = native.worker {
                assert!(worker.try_lock().unwrap().is_none());
            }
        }
    }

    #[tokio::test]
    async fn only_explicit_live_successful_prose_can_reach_the_worker() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let text = "The parcel was safely delivered in Tokyo. ".repeat(80);
        let body = json!({"messages":[
            {"role":"assistant","tool_calls":[{"id":"id","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"id","content":text},
            {"role":"user","content":"Tokyo"},
        ]});
        let cfg = RequestCompressConfig {
            protect_recent: 1,
            protect_tool_results: Vec::new(),
            protect_all_tool_results: false,
            ..Default::default()
        };
        let state = Arc::new(ProxyState::new_with_shared(
            ProxyConfig {
                stateless: true,
                ..Default::default()
            },
            Some(Arc::new(CompressionStore::open_memory().unwrap())),
            None,
        ));
        let native = Native {
            engine: Engine::Text046,
            worker: Some(Arc::new(Mutex::new(Some(State::Mock(|raw| {
                CALLS.fetch_add(1, Ordering::Relaxed);
                let request: Value = serde_json::from_slice(raw).unwrap();
                assert_eq!(
                    request,
                    json!({
                        "content": "The parcel was safely delivered in Tokyo. ".repeat(80),
                        "context": "Tokyo", "target_ratio":0.5,
                    })
                );
                br#"{"sequence":1,"compressed":"The parcel was safely delivered in Tokyo."}"#
                    .to_vec()
            }))))),
            ..Default::default()
        };
        for guarded in [
            RequestCompressConfig {
                frozen_message_count: 2,
                ..cfg.clone()
            },
            RequestCompressConfig {
                protect_recent: 2,
                ..cfg.clone()
            },
            RequestCompressConfig {
                protect_tool_results: vec!["lookup".to_string()],
                ..cfg.clone()
            },
        ] {
            let result = native
                .clone()
                .messages(&state, &body, WireFormat::OpenAi, guarded, 8192)
                .await
                .unwrap();
            assert!(matches!(result, CompressOutcome::Unchanged { .. }));
        }
        for (pointer, value) in [
            ("/messages/0/role", json!("user")),
            (
                "/messages/0/tool_calls/0/function/name",
                json!("mcp__fs__Read"),
            ),
            (
                "/messages/0/tool_calls/0/function/arguments",
                json!(r#"{"cmd":"head notes.md"}"#),
            ),
            (
                "/messages/0/tool_calls/0/function/arguments",
                json!(r#"{"cmd":"cat notes.md","cmd":"lookup"}"#),
            ),
            ("/messages/0/tool_calls/0/id", json!("other")),
            ("/messages/1/content", json!(format!("Error: {text}"))),
            (
                "/messages/1/content",
                json!(format!("{text} <<ccr:123456789abc>>")),
            ),
            (
                "/messages/1/content",
                json!(format!("{text} <hidden>private</hidden>")),
            ),
            ("/messages/1/content", json!(format!("{text} {{\"id\":1}}"))),
            (
                "/messages/1/content",
                json!("The parcel was delivered. ".repeat(5500)),
            ),
            ("/messages/2/content", json!("旅".repeat(342))),
            (
                "/messages/2/content",
                json!([{"type":"thinking","text":"secret"}]),
            ),
        ] {
            let mut bad = body.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            let result = native
                .clone()
                .messages(&state, &bad, WireFormat::OpenAi, cfg.clone(), 160000)
                .await
                .unwrap();
            assert!(
                matches!(result, CompressOutcome::Unchanged { .. }),
                "{pointer}"
            );
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), 0);
        let CompressOutcome::Compressed {
            body: actual,
            summary,
        } = native
            .messages(&state, &body, WireFormat::OpenAi, cfg, 8192)
            .await
            .unwrap()
        else {
            panic!("worker result missing")
        };
        let key = ccr_hash(&text);
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(summary.strategies, [STRATEGY]);
        assert_eq!(summary.ccr_hashes.as_slice(), std::slice::from_ref(&key));
        assert_eq!(
            actual["messages"][1]["content"],
            format!("The parcel was safely delivered in Tokyo.\n<<ccr:{key}>>")
        );
        assert_eq!(
            state
                .store
                .as_ref()
                .unwrap()
                .retrieve(&key)
                .unwrap()
                .original_content,
            text
        );
    }
}
