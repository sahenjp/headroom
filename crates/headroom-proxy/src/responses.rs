//! OpenAI Responses API (/v1/responses) request compression.
//!
//! The Responses API body has `input` as either a string (user prompt;
//! untouched) or an array. Route only recognized tool-output slots through
//! the shared compressor. Never reinterpret arbitrary nested JSON as text.

mod native;
mod opaque;
pub(crate) use native::compress_frame as compress_frame_with_native;
pub use native::{compress_native_frame, compress_native_ws_frame};
pub(crate) use opaque::{encode_legacy, has_opaque_parts};

use crate::kompress_native::Attempt;
use std::collections::{HashMap, HashSet};

use headroom_core::tokens::EstimatingTokenCounter;
use headroom_store::ccr::CompressionStore;
use serde_json::Value;

use crate::compress_request::{
    compress_text_with_native, is_tool_protected, successful_tool_item, CompressError,
    CompressOutcome, CompressionSummary, RequestCompressConfig,
};

// Match the bare tool as well as the two MCP wrapper forms accepted by
// v0.46.0. Resolve the producer, never look for tool names in result text.
fn protected_name(name: &str, config: &RequestCompressConfig) -> bool {
    let no_commands = HashMap::new();
    let protected = |n: &str| is_tool_protected(n, None, &no_commands, config);
    if protected(name) {
        return true;
    }
    let name = name.to_ascii_lowercase();
    // The native dispatcher also protects any server-prefixed retrieval.
    // Apply the same rule when WS continuations remember the producer ID.
    if name == "headroom_headroom_retrieve" || name.ends_with("__headroom_retrieve") {
        return true;
    }
    for (prefix, sep, other) in [("mcp__", "__", "_"), ("mcp_", "_", "__")] {
        if let Some((server, tool)) = name.strip_prefix(prefix).and_then(|s| s.split_once(sep)) {
            return protected(tool) || protected(&format!("mcp{other}{server}{other}{tool}"));
        }
    }
    false
}

fn read_command(cmd: &str) -> bool {
    headroom_core::content::is_protected_tool_command(cmd)
        // The native shell also sends numbered reads and shell-wrapped argv.
        || cmd.split(|c: char| c.is_whitespace() || ";|&()'\"".contains(c))
            .any(|word| matches!(word.rsplit('/').next(), Some("nl" | "cat" | "head" | "tail" | "less" | "more")))
}

fn read_arguments(args: &Value) -> bool {
    ["command", "cmd"].iter().any(|key| match args.get(*key) {
        Some(Value::String(cmd)) => read_command(cmd),
        Some(Value::Array(argv)) => {
            let words: Option<Vec<_>> = argv.iter().map(Value::as_str).collect();
            words.is_none_or(|words| {
                read_command(&words.join(" ")) || words.into_iter().any(read_command)
            })
        }
        _ => false,
    })
}

// Codex code mode can run several commands in a single custom call. We
// never evaluate the script. Only a literal JSON command can rule out a
// read; unparsed JavaScript expressions retain the entire output verbatim.
fn protected_script(script: &str) -> bool {
    if script.contains("headroom_retrieve") || script.contains("caveman_retrieve") {
        return true;
    }
    script.split("exec_command").skip(1).any(|tail| {
        let Some(raw) = tail.trim_start().strip_prefix('(') else {
            return true;
        };
        let mut args = serde_json::Deserializer::from_str(raw).into_iter::<Value>();
        let Some(Ok(value)) = args.next() else {
            return true;
        };
        !raw[args.byte_offset()..].trim_start().starts_with(')')
            || !headroom_core::compaction::parses_faithfully(&raw[..args.byte_offset()])
            || !value["cmd"].is_string()
            || read_arguments(&value)
    })
}

// Only objects carry a part status. Primitive siblings are opaque: never
// rewrite them and never let one hide an adjacent structured failure.
// A nested array is ambiguous and is not an admitted part container.
fn successful_output(item: &Value) -> bool {
    successful_tool_item(item)
        && item
            .get("output")
            .and_then(Value::as_array)
            .is_none_or(|parts| {
                parts.iter().all(|part| match part {
                    Value::Object(_) => successful_tool_item(part),
                    Value::Array(_) => false,
                    _ => true,
                })
            })
}

// A streaming partial is not a grant to compress a future output, but
// do not poison its ID before seeing the completed producer either.
pub(crate) fn pending_producer(call: &Value) -> bool {
    call["status"] == "in_progress"
        && call.get("is_error").is_none_or(|v| v == false)
        && call.get("error").is_none_or(Value::is_null)
}

/// Shared with the WS continuation tracker. Only remember a protected
/// call's ID; its input and result must not outlive the frame.
pub(crate) fn is_protected_call(call: &Value, config: &RequestCompressConfig) -> bool {
    let kind = call["type"].as_str().unwrap_or_default();
    let args = match kind {
        "function_call" => &call["arguments"],
        "local_shell_call" => &call["action"],
        "custom_tool_call" => &call["input"],
        "apply_patch_call" => &Value::Null,
        _ => return false,
    };
    let name = call["name"].as_str().unwrap_or_default();
    if !successful_tool_item(call) || protected_name(name, config) {
        return true;
    }
    // A deferred Hermes batch may mix retrievals and normal tool results.
    // Never rewrite an opaque wrapper's single combined output.
    if name.eq_ignore_ascii_case("tool_call") {
        return true;
    }
    let wrapper =
        kind == "custom_tool_call" || matches!(name, "exec" | "functions.exec" | "execute");
    let parsed = args
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    if parsed.is_some()
        && args
            .as_str()
            .is_some_and(|s| !headroom_core::compaction::parses_faithfully(s))
    {
        return true;
    }
    let args = parsed.as_ref().unwrap_or(args);
    read_arguments(args)
        || (wrapper
            && (args.as_str().is_some_and(protected_script)
                || args.as_object().is_some_and(|obj| {
                    obj.values().filter_map(Value::as_str).any(protected_script)
                })))
}

// An HTTP continuation can omit the call that produced an output. Without
// session history we cannot exclude a read or retrieval, so do not submit
// any output from such a request to the optional worker. WS checks the
// same condition against its bounded cross-frame producer history.
pub(crate) fn known_http_producers(body: &Value) -> bool {
    let Some(items) = body
        .get("input")
        .or_else(|| body.get("messages"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let mut producers = HashMap::new();
    for call in items {
        let kind = match call["type"].as_str() {
            Some(kind @ ("function_call" | "custom_tool_call")) => {
                let Some(name) = call["name"].as_str() else {
                    return false;
                };
                if name.trim().is_empty() {
                    return false;
                }
                kind
            }
            Some(kind @ ("local_shell_call" | "apply_patch_call")) => kind,
            _ => continue,
        };
        let Some(id) = call["call_id"].as_str().filter(|id| !id.is_empty()) else {
            return false;
        };
        if producers.insert(id, kind).is_some() {
            return false;
        }
    }
    items.iter().all(|item| {
        let Some(kind) = item["type"]
            .as_str()
            .and_then(|kind| kind.strip_suffix("_output"))
        else {
            return true;
        };
        item["call_id"]
            .as_str()
            .is_some_and(|id| producers.get(id).copied() == Some(kind))
    })
}

/// Compress only live Responses output slots. On error the caller
/// forwards the untouched request.
pub fn compress_responses_body(
    body: &Value,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
) -> Result<CompressOutcome, CompressError> {
    compress_responses_with_native(body, config, store, None)
}

pub(crate) fn compress_responses_with_native(
    body: &Value,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
    native: Option<&Attempt>,
) -> Result<CompressOutcome, CompressError> {
    let Some(Value::Array(items)) = body.get("input") else {
        return Ok(CompressOutcome::Unchanged {
            reason: "input is not an array",
        });
    };
    if items.is_empty() {
        return Ok(CompressOutcome::Unchanged {
            reason: "empty input",
        });
    }

    if config.protect_all_tool_results || config.protect_tool_results.iter().any(|t| t == "*") {
        return Ok(CompressOutcome::Unchanged {
            reason: "all tool results protected",
        });
    }
    let protect_from = items.len().saturating_sub(config.protect_recent);
    if protect_from <= config.frozen_message_count {
        return Ok(CompressOutcome::Unchanged {
            reason: "no live input",
        });
    }
    // Scan the entire history first, even when a producer is frozen or
    // comes after its output. A duplicate ID never cancels a protection.
    let protected: HashSet<&str> = items
        .iter()
        .filter_map(|call| {
            let id = call["call_id"].as_str()?;
            (!id.is_empty() && is_protected_call(call, config)).then_some(id)
        })
        .collect();
    let counter = EstimatingTokenCounter::default();
    let mut summary = CompressionSummary::default();
    let mut changed = false;
    let mut compress_slot = |text: &mut String| -> Result<(), CompressError> {
        if text.len() >= config.min_chars_for_block_compression {
            let before = counter.count_text(text) as i64;
            if compress_text_with_native(text, "", config, store, &mut summary, native)? {
                changed = true;
                summary.tokens_before += before;
                summary.tokens_after += counter.count_text(text) as i64;
            }
        }
        Ok(())
    };

    let mut rewritten = body.clone();
    let updated = rewritten["input"].as_array_mut().expect("validated array");
    for item in &mut updated[config.frozen_message_count..protect_from] {
        if !matches!(
            item["type"].as_str(),
            Some(
                "function_call_output"
                    | "custom_tool_call_output"
                    | "local_shell_call_output"
                    | "apply_patch_call_output"
            )
        ) || item["call_id"]
            .as_str()
            .is_some_and(|id| protected.contains(id))
            || item["name"]
                .as_str()
                .is_some_and(|name| protected_name(name, config))
            || !successful_output(item)
        {
            continue;
        }
        match item.get_mut("output") {
            Some(Value::String(text)) => compress_slot(text)?,
            Some(Value::Array(parts)) => {
                // Never flatten the array: annotations, images, files,
                // refusal blocks and unknown parts must keep their positions.
                for part in parts {
                    if matches!(part["type"].as_str(), Some("input_text" | "output_text")) {
                        if let Some(Value::String(text)) = part.get_mut("text") {
                            compress_slot(text)?;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !summary.markers_available(store) {
        return Ok(CompressOutcome::Unchanged {
            reason: "CCR originals unavailable",
        });
    }
    if !changed {
        return Ok(CompressOutcome::Unchanged {
            reason: "no compressible content",
        });
    }
    if summary.tokens_after > summary.tokens_before {
        return Ok(CompressOutcome::Unchanged {
            reason: "inflation guard",
        });
    }
    Ok(CompressOutcome::Compressed {
        body: rewritten,
        summary,
    })
}

fn declares_web_search(container: &Value) -> bool {
    container["tools"].as_array().is_some_and(|tools| {
        tools.iter().any(|tool| {
            tool["type"]
                .as_str()
                .is_some_and(|t| t.starts_with("web_search"))
        })
    })
}

fn history_drop_enabled(setting: Option<&str>) -> bool {
    !matches!(
        setting
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Drop only orphaned hosted search actions (#4202). Tool declarations
/// may live on the server (a continuation) or in a Codex carrier item;
/// a function merely *named* web_search is not the hosted tool.
pub fn strip_orphaned_web_search_calls(body: &Value) -> Option<Value> {
    let items = body.get("input")?.as_array()?;
    if !items.iter().any(|item| item["type"] == "web_search_call")
        || body
            .get("previous_response_id")
            .is_some_and(|id| !id.is_null() && id != "")
        || declares_web_search(body)
        || items
            .iter()
            .any(|item| item["type"] == "additional_tools" && declares_web_search(item))
        || !history_drop_enabled(std::env::var("HEADROOM_WEB_SEARCH_HISTORY").ok().as_deref())
    {
        return None;
    }
    let mut rewritten = body.clone();
    rewritten["input"]
        .as_array_mut()?
        .retain(|item| item["type"] != "web_search_call");
    Some(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_kill_switch_accepts_the_upstream_false_spellings() {
        for value in ["0", "false", " No ", "OFF"] {
            assert!(!history_drop_enabled(Some(value)));
        }
        for value in [None, Some(""), Some("on")] {
            assert!(history_drop_enabled(value));
        }
    }

    fn big_log() -> String {
        (0..300)
            .map(|i| format!("warning: unused variable v{i} in module_{i}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn release_046_error_and_status_guards_cover_producers_and_parts() {
        let store = CompressionStore::open_memory().unwrap();
        let cfg = RequestCompressConfig {
            protect_recent: 0,
            ..Default::default()
        };
        let prose: String = (0..90)
            .map(|i| {
                format!(
                    "Record {i} describes topic {} and the fallback route for the delivery. ",
                    i % 7
                )
            })
            .collect();
        let key = headroom_core::ccr::ccr_hash(&prose);
        let body = json!({"input":[
            {"type":"function_call","name":"lookup","call_id":"a","arguments":"{}"},
            {"type":"function_call_output","call_id":"a","output":prose}
        ]});
        let protected = |v: &Value| {
            let raw = serde_json::to_vec(v).unwrap();
            assert!(compress_native_frame(&raw, &cfg, Some(&store)).is_none());
            assert!(compress_native_ws_frame(&raw, &cfg, Some(&store)).is_none());
            assert!(matches!(
                compress_responses_body(v, &cfg, Some(&store)).unwrap(),
                CompressOutcome::Unchanged { .. }
            ));
            assert!(!store.matches_original(&key, &prose));
        };
        for (field, value) in [
            ("status", json!("failed")),
            ("status", json!({"status":"completed"})),
            ("is_error", json!(true)),
            ("is_error", json!("false")),
            ("error", json!({})),
        ] {
            for index in [0, 1] {
                let mut denied = body.clone();
                denied["input"][index][field] = value.clone();
                protected(&denied);
            }
            let mut denied = body.clone();
            denied["input"][1]["output"] = json!([
                {"type":"output_text","text":prose}, {"type":"output_text","text":"uncertain"}
            ]);
            denied["input"][1]["output"][1][field] = value;
            protected(&denied);
        }
        let mut ok = body;
        ok["input"][0]["status"] = json!("completed");
        ok["input"][1]["is_error"] = json!(false);
        ok["input"][1]["error"] = Value::Null;
        let raw = serde_json::to_vec(&ok).unwrap();
        assert!(compress_native_frame(&raw, &cfg, Some(&store)).is_some());
        assert!(compress_native_ws_frame(&raw, &cfg, Some(&store)).is_some());
        assert!(matches!(
            compress_responses_body(&ok, &cfg, Some(&store)).unwrap(),
            CompressOutcome::Compressed { .. }
        ));
        assert!(store.matches_original(&key, &prose));
    }

    #[test]
    fn function_call_output_compressed() {
        let mut input = vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "run the build"}]}),
        ];
        for i in 0..2 {
            input.push(json!({"type": "function_call_output", "call_id": i, "output": big_log()}));
        }
        for _i in 0..4 {
            input.push(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "filler {i}"}]}));
        }
        let body = json!({"model": "gpt-5", "input": input});
        let cfg = RequestCompressConfig::default();
        assert!(matches!(
            compress_responses_body(&body, &cfg, None).unwrap(),
            CompressOutcome::Unchanged { .. }
        ));
        let store = CompressionStore::open_memory().unwrap();
        let out = compress_responses_body(&body, &cfg, Some(&store)).unwrap();
        match out {
            CompressOutcome::Compressed { body, summary } => {
                let output = body["input"][1]["output"].as_str();
                assert!(output.unwrap().len() < big_log().len());
                let key = headroom_core::ccr::extract_ccr_hash(output.unwrap()).unwrap();
                assert_eq!(store.retrieve(&key).unwrap().original_content, big_log());
                assert!(summary.tokens_saved() > 0);
            }
            _ => panic!("expected compression"),
        }
    }

    #[test]
    fn string_input_untouched() {
        let body = json!({"model": "gpt-5", "input": "just a prompt"});
        assert!(matches!(
            compress_responses_body(&body, &RequestCompressConfig::default(), None).unwrap(),
            CompressOutcome::Unchanged { .. }
        ));
    }

    #[test]
    fn protect_recent_tail() {
        let mut input = vec![json!({"type": "message", "role": "user", "content": "q"})];
        for i in 0..6 {
            input.push(json!({"type": "function_call_output", "call_id": i, "output": big_log()}));
        }
        let body = json!({"model": "gpt-5", "input": input});
        let cfg = RequestCompressConfig {
            protect_recent: 4,
            ..Default::default()
        };
        let store = CompressionStore::open_memory().unwrap();
        match compress_responses_body(&body, &cfg, Some(&store)).unwrap() {
            CompressOutcome::Compressed { body, .. } => {
                // The last 4 outputs are protected verbatim.
                assert_eq!(body["input"][3]["output"].as_str().unwrap(), big_log());
                assert_eq!(body["input"][6]["output"].as_str().unwrap(), big_log());
                // The earlier one is compressed.
                assert!(body["input"][2]["output"].as_str().unwrap().len() < big_log().len());
            }
            _ => panic!("expected compression"),
        }
    }

    #[test]
    fn small_output_untouched() {
        let body = json!({
            "model": "gpt-5",
            "input": [
                {"type": "function_call_output", "call_id": "c1", "output": "tiny"},
            ]
        });
        assert!(matches!(
            compress_responses_body(&body, &RequestCompressConfig::default(), None).unwrap(),
            CompressOutcome::Unchanged { .. }
        ));
    }

    #[test]
    fn orphaned_web_search_calls_are_dropped() {
        let body = json!({"model":"gpt-5","input":[
            {"type":"message","role":"user","content":"q"},
            {"type":"web_search_call","id":"ws_1"}
        ]});
        let out = strip_orphaned_web_search_calls(&body).unwrap();
        assert_eq!(out["input"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn declared_web_search_tool_keeps_history() {
        let body = json!({"model":"gpt-5","tools":[{"type":"web_search"}],"input":[
            {"type":"web_search_call","id":"ws_1"}
        ]});
        assert!(strip_orphaned_web_search_calls(&body).is_none());
    }

    fn response_rows() -> String {
        let rows = (0..80)
            .map(|i| json!({"n":i,"description":"identical column names"}))
            .collect::<Vec<_>>();
        serde_json::to_string_pretty(&rows).unwrap()
    }

    #[test]
    fn release_046_responses_protection_and_frozen_prefix() {
        let rows = response_rows();
        let body = json!({"input":[
            {"type":"function_call_output", "call_id":"previous", "output":rows},
            {"type":"function_call", "call_id":"a", "name":"Read","arguments":"{}"},
            {"type":"function_call", "call_id":"b", "name":"Bash","arguments":r#"{"command":"git show HEAD:file"}"#},
            {"type":"function_call", "call_id":"c", "name":"custom","arguments":"{}"},
            {"type":"function_call", "call_id":"d", "name":"inventory","arguments":"{}"},
            {"type":"function_call_output", "call_id":"d", "output":rows},
            {"type":"function_call_output", "call_id":"b", "output":rows},
            {"type":"function_call_output", "call_id":"a", "output":rows},
            {"type":"function_call_output", "call_id":"c", "output":rows}
        ]});
        let mut cfg = RequestCompressConfig {
            protect_recent: 0,
            frozen_message_count: 1,
            protect_tool_results: vec!["Custom".into()],
            ..Default::default()
        };
        let CompressOutcome::Compressed {
            body: rewritten, ..
        } = compress_responses_body(&body, &cfg, None).unwrap()
        else {
            panic!("missing control")
        };
        for i in [0, 6, 7, 8] {
            assert_eq!(
                rewritten["input"][i], body["input"][i],
                "protected output {i}"
            );
        }
        assert_ne!(rewritten["input"][5], body["input"][5]);
        cfg.protect_all_tool_results = true;
        assert!(matches!(
            compress_responses_body(&body, &cfg, None).unwrap(),
            CompressOutcome::Unchanged { .. }
        ));
    }
}
