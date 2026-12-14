//! Request-body compression for the Anthropic and OpenAI wire formats.
//!
//! Walks tool-result content, applies the protection gates, dispatches to the
//! matching compressor by content type, stashes dropped originals in the CCR
//! store, and re-serializes. Everything here is fail-open: any error returns
//! the body untouched.

use std::collections::HashMap;

use crate::kompress_native::Attempt;

use headroom_core::content::{detect_for_compression, ContentType};
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_core::transforms::diff_compressor::DiffCompressor;
use headroom_core::transforms::log_compressor::LogCompressor;
use headroom_core::transforms::search_compressor::SearchCompressor;
use headroom_core::transforms::smart_crusher::SmartCrusher;
use headroom_core::transforms::text_crusher::TextCrusher;
use headroom_store::ccr::{CompressionStore, StoreError};
use serde_json::{json, Value};

/// Tools whose results are never compressed (mirrors the Python
/// DEFAULT_EXCLUDE_TOOLS). This port keeps them verbatim even in lossless mode.
pub const EXCLUDE_TOOLS: &[&str] = &[
    "read",
    "glob",
    "grep",
    "write",
    "edit",
    "skill",
    "WebSearch",
    "WebFetch",
    "web_search",
    "web_fetch",
    "headroom_retrieve",
    "caveman_retrieve",
    "view",
    "read_file",
];

/// Gates and knobs (defaults mirror the Python CompressConfig /
/// ContentRouterConfig).
#[derive(Debug, Clone)]
pub struct RequestCompressConfig {
    /// Last N messages are never touched.
    pub protect_recent: usize,
    /// Leading messages assumed provider-prompt-cached; never touched.
    pub frozen_message_count: usize,
    /// Min chars of a tool result before compression is considered.
    pub min_chars_for_block_compression: usize,
    /// Min estimated tokens before compression is considered.
    pub min_tokens_to_compress: usize,
    /// Error-ish outputs up to this many chars stay verbatim.
    pub error_protection_max_chars: usize,
    /// TextCrusher target keep-ratio for plain text.
    pub plain_target_ratio: f64,
    /// Tool names whose exact outputs are never compressed.
    pub protect_tool_results: Vec<String>,
    /// Boolean env form: protect every exact-output tool result.
    pub protect_all_tool_results: bool,
    /// Lossless-only mode for gateway compression (no lossy transforms, no CCR markers).
    pub lossless: bool,
}

impl Default for RequestCompressConfig {
    fn default() -> Self {
        Self {
            protect_recent: 4,
            frozen_message_count: 0,
            min_chars_for_block_compression: 500,
            min_tokens_to_compress: 250,
            error_protection_max_chars: 8000,
            plain_target_ratio: 0.5,
            protect_tool_results: protected_tools_from_env().0,
            protect_all_tool_results: protected_tools_from_env().1,
            lossless: false,
        }
    }
}

fn protected_tools_from_env() -> (Vec<String>, bool) {
    let Ok(raw) = std::env::var("HEADROOM_PROTECT_TOOL_RESULTS") else {
        return (Vec::new(), false);
    };
    let trimmed = raw.trim();
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "all"
    ) {
        return (vec!["*".to_string()], true);
    }
    (
        trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        false,
    )
}

/// Which wire format the request body speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    Anthropic,
    OpenAi,
}

/// Summary of one compression pass (for stats + the savings ledger).
#[derive(Debug, Clone, Default)]
pub struct CompressionSummary {
    pub tokens_before: i64,
    pub tokens_after: i64,
    pub strategies: Vec<String>,
    pub ccr_hashes: Vec<String>,
}

impl CompressionSummary {
    pub(crate) fn markers_available(&self, store: Option<&CompressionStore>) -> bool {
        self.ccr_hashes.is_empty() || store.is_some_and(|s| s.all_live(&self.ccr_hashes))
    }

    pub fn tokens_saved(&self) -> i64 {
        (self.tokens_before - self.tokens_after).max(0)
    }
}

/// Outcome of compressing a request body.
pub enum CompressOutcome {
    /// Body unchanged (nothing to do, gated, or fail-open).
    Unchanged { reason: &'static str },
    /// Body rewritten: carries the full replacement body and the summary.
    Compressed {
        body: Value,
        summary: CompressionSummary,
    },
}

/// Errors are internal-only; callers map them to fail-open passthrough.
#[derive(Debug, thiserror::Error)]
pub enum CompressError {
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store: {0}")]
    Store(#[from] StoreError),
}

/// Compress one request body (either wire format). Fail-open: on error the
/// caller should forward the original bytes.
pub fn compress_request_body(
    body: &Value,
    format: WireFormat,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
) -> Result<CompressOutcome, CompressError> {
    compress_request_with_native(body, format, config, store, None)
}

pub(crate) fn compress_request_with_native(
    body: &Value,
    format: WireFormat,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
    native: Option<&Attempt>,
) -> Result<CompressOutcome, CompressError> {
    let original_messages = match body.get("messages") {
        Some(Value::Array(m)) => m,
        _ => {
            return Ok(CompressOutcome::Unchanged {
                reason: "no messages",
            })
        }
    };
    if original_messages.is_empty() {
        return Ok(CompressOutcome::Unchanged {
            reason: "empty messages",
        });
    }

    let counter = EstimatingTokenCounter::default();
    let query = extract_user_query(original_messages, format);
    let tool_names = collect_tool_names(original_messages, format);
    let tool_commands = collect_tool_commands(original_messages, format);

    let mut messages = original_messages.clone();
    let mut summary = CompressionSummary::default();
    let freeze = config.frozen_message_count.min(messages.len());
    let protect_from = messages.len().saturating_sub(config.protect_recent);

    let mut changed = false;
    for (message, original) in messages
        .iter_mut()
        .zip(original_messages)
        .take(protect_from)
        .skip(freeze)
    {
        // Only tool outputs are compressed on the request path (M1).
        if !is_tool_output(message, format) || !successful_tool_item(message) {
            continue;
        }
        let compressed = match format {
            WireFormat::Anthropic => compress_anthropic_message(
                message,
                &query,
                &tool_names,
                &tool_commands,
                config,
                (store, native),
                &mut summary,
            )?,
            WireFormat::OpenAi => {
                let tool_id = message.get("tool_call_id").and_then(Value::as_str);
                let tool_name = tool_id.and_then(|id| tool_names.get(id));
                if !successful_parts(message)
                    || native.is_some_and(|n| {
                        n.protects(message, tool_id, tool_name.map(String::as_str))
                    })
                    || is_tool_protected(
                        tool_name.map_or("", String::as_str),
                        tool_id,
                        &tool_commands,
                        config,
                    )
                {
                    continue;
                }
                let listing = config.lossless
                    && file_listing(
                        tool_name.map(String::as_str),
                        tool_id
                            .and_then(|id| tool_commands.get(id))
                            .map(String::as_str),
                    );
                compress_openai_tool_message(
                    message,
                    &query,
                    config,
                    listing,
                    (store, native),
                    &mut summary,
                )?
            }
        };
        if compressed {
            changed = true;
            summary.tokens_before += counter.count_message(original) as i64;
            summary.tokens_after += counter.count_message(message) as i64;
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
    // Inflation guard: never grow the request (byte-level, stricter than the
    // token estimate alone).
    if summary.tokens_after > summary.tokens_before {
        return Ok(CompressOutcome::Unchanged {
            reason: "inflation guard",
        });
    }
    let mut rewritten = body.clone();
    rewritten["messages"] = Value::Array(messages);
    Ok(CompressOutcome::Compressed {
        body: rewritten,
        summary,
    })
}

pub(crate) fn is_tool_protected(
    tool_name: &str,
    tool_id: Option<&str>,
    tool_commands: &HashMap<String, String>,
    config: &RequestCompressConfig,
) -> bool {
    config.protect_all_tool_results
        || EXCLUDE_TOOLS
            .iter()
            .any(|t| t.eq_ignore_ascii_case(tool_name))
        || config
            .protect_tool_results
            .iter()
            .any(|t| t == "*" || t.eq_ignore_ascii_case(tool_name))
        || headroom_core::content::is_file_read(
            tool_name,
            tool_id
                .and_then(|id| tool_commands.get(id))
                .map(String::as_str),
        )
}

// Preserve failed, incomplete and malformed results, including flags that
// cannot be interpreted as a boolean. Shared by the local and worker paths.
pub(crate) fn successful_tool_item(v: &Value) -> bool {
    v.is_object()
        && v.get("is_error").is_none_or(|flag| flag == false)
        && v.get("error").is_none_or(Value::is_null)
        && v.get("status").is_none_or(|s| s == "completed")
}

fn successful_parts(item: &Value) -> bool {
    item.get("content")
        .and_then(Value::as_array)
        .is_none_or(|parts| parts.iter().all(successful_tool_item))
}

/// Anthropic: compress the text inside unprotected tool_result content blocks.
fn compress_anthropic_message(
    message: &mut Value,
    query: &str,
    tool_names: &HashMap<String, String>,
    tool_commands: &HashMap<String, String>,
    config: &RequestCompressConfig,
    (store, native): (Option<&CompressionStore>, Option<&Attempt>),
    summary: &mut CompressionSummary,
) -> Result<bool, CompressError> {
    let Some(Value::Array(blocks)) = message.get_mut("content") else {
        return Ok(false);
    };
    let mut changed = false;
    for block in blocks.iter_mut() {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        // Error results stay verbatim (protect_error_outputs).
        if !successful_tool_item(block) || !successful_parts(block) {
            continue;
        }
        let tool_id = block.get("tool_use_id").and_then(Value::as_str);
        let tool_name = tool_id.and_then(|id| tool_names.get(id));
        if native.is_some_and(|n| n.protects(block, tool_id, tool_name.map(String::as_str)))
            || is_tool_protected(
                tool_name.map_or("", String::as_str),
                tool_id,
                tool_commands,
                config,
            )
        {
            continue;
        }
        let listing = config.lossless
            && file_listing(
                tool_name.map(String::as_str),
                tool_id
                    .and_then(|id| tool_commands.get(id))
                    .map(String::as_str),
            );
        match block.get_mut("content") {
            Some(Value::String(text)) => {
                if compress_tool_output(text, query, config, store, summary, native, listing)? {
                    changed = true;
                }
            }
            Some(Value::Array(inner)) => {
                for cell in inner.iter_mut() {
                    if cell.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(Value::String(text)) = cell.get_mut("text") {
                            if compress_tool_output(
                                text, query, config, store, summary, native, listing,
                            )? {
                                changed = true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(changed)
}

/// OpenAI: compress the content string of a role=tool message.
fn compress_openai_tool_message(
    message: &mut Value,
    query: &str,
    config: &RequestCompressConfig,
    listing: bool,
    (store, native): (Option<&CompressionStore>, Option<&Attempt>),
    summary: &mut CompressionSummary,
) -> Result<bool, CompressError> {
    match message.get_mut("content") {
        Some(Value::String(text)) => {
            compress_tool_output(text, query, config, store, summary, native, listing)
        }
        Some(Value::Array(parts)) => {
            let mut changed = false;
            for part in parts.iter_mut() {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(Value::String(text)) = part.get_mut("text") {
                        if compress_tool_output(
                            text, query, config, store, summary, native, listing,
                        )? {
                            changed = true;
                        }
                    }
                }
            }
            Ok(changed)
        }
        _ => Ok(false),
    }
}

/// Compress one tool-result text in place. Returns whether it changed.
pub(crate) fn compress_text_in_place(
    text: &mut String,
    query: &str,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
    summary: &mut CompressionSummary,
) -> Result<bool, CompressError> {
    compress_text_with_native(text, query, config, store, summary, None)
}

pub(crate) fn compress_text_with_native(
    text: &mut String,
    query: &str,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
    summary: &mut CompressionSummary,
    native: Option<&Attempt>,
) -> Result<bool, CompressError> {
    compress_tool_output(text, query, config, store, summary, native, false)
}

// Use only unambiguous, literal path-listing commands. A backslash in an
// arbitrary tool result might belong to source text or a regular expression.
fn file_listing(name: Option<&str>, command: Option<&str>) -> bool {
    if !name.is_some_and(|name| {
        ["bash", "shell", "shell_command", "exec_command"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
    }) {
        return false;
    }
    let Some(command) = command.filter(|s| s.len() <= 4096) else {
        return false;
    };
    if !command
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" ./_-".contains(&b))
    {
        return false;
    }
    let parts: Vec<_> = command.split_ascii_whitespace().collect();
    match parts.as_slice() {
        ["rg", "--files", paths @ ..]
        | ["git", "ls-files", paths @ ..]
        | ["ls", "-1", paths @ ..]
        | ["find", paths @ ..] => paths.iter().all(|path| !path.starts_with('-')),
        _ => false,
    }
}

fn folds_enabled(value: Option<&str>) -> bool {
    !matches!(
        value
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn compress_tool_output(
    text: &mut String,
    query: &str,
    config: &RequestCompressConfig,
    store: Option<&CompressionStore>,
    summary: &mut CompressionSummary,
    native: Option<&Attempt>,
    listing: bool,
) -> Result<bool, CompressError> {
    let original = text.clone();
    if original.len() < config.min_chars_for_block_compression {
        return Ok(false);
    }
    let counter = EstimatingTokenCounter::default();
    let original_tokens = counter.count_text(&original);
    if original_tokens < config.min_tokens_to_compress {
        return Ok(false);
    }
    // Error-looking output stays verbatim up to the protection cap.
    if looks_like_error(&original) && original.len() <= config.error_protection_max_chars {
        return Ok(false);
    }
    // Never recompress content that already carries a CCR marker.
    if headroom_core::ccr::contains_ccr_marker(&original) {
        return Ok(false);
    }
    let Some(kind) = detect_for_compression(&original) else {
        return Ok(false);
    };
    // Value parsing otherwise silently keeps only the last duplicate key.
    if kind == ContentType::JsonArray && !headroom_core::compaction::parses_faithfully(&original) {
        return Ok(false);
    }
    if config.lossless {
        if kind == ContentType::JsonArray {
            if let Some(compacted) = lossless_json_compaction(&original) {
                if compacted.len() < original.len() {
                    summary.strategies.push("smart_crusher:compaction".into());
                    *text = compacted;
                    return Ok(true);
                }
            }
        } else if folds_enabled(
            std::env::var("HEADROOM_LOSSLESS_COMPACTION")
                .ok()
                .as_deref(),
        ) {
            let format = match kind {
                ContentType::SearchResults => "search",
                ContentType::BuildOutput => "log",
                ContentType::StructuredConfig => "config",
                ContentType::PlainText if listing => "paths",
                ContentType::PlainText => "text",
                _ => return Ok(false),
            };
            // The core accepts only strictly smaller, byte-verified round trips.
            if let Some(fold) =
                headroom_core::pipeline::compact_lossless(&original, format, listing)
            {
                if counter.count_text(&fold.text) < original_tokens {
                    summary.strategies.push(fold.strategy.into());
                    *text = fold.text;
                    return Ok(true);
                }
            }
        }
        return Ok(false);
    }

    let compressed = match kind {
        ContentType::JsonArray => compress_json_array(&original, query, store, summary)?,
        ContentType::SearchResults => {
            let r = SearchCompressor::default().compress(&original, query, 1.0);
            // A search preview can omit matches without emitting a marker.
            // Only send a shorter result if the original is retrievable.
            let Some(key) = r.cache_key.as_deref() else {
                return Ok(false);
            };
            if r.compressed.len() >= original.len()
                || !stash(
                    store,
                    key,
                    &original,
                    &r.compressed,
                    "search_compressor",
                    summary,
                )
            {
                return Ok(false);
            }
            summary.strategies.push("search_compressor".into());
            r.compressed
        }
        ContentType::BuildOutput => {
            // A no-store log preview is lossy. Publish only a backed
            // marker, after saving the original under its SHA-256 key.
            let r = LogCompressor::default().compress_for_ccr(&original, query, 1.0);
            let Some(key) = r.cache_key.as_deref() else {
                return Ok(false);
            };
            if r.compressed.len() >= original.len()
                || !stash(
                    store,
                    key,
                    &original,
                    &r.compressed,
                    "log_compressor",
                    summary,
                )
            {
                return Ok(false);
            }
            summary.strategies.push("log_compressor".into());
            r.compressed
        }
        ContentType::GitDiff => {
            let r = DiffCompressor::default().compress_for_ccr(&original, query);
            if r.compressed.len() >= original.len() {
                return Ok(false);
            }
            if let Some(key) = r.cache_key.as_deref() {
                if !stash(
                    store,
                    key,
                    &original,
                    &r.compressed,
                    "diff_compressor",
                    summary,
                ) {
                    return Ok(false);
                }
            }
            summary.strategies.push("diff_compressor".into());
            r.compressed
        }
        // M1: conservative — unknown shapes keep their text.
        ContentType::Html
        | ContentType::Tabular
        | ContentType::StructuredConfig
        | ContentType::SourceCode => return Ok(false),
        ContentType::PlainText => {
            // Only emit a retrieval marker after the original is saved.
            let Some(store) = store else {
                return Ok(false);
            };
            if let Some(native) = native {
                let Some((marked, hash, strategy)) =
                    native.compress(&original, query, config.plain_target_ratio, store)
                else {
                    return Ok(false);
                };
                remember_ccr_hash(summary, &hash);
                summary.strategies.push(strategy.into());
                *text = marked;
                return Ok(true);
            }
            // Plain-looking prose may still contain an embedded record or
            // delimited block. Do not split those or a recovery request.
            if original.contains(['<', '{', '}', '[', ']', '\0'])
                || query.contains(['<', '\0'])
                || headroom_core::ccr::contains_ccr_marker(query)
                || query.contains("Retrieve full diff: hash=")
            {
                return Ok(false);
            }
            let r =
                TextCrusher::default().compress(&original, query, Some(config.plain_target_ratio));
            let hash = headroom_core::ccr::ccr_hash(&original);
            let marker = headroom_core::ccr::kompress_words_marker(
                original.split_whitespace().count(),
                r.compressed.split_whitespace().count(),
                original.matches('\n').count() + 1,
                &hash,
            );
            if r.compressed.len() + marker.len() >= original.len() {
                return Ok(false);
            }
            let marked = format!("{}{marker}", r.compressed);
            if counter.count_text(&marked) >= original_tokens {
                return Ok(false);
            }
            let Ok(stored_hash) = store.store_original(
                &original,
                &r.compressed,
                original_tokens as i64,
                counter.count_text(&r.compressed) as i64,
                None,
                Some("text_crusher"),
            ) else {
                return Ok(false);
            };
            if stored_hash != hash || !store.matches_original(&hash, &original) {
                return Ok(false);
            }
            remember_ccr_hash(summary, &stored_hash);
            summary.strategies.push("text_crusher".into());
            marked
        }
    };

    if compressed.len() >= original.len() {
        return Ok(false); // local inflation guard
    }
    *text = compressed;
    Ok(true)
}

/// JSON arrays: lossless compaction first, then lossy crush + CCR sentinel.
fn compress_json_array(
    original: &str,
    query: &str,
    store: Option<&CompressionStore>,
    summary: &mut CompressionSummary,
) -> Result<String, CompressError> {
    let parsed: Value = match serde_json::from_str(original.trim()) {
        Ok(v) => v,
        Err(_) => return Ok(original.to_string()),
    };
    let Value::Array(items) = &parsed else {
        return Ok(original.to_string());
    };

    // Lossless densification first (no CCR, byte-stable).
    if let Some(densified) = lossless_json_compaction(original) {
        summary.strategies.push("smart_crusher:compaction".into());
        return Ok(densified);
    }

    // Lossy statistical crush with CCR stash.
    let crusher = SmartCrusher::default();
    let result = crusher.crush_array(items, query, 1.0);
    if !result.was_modified {
        return Ok(original.to_string());
    }
    let compressed_json =
        serde_json::to_string(&result.compressed).unwrap_or_else(|_| original.to_string());
    if compressed_json.len() >= original.len() {
        return Ok(original.to_owned());
    }
    if let Some(key) = result.cache_key.as_deref() {
        let (Some(store), Some(leaves)) = (store, result.blob_originals()) else {
            return Ok(original.to_owned());
        };
        let mut keys = Vec::with_capacity(leaves.len() + 1);
        for (hash, value) in leaves {
            if store
                .store_original_with_hash(&hash, &value, None, Some("smart_crusher"))
                .is_err()
            {
                return Ok(original.to_owned());
            }
            keys.push(hash);
        }
        if store
            .store_original_with_hash(key, original, Some(&compressed_json), Some("smart_crusher"))
            .is_err()
        {
            return Ok(original.to_owned());
        }
        keys.push(key.to_owned());
        if !store.all_live(&keys) {
            return Ok(original.to_owned());
        }
        for key in keys {
            remember_ccr_hash(summary, &key);
        }
    }
    summary.strategies.push("smart_crusher".into());
    Ok(compressed_json)
}

fn remember_ccr_hash(summary: &mut CompressionSummary, hash: &str) {
    if !summary.ccr_hashes.iter().any(|known| known == hash) {
        summary.ccr_hashes.push(hash.to_string());
    }
}

fn lossless_json_compaction(original: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(original.trim()).ok()?;
    let Value::Array(items) = &parsed else {
        return None;
    };
    let densified = headroom_core::compaction::encode_compacted(items)?;
    if let Ok(wrapped) = serde_json::to_string(&densified) {
        if wrapped.len() < original.len() {
            return Some(wrapped);
        }
    }
    if densified.len() < original.len() {
        return Some(densified);
    }
    None
}

/// Persist a dropped original under its CCR hash (fail-open on store errors).
fn stash(
    store: Option<&CompressionStore>,
    key: &str,
    original: &str,
    compressed: &str,
    strategy: &str,
    summary: &mut CompressionSummary,
) -> bool {
    let Some(store) = store else { return false };
    let counter = EstimatingTokenCounter::default();
    let Ok(saved) = store.store_original(
        original,
        compressed,
        counter.count_text(original) as i64,
        counter.count_text(compressed) as i64,
        None,
        Some(strategy),
    ) else {
        return false;
    };
    if saved != key {
        return false;
    }
    remember_ccr_hash(summary, &saved);
    true
}

fn looks_like_error(text: &str) -> bool {
    let mut end = text.len().min(2000);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = &text[..end];
    head.to_lowercase().contains("error")
        || head.contains("Traceback")
        || head.contains("FAILED")
        || head.contains("panic:")
}

/// Extract the last user message text as the relevance query.
pub(crate) fn extract_user_query(messages: &[Value], format: WireFormat) -> String {
    for msg in messages.iter().rev() {
        let is_user = match format {
            WireFormat::Anthropic => msg.get("role") == Some(&json!("user")),
            WireFormat::OpenAi => msg.get("role") == Some(&json!("user")),
        };
        if !is_user {
            continue;
        }
        return match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
    }
    String::new()
}

/// tool_use_id / tool_call_id -> tool name, from assistant messages.
fn collect_tool_names(messages: &[Value], format: WireFormat) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for msg in messages {
        match format {
            WireFormat::Anthropic => {
                if let Some(Value::Array(blocks)) = msg.get("content") {
                    for b in blocks {
                        if b.get("type") == Some(&json!("tool_use")) {
                            if let (Some(id), Some(name)) = (
                                b.get("id").and_then(Value::as_str),
                                b.get("name").and_then(Value::as_str),
                            ) {
                                map.insert(id.to_string(), name.to_string());
                            }
                        }
                    }
                }
            }
            WireFormat::OpenAi => {
                if let Some(Value::Array(blocks)) = msg.get("content") {
                    for b in blocks {
                        if b.get("type") == Some(&json!("tool_call")) {
                            if let (Some(id), Some(func)) =
                                (b.get("id").and_then(Value::as_str), b.get("function"))
                            {
                                if let Some(name) = func.get("name").and_then(Value::as_str) {
                                    map.insert(id.to_string(), name.to_string());
                                }
                            }
                        }
                    }
                }
                // Real OpenAI wire shape: assistant.tool_calls is a top-level array.
                if let Some(Value::Array(calls)) = msg.get("tool_calls") {
                    for call in calls {
                        if let (Some(id), Some(func)) =
                            (call.get("id").and_then(Value::as_str), call.get("function"))
                        {
                            if let Some(name) = func.get("name").and_then(Value::as_str) {
                                map.insert(id.to_string(), name.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    map
}

fn collect_tool_commands(messages: &[Value], format: WireFormat) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for msg in messages {
        match format {
            WireFormat::Anthropic => {
                if let Some(Value::Array(blocks)) = msg.get("content") {
                    for block in blocks {
                        if block.get("type") == Some(&json!("tool_use")) {
                            if let (Some(id), Some(command)) = (
                                block.get("id").and_then(Value::as_str),
                                block
                                    .get("input")
                                    .and_then(|i| i.get("command").or_else(|| i.get("cmd")))
                                    .and_then(Value::as_str),
                            ) {
                                map.insert(id.to_string(), command.to_string());
                            }
                        }
                    }
                }
            }
            WireFormat::OpenAi => {
                if let Some(Value::Array(calls)) = msg.get("tool_calls") {
                    for call in calls {
                        if let (Some(id), Some(args)) = (
                            call.get("id").and_then(Value::as_str),
                            call.get("function")
                                .and_then(|f| f.get("arguments"))
                                .and_then(Value::as_str),
                        ) {
                            if let Ok(v) = serde_json::from_str::<Value>(args) {
                                if let Some(command) = v
                                    .get("command")
                                    .or_else(|| v.get("cmd"))
                                    .and_then(Value::as_str)
                                {
                                    map.insert(id.to_string(), command.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    map
}

fn is_tool_output(msg: &Value, format: WireFormat) -> bool {
    match format {
        WireFormat::Anthropic => {
            msg.get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                })
        }
        WireFormat::OpenAi => msg.get("role").and_then(Value::as_str) == Some("tool"),
    }
}

// Re-export for callers that need the raw hash helper.
pub use headroom_core::ccr::ccr_hash as hash_of;

/// Remove provider output-only `fallback` blocks from message arrays (#151).
/// Returns Some(rewritten_body) only when at least one block was removed, so
/// callers can preserve byte-faithful passthrough for ordinary requests.
pub fn strip_fallback_blocks(body: &Value) -> Option<Value> {
    let Some(Value::Array(messages)) = body.get("messages") else {
        return None;
    };
    let mut rewritten_messages = Vec::with_capacity(messages.len());
    let mut changed = false;
    for message in messages {
        let mut message = message.clone();
        if let Some(Value::Array(blocks)) = message.get_mut("content") {
            let before = blocks.len();
            blocks.retain(|block| block.get("type").and_then(Value::as_str) != Some("fallback"));
            if blocks.len() != before {
                changed = true;
                if blocks.is_empty() {
                    blocks.push(json!({"type":"text","text":"[fallback omitted]"}));
                }
            }
        }
        rewritten_messages.push(message);
    }
    if !changed {
        return None;
    }
    let mut rewritten = body.clone();
    rewritten["messages"] = Value::Array(rewritten_messages);
    Some(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anthropic_tool_result(text: &str, idx_from_end: usize, total: usize) -> Value {
        let mut messages = Vec::new();
        messages.push(json!({"role": "user", "content": "please summarize"}));
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "tu_1", "name": "Bash", "input": {}}
        ]}));
        let mut tool_msg = json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "tu_1", "content": text}
        ]});
        for _ in 0..(total - idx_from_end - 1) {
            messages.push(json!({"role": "assistant", "content": "ok"}));
        }
        messages.push(tool_msg.take());
        json!({"model": "claude-sonnet-4-5", "messages": messages})
    }

    #[test]
    fn small_tool_result_untouched() {
        let body = anthropic_tool_result("short output", 0, 1);
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &RequestCompressConfig::default(),
            None,
        )
        .unwrap();
        match out {
            CompressOutcome::Unchanged { reason } => {
                assert_eq!(reason, "no compressible content");
            }
            _ => panic!("expected unchanged"),
        }
    }

    #[test]
    fn protected_recent_tail_untouched() {
        // A huge tool result sitting inside the last 4 messages is protected.
        let big = "error: something failed\n".repeat(200);
        let body = anthropic_tool_result(&big, 0, 1);
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &RequestCompressConfig::default(),
            None,
        )
        .unwrap();
        assert!(matches!(out, CompressOutcome::Unchanged { .. }));
    }

    #[test]
    fn excluded_tool_never_compressed() {
        let big = "line of log output\n".repeat(200);
        let mut body = anthropic_tool_result(&big, 3, 8);
        // Rename the tool to Grep (excluded).
        body["messages"][1]["content"][0]["name"] = json!("Grep");
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &RequestCompressConfig::default(),
            None,
        )
        .unwrap();
        assert!(matches!(out, CompressOutcome::Unchanged { .. }));
    }

    #[test]
    fn error_output_protected_verbatim() {
        let err = "Traceback (most recent call last):\n  boom\n".repeat(60);
        assert!(err.len() <= 8000);
        let body = anthropic_tool_result(&err, 3, 8);
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &RequestCompressConfig::default(),
            None,
        )
        .unwrap();
        assert!(matches!(out, CompressOutcome::Unchanged { .. }));
    }

    #[test]
    fn openai_tool_message_shape() {
        let msg = json!({"role": "tool", "tool_call_id": "call_1", "content": "x"});
        assert!(is_tool_output(&msg, WireFormat::OpenAi));
    }

    #[test]
    fn query_extraction() {
        let msgs = vec![
            json!({"role": "user", "content": "first question"}),
            json!({"role": "assistant", "content": "answer"}),
            json!({"role": "user", "content": "find the failing test"}),
        ];
        assert_eq!(
            extract_user_query(&msgs, WireFormat::OpenAi),
            "find the failing test"
        );
    }

    #[test]
    fn fallback_blocks_are_stripped_and_empty_content_backfilled() {
        let body = json!({"messages":[
            {"role":"assistant","content":[{"type":"text","text":"kept"},{"type":"fallback","text":"refusal"}]},
            {"role":"assistant","content":[{"type":"fallback","text":"only"}]}
        ]});
        let out = strip_fallback_blocks(&body).unwrap();
        assert_eq!(out["messages"][0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(
            out["messages"][1]["content"][0]["text"],
            json!("[fallback omitted]")
        );
        assert!(
            strip_fallback_blocks(&json!({"messages":[{"role":"user","content":"x"}]})).is_none()
        );
    }

    #[test]
    fn protected_bash_read_command_is_not_compressed() {
        let big = "warning: ordinary compiler output
"
        .repeat(100);
        let mut body = anthropic_tool_result(&big, 3, 8);
        body["messages"][1]["content"][0]["input"] = json!({"command":"git show HEAD:src/main.rs"});
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &RequestCompressConfig::default(),
            None,
        )
        .unwrap();
        assert!(matches!(out, CompressOutcome::Unchanged { .. }));
    }

    #[test]
    fn protect_all_tool_results_skips_compression() {
        let big = "warning: ordinary compiler output
"
        .repeat(100);
        let body = anthropic_tool_result(&big, 3, 8);
        let cfg = RequestCompressConfig {
            protect_all_tool_results: true,
            ..Default::default()
        };
        let out = compress_request_body(&body, WireFormat::Anthropic, &cfg, None).unwrap();
        assert!(matches!(out, CompressOutcome::Unchanged { .. }));
    }

    #[test]
    fn openai_top_level_tool_calls_provide_names_and_commands() {
        let messages = vec![
            json!({"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"Bash","arguments":"{\"command\":\"sed -n '1,5p' src.rs\"}"}}]} ),
        ];
        let names = collect_tool_names(&messages, WireFormat::OpenAi);
        let commands = collect_tool_commands(&messages, WireFormat::OpenAi);
        assert_eq!(names.get("call_1").map(String::as_str), Some("Bash"));
        assert!(commands
            .get("call_1")
            .map(|c| headroom_core::content::is_protected_tool_command(c))
            .unwrap_or(false));
    }

    #[test]
    fn lossless_fold_kill_switch_and_file_listing_evidence() {
        for value in ["0", "FALSE", " Off ", "No"] {
            assert!(!folds_enabled(Some(value)));
        }
        assert!(folds_enabled(None));
        assert!(folds_enabled(Some("true")));
        for command in ["git ls-files", "rg --files src/", "ls -1", "find ."] {
            assert!(file_listing(Some("Bash"), Some(command)));
            assert!(!file_listing(Some("other"), Some(command)));
        }
        for command in [
            "git ls-files | xargs cat",
            "find . -exec cat",
            "rg --files && cat file",
            "rg --files\ncat file",
            "rg --files --help",
            "echo rg --files",
            "ls -10",
        ] {
            assert!(!file_listing(Some("shell"), Some(command)));
        }
    }

    #[test]
    fn lossless_folds_never_trump_protected_tools_or_change_non_listing_paths() {
        let config = RequestCompressConfig {
            lossless: true,
            ..compression_test_config()
        };
        let paths = (0..60)
            .map(|n| format!("src/very-long-common-path/file-{n}.rs\n"))
            .collect::<String>();
        for (name, command, expected) in [
            ("Bash", "rg --files", true),
            ("Read", "rg --files", false),
            ("Bash", "rg --files && cat file", false),
            ("Bash", "echo text", false),
        ] {
            let mut body = compressible_anthropic_tool_body(&paths);
            body["messages"][1]["content"][0]["name"] = json!(name);
            body["messages"][1]["content"][0]["input"] = json!({"command":command});
            let result =
                compress_request_body(&body, WireFormat::Anthropic, &config, None).unwrap();
            assert_eq!(
                matches!(&result, CompressOutcome::Compressed { .. }),
                expected,
                "{command}"
            );
            if let CompressOutcome::Compressed { body, summary } = result {
                assert_eq!(summary.strategies, ["path_heading"]);
                assert!(summary.ccr_hashes.is_empty());
                let output = body["messages"][2]["content"][0]["content"]
                    .as_str()
                    .unwrap();
                assert_eq!(
                    headroom_core::pipeline::LosslessCodec::PathHeading { backslash: false }
                        .expand(output, paths.len()),
                    Some(paths.clone())
                );
            }
        }
    }

    #[test]
    fn lossless_mode_compacts_json_without_ccr() {
        let rows: Vec<Value> = (0..80)
            .map(|i| json!({"id":i,"name":"same shape","value":i*2}))
            .collect();
        let text = serde_json::to_string_pretty(&rows).unwrap();
        let body = anthropic_tool_result(&text, 3, 8);
        let cfg = RequestCompressConfig {
            lossless: true,
            min_tokens_to_compress: 1,
            protect_recent: 0,
            ..Default::default()
        };
        let out = compress_request_body(&body, WireFormat::Anthropic, &cfg, None).unwrap();
        match out {
            CompressOutcome::Compressed { body, summary } => {
                let text = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|m| {
                        m["content"]
                            .as_array()?
                            .iter()
                            .find_map(|b| b["content"].as_str())
                    })
                    .unwrap();
                assert!(!text.contains("<<ccr:"));
                assert!(!text.contains("Retrieve original"));
                assert!(summary.ccr_hashes.is_empty());
            }
            _ => panic!("expected lossless compression"),
        }
    }

    fn compressible_anthropic_tool_body(text: &str) -> Value {
        json!({
            "model": "claude-sonnet-4-5",
            "messages": [
                {"role": "user", "content": "please summarize"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_1", "name": "custom_tool", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": text}
                ]},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "next"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "final"}
            ]
        })
    }

    fn compression_test_config() -> RequestCompressConfig {
        RequestCompressConfig {
            min_tokens_to_compress: 1,
            ..Default::default()
        }
    }

    #[test]
    fn claude_code_web_tool_results_never_compressed() {
        let rows: Vec<Value> = (0..80)
            .map(|i| json!({"id": i, "title": "same shape", "url": format!("https://example.com/{i}")}))
            .collect();
        let text = serde_json::to_string_pretty(&rows).unwrap();
        let body = compressible_anthropic_tool_body(&text);
        // Control: the same result from a non-excluded tool passes every gate.
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &compression_test_config(),
            None,
        )
        .unwrap();
        assert!(matches!(out, CompressOutcome::Compressed { .. }));

        let compressed: Vec<&str> = ["WebFetch", "WebSearch"]
            .into_iter()
            .filter(|name| {
                let mut body = body.clone();
                body["messages"][1]["content"][0]["name"] = json!(name);
                let out = compress_request_body(
                    &body,
                    WireFormat::Anthropic,
                    &compression_test_config(),
                    None,
                )
                .unwrap();
                matches!(out, CompressOutcome::Compressed { .. })
            })
            .collect();
        assert!(compressed.is_empty(), "compressed: {compressed:?}");
    }

    #[test]
    fn parallel_anthropic_tool_results_respect_each_tools_protection() {
        let rows: Vec<Value> = (0..80)
            .map(|i| json!({"id": i, "name": "same shape", "value": i * 2}))
            .collect();
        let text = serde_json::to_string_pretty(&rows).unwrap();
        for (tool, input, protected_index) in [
            ("WebFetch", json!({}), 1),
            ("WebFetch", json!({}), 0),
            ("Bash", json!({"command": "sed -n '1,120p' report.txt"}), 1),
            (
                "Bash",
                json!({"command": "git cat-file -p HEAD:report.txt"}),
                1,
            ),
        ] {
            let mut body = compressible_anthropic_tool_body(&text);
            body["messages"][1]["content"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type": "tool_use", "id": "tu_2", "name": tool, "input": input}));
            let protected_block =
                json!({"type": "tool_result", "tool_use_id": "tu_2", "content": text});
            body["messages"][2]["content"]
                .as_array_mut()
                .unwrap()
                .insert(protected_index, protected_block.clone());

            let out = compress_request_body(
                &body,
                WireFormat::Anthropic,
                &compression_test_config(),
                None,
            )
            .unwrap();
            let CompressOutcome::Compressed { body, .. } = out else {
                panic!("expected custom tool compression with {tool} at index {protected_index}");
            };
            let blocks = body["messages"][2]["content"].as_array().unwrap();
            assert!(
                blocks[protected_index] == protected_block,
                "rewrote the {tool} result at index {protected_index}"
            );
            let custom = &blocks[1 - protected_index];
            assert_eq!(custom["tool_use_id"], "tu_1");
            assert!(custom["content"].as_str().unwrap().len() < text.len());
        }
    }

    #[test]
    fn multibyte_cjk_at_error_probe_boundary_does_not_panic() {
        let cjk = "あ".repeat(1000);
        assert!(cjk.len() > 2000);
        assert!(!cjk.is_char_boundary(2000));
        assert!(!looks_like_error(&cjk));

        let body = compressible_anthropic_tool_body(&cjk);
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &compression_test_config(),
            None,
        );
        assert!(out.is_ok());
    }

    fn find_ccr_marker(value: &Value) -> Option<&str> {
        match value {
            Value::String(s) if s.starts_with("<<ccr:") => Some(s),
            Value::Array(items) => items.iter().find_map(find_ccr_marker),
            Value::Object(map) => map.values().find_map(find_ccr_marker),
            _ => None,
        }
    }

    #[test]
    fn smart_crusher_blob_marker_retrieves_exact_original_leaf() {
        let blob = "Abc123+/".repeat(150);
        let rows = vec![
            json!({"id": 0, "msg": "plain object zero"}),
            json!({"id": 1, "msg": "plain object one"}),
            json!({"id": 2, "msg": "plain object two"}),
            json!({"id": 3, "msg": "plain object three"}),
            json!({"id": 4, "payload": blob.clone()}),
            Value::String("plain scalar for mixing".to_string()),
        ];
        let array_text = serde_json::to_string(&rows).unwrap();
        let body = compressible_anthropic_tool_body(&array_text);
        let store = CompressionStore::open_memory().unwrap();
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &compression_test_config(),
            Some(&store),
        )
        .unwrap();
        let CompressOutcome::Compressed { body, summary } = out else {
            panic!("expected opaque blob compression");
        };
        assert!(!summary.ccr_hashes.is_empty());
        let compressed_text = body["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        let compressed_json: Value = serde_json::from_str(compressed_text).unwrap();
        let marker =
            find_ccr_marker(&compressed_json).expect("compressed array contains blob marker");
        let hash = headroom_core::ccr::extract_ccr_hash(marker).unwrap();
        match store.retrieve_outcome(&hash) {
            headroom_store::retrieve::RetrieveOutcome::Found(entry) => {
                assert_eq!(entry.original_content, blob);
            }
            other => panic!("blob marker did not resolve: {other:?}"),
        }

        let array_hash = headroom_core::ccr::ccr_hash12(&array_text);
        match store.retrieve_outcome(&array_hash) {
            headroom_store::retrieve::RetrieveOutcome::Found(entry) => {
                assert_eq!(entry.original_content, array_text);
            }
            other => panic!("array cache key did not resolve: {other:?}"),
        }
    }

    fn compressible_prose() -> String {
        let prose: String = (0..40)
            .map(|i| {
                format!(
                    "Paragraph {i} explains how the quarterly roadmap item {i} moves \
                     through design review and rollout planning. "
                )
            })
            .collect();
        assert_eq!(detect_for_compression(&prose), Some(ContentType::PlainText));
        prose
    }

    #[test]
    fn two_record_results_must_roundtrip_if_compacted() {
        let prose = compressible_prose();
        let rows = vec![
            json!({"status":"pending","items":prose}),
            json!({"status":"paid","items":prose}),
        ];
        let mut text = serde_json::to_string(&rows).unwrap();
        let mut summary = CompressionSummary::default();
        assert!(compress_text_in_place(
            &mut text,
            "",
            &compression_test_config(),
            None,
            &mut summary,
        )
        .unwrap());
        assert_eq!(summary.strategies, ["smart_crusher:compaction"]);
        assert!(summary.ccr_hashes.is_empty());
        assert!(headroom_core::compaction::verify::decodes_to(&text, &rows));
    }

    #[test]
    fn structured_prose_is_not_a_text_crusher_input_on_either_wire() {
        let prose = compressible_prose();
        let rows = json!([{"id":1,"notes":prose},{"id":2,"status":"shipped"}]);
        let object = json!({"records":rows,"count":2}).to_string();
        let stream = format!("{}\n{}", rows[0], rows[1]);
        let store = CompressionStore::open_memory().unwrap();
        let config = compression_test_config();
        for input in [
            object.clone(),
            stream,
            rows.to_string(),
            format!("Exit code: 0\n{rows}"),
            format!("{prose}\n{rows}\n{prose}"),
            object[..object.len() - 3].to_owned(),
        ] {
            let anthropic = compressible_anthropic_tool_body(&input);
            let mut openai = anthropic.clone();
            openai["messages"][1] = json!({"role":"assistant","tool_calls":[
                {"id":"tu_1","type":"function","function":{"name":"custom_tool","arguments":"{}"}}
            ]});
            openai["messages"][2] = json!({"role":"tool","tool_call_id":"tu_1","content":input});
            for (format, body) in [
                (WireFormat::Anthropic, anthropic),
                (WireFormat::OpenAi, openai),
            ] {
                let result = compress_request_body(&body, format, &config, Some(&store)).unwrap();
                assert!(matches!(result, CompressOutcome::Unchanged { .. }));
            }
        }
    }

    #[test]
    fn plain_text_crush_marks_and_stashes_original() {
        let prose = compressible_prose();
        let body = compressible_anthropic_tool_body(&prose);
        let store = CompressionStore::open_memory().unwrap();
        let out = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &compression_test_config(),
            Some(&store),
        )
        .unwrap();
        let CompressOutcome::Compressed { body, summary } = out else {
            panic!("expected plain text to be crushed");
        };
        assert_eq!(summary.strategies, vec!["text_crusher".to_string()]);
        let text = body["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(text.len() < prose.len());
        assert!(
            text.contains("Retrieve more: hash="),
            "crushed plain text ({} of {} bytes) carries no retrieval marker",
            text.len(),
            prose.len()
        );
        let hash = headroom_core::ccr::extract_ccr_hash(text).unwrap();
        assert_eq!(summary.ccr_hashes, vec![hash.clone()]);
        match store.retrieve_outcome(&hash) {
            headroom_store::retrieve::RetrieveOutcome::Found(entry) => {
                assert_eq!(entry.original_content, prose);
            }
            other => panic!("text marker did not resolve: {other:?}"),
        }
    }

    fn assert_plain_text_fails_open(prose: &str, store: Option<&CompressionStore>) {
        let config = compression_test_config();
        let body = compressible_anthropic_tool_body(prose);
        let out = compress_request_body(&body, WireFormat::Anthropic, &config, store).unwrap();
        assert!(matches!(out, CompressOutcome::Unchanged { .. }));

        let mut text = prose.to_owned();
        let mut summary = CompressionSummary::default();
        assert!(!compress_text_in_place(&mut text, "", &config, store, &mut summary).unwrap());
        assert_eq!(text, prose);
        assert!(summary.ccr_hashes.is_empty());
    }

    #[test]
    fn release_046_prose_ratio_affects_the_selected_and_stored_body() {
        let prose = compressible_prose();
        let mut lengths = Vec::new();
        for ratio in [0.2, 0.8] {
            let store = CompressionStore::open_memory().unwrap();
            let cfg = RequestCompressConfig {
                plain_target_ratio: ratio,
                ..compression_test_config()
            };
            let mut summary = CompressionSummary::default();
            let mut marked = prose.clone();
            assert!(
                compress_text_in_place(&mut marked, "", &cfg, Some(&store), &mut summary).unwrap()
            );
            assert_eq!(summary.strategies, ["text_crusher"]);
            let key = headroom_core::ccr::ccr_hash(&prose);
            assert_eq!(summary.ccr_hashes, [key.clone()]);
            let saved = store.retrieve(&key).unwrap();
            assert_eq!(saved.original_content, prose);
            assert_eq!(saved.retrieval_count, 1);
            assert!(marked.starts_with(&saved.compressed_content));
            assert!(marked.ends_with(&format!("Retrieve more: hash={key}]")));
            lengths.push(saved.compressed_content.len());
        }
        assert!(lengths[0] < lengths[1]);
    }

    #[test]
    fn release_046_incomplete_or_ambiguous_outputs_stay_intact() {
        let store = CompressionStore::open_memory().unwrap();
        let prose = compressible_prose();
        let config = compression_test_config();
        for (key, value) in [
            ("status", json!("failed")),
            ("status", json!({"state":"completed"})),
            ("is_error", json!(true)),
            ("is_error", json!("false")),
            ("error", json!({"message":"incomplete"})),
        ] {
            for nested in [false, true] {
                let mut openai = compressible_anthropic_tool_body(&prose);
                let mut anthropic = openai.clone();
                let mut content = json!([{"type":"text","text":prose}]);
                if nested {
                    content[0][key] = value.clone();
                }
                openai["messages"][1] = json!({"role":"assistant","tool_calls":[
                    {"id":"tu_1","type":"function","function":{"name":"custom_tool","arguments":"{}"}}
                ]});
                openai["messages"][2] =
                    json!({"role":"tool","tool_call_id":"tu_1","content":content});
                anthropic["messages"][2]["content"][0]["content"] = content;
                if !nested {
                    openai["messages"][2][key] = value.clone();
                    anthropic["messages"][2]["content"][0][key] = value.clone();
                }
                for (format, body) in [
                    (WireFormat::OpenAi, openai),
                    (WireFormat::Anthropic, anthropic),
                ] {
                    let result =
                        compress_request_body(&body, format, &config, Some(&store)).unwrap();
                    assert!(matches!(result, CompressOutcome::Unchanged { .. }));
                }
            }
        }
        assert!(store
            .retrieve(&headroom_core::ccr::ccr_hash(&prose))
            .is_none());
    }

    #[test]
    fn release_046_prose_preserves_embedded_records_and_tags() {
        let store = CompressionStore::open_memory().unwrap();
        let prose = compressible_prose();
        for suffix in [
            " <protected>opaque</protected>",
            r#" {"status":"delivered"}"#,
            " \0",
        ] {
            assert_plain_text_fails_open(&format!("{prose}{suffix}"), Some(&store));
        }
    }

    #[test]
    fn plain_text_fails_open_when_store_is_absent() {
        assert_plain_text_fails_open(&compressible_prose(), None);
    }

    #[cfg(unix)]
    #[test]
    fn plain_text_fails_open_when_store_write_fails() {
        struct TempDirectory(std::path::PathBuf);
        impl Drop for TempDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("headroom-ccr-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let dir = TempDirectory(dir.canonicalize().unwrap());

        // The dotfile VFS uses a rollback journal. Block journal creation
        // after opening the store, regardless of the test process's permissions.
        let url = url::Url::from_file_path(dir.0.join("ccr.db")).unwrap();
        // Encode slashes so StoreConfig sees the URI as a single path component.
        let path = format!("file:{}?vfs=unix-dotfile", url.path().replace('/', "%2F"));
        let store = CompressionStore::open(&headroom_store::ccr::StoreConfig {
            path: Some(path.into()),
            ..Default::default()
        })
        .unwrap();
        std::fs::create_dir(dir.0.join("ccr.db-journal")).unwrap();
        let prose = compressible_prose();
        assert!(matches!(
            store.store_original(&prose, "preview", 100, 10, None, Some("text_crusher")),
            Err(StoreError::Sqlite(_))
        ));

        assert_plain_text_fails_open(&prose, Some(&store));
        assert_marked_outputs_fail_open(Some(&store));
    }

    #[test]
    fn release_046_lossless_mode_refuses_duplicate_keys_and_dotted_collision() {
        for row in [
            r#"{"x":1,"\u0078":2,"name":"same shape"}"#,
            r#"{"x.y":1,"x":{"y":2},"name":"same shape"}"#,
        ] {
            let text = format!("[{}]", vec![row; 60].join(","));
            let mut cfg = compression_test_config();
            cfg.lossless = true;
            let mut candidate = text.clone();
            let mut summary = CompressionSummary::default();
            assert!(!compress_text_in_place(&mut candidate, "", &cfg, None, &mut summary).unwrap());
            assert_eq!(candidate, text);
            assert!(summary.strategies.is_empty());
        }
    }

    fn search_output(rows: usize) -> String {
        let context = "chapter title and description ".repeat(8);
        (1..=rows)
            .map(|i| format!("docs/index.md:{i}:Chapter {i} {context}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn search_preview_without_a_marker_preserves_every_match() {
        let cfg = RequestCompressConfig {
            protect_all_tool_results: false,
            protect_tool_results: Vec::new(),
            ..Default::default()
        };
        let store = CompressionStore::open_memory().unwrap();
        for rows in [6, 9] {
            let original = search_output(rows);
            assert!(original.len() >= cfg.min_chars_for_block_compression);
            let tokens = EstimatingTokenCounter::default().count_text(&original);
            assert!(tokens >= cfg.min_tokens_to_compress);
            assert_eq!(detect_for_compression(&original), Some(ContentType::SearchResults));
            let preview = SearchCompressor::default().compress(&original, "final", 1.0);
            assert!(preview.compressed.len() < original.len());
            assert!(preview.compressed_match_count < preview.original_match_count);
            assert!(preview.cache_key.is_none());

            let body = compressible_anthropic_tool_body(&original);
            for storage in [None, Some(&store)] {
                let result =
                    compress_request_body(&body, WireFormat::Anthropic, &cfg, storage).unwrap();
                assert!(matches!(result, CompressOutcome::Unchanged { .. }));
                let mut text = original.clone();
                let mut summary = CompressionSummary::default();
                assert!(!compress_text_in_place(&mut text, "final", &cfg, storage, &mut summary)
                    .unwrap());
                assert_eq!(text, original);
                assert!(summary.ccr_hashes.is_empty());
                assert!(summary.strategies.is_empty());
            }
        }
        assert!(store.is_empty().unwrap());
    }

    #[test]
    fn search_marker_requires_a_stored_original() {
        let cfg = RequestCompressConfig {
            protect_all_tool_results: false,
            protect_tool_results: Vec::new(),
            ..Default::default()
        };
        let original = search_output(10);
        let body = compressible_anthropic_tool_body(&original);
        let result = compress_request_body(&body, WireFormat::Anthropic, &cfg, None).unwrap();
        assert!(matches!(result, CompressOutcome::Unchanged { .. }));

        let store = CompressionStore::open_memory().unwrap();
        let result =
            compress_request_body(&body, WireFormat::Anthropic, &cfg, Some(&store)).unwrap();
        let CompressOutcome::Compressed { body, summary } = result else {
            panic!("expected recoverable search compression");
        };
        let text = body["messages"][2]["content"][0]["content"].as_str().unwrap();
        assert!(text.len() < original.len());
        let key = headroom_core::ccr::extract_ccr_hash(text).unwrap();
        assert_eq!(key, headroom_core::ccr::ccr_hash(&original));
        assert_eq!(summary.ccr_hashes, vec![key.clone()]);
        assert_eq!(summary.strategies, vec!["search_compressor".to_string()]);
        assert_eq!(store.retrieve(&key).unwrap().original_content, original);
    }

    #[test]
    fn search_mixed_endings_round_trip_on_both_wire_formats() {
        let cfg = RequestCompressConfig {
            protect_all_tool_results: false,
            protect_tool_results: Vec::new(),
            ..Default::default()
        };
        let mut original = String::new();
        for (i, row) in search_output(12).lines().enumerate() {
            original.push_str(row);
            original.push_str(if i % 2 == 0 { "章末 \t\r\n" } else { "章末 \t\n" });
        }
        let anthropic = compressible_anthropic_tool_body(&original);
        let mut openai = anthropic.clone();
        openai["messages"][1] = json!({"role":"assistant","tool_calls":[
            {"id":"tu_1","type":"function","function":{"name":"custom_tool","arguments":"{}"}}
        ]});
        openai["messages"][2] =
            json!({"role":"tool","tool_call_id":"tu_1","content":original});
        for (format, input) in [
            (WireFormat::Anthropic, anthropic),
            (WireFormat::OpenAi, openai),
        ] {
            let store = CompressionStore::open_memory().unwrap();
            let result = compress_request_body(&input, format, &cfg, Some(&store)).unwrap();
            let CompressOutcome::Compressed { body, summary } = result else {
                panic!("expected search compression");
            };
            let content = &body["messages"][2]["content"];
            let preview = match format {
                WireFormat::Anthropic => content[0]["content"].as_str().unwrap(),
                WireFormat::OpenAi => content.as_str().unwrap(),
            };
            let rows: Vec<_> = original.split_inclusive('\n').collect();
            let kept = [rows[0], rows[1], rows[2], rows[3], rows[11]].concat();
            assert!(preview.starts_with(&kept));
            let key = headroom_core::ccr::ccr_hash(&original);
            assert_eq!(headroom_core::ccr::extract_ccr_hash(preview), Some(key.clone()));
            assert_eq!(summary.ccr_hashes, [key.clone()]);
            assert!(summary.tokens_saved() > 0);
            let saved = store.retrieve(&key).unwrap();
            assert_eq!(saved.original_content.as_bytes(), original.as_bytes());
            assert_eq!(saved.compressed_content, preview);
        }
    }

    fn assert_marked_outputs_fail_open(store: Option<&CompressionStore>) {
        let rows = json!([1, 2, 3, 4, 5, "Abc123+/".repeat(200)]);
        let log = (0..300)
            .map(|i| format!("warning: unused variable v{i} in module_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        for original in [rows.to_string(), log] {
            let mut text = original.clone();
            let mut summary = CompressionSummary::default();
            let changed = compress_text_in_place(
                &mut text,
                "",
                &compression_test_config(),
                store,
                &mut summary,
            )
            .unwrap();
            assert!(!changed, "must not trade data for an unresolvable marker");
            assert_eq!(text, original);
            assert!(summary.ccr_hashes.is_empty());
            assert!(summary.strategies.is_empty());
        }
    }

    #[test]
    fn release_046_never_publish_markers_without_a_store() {
        assert_marked_outputs_fail_open(None);
    }

    #[test]
    fn release_046_abandon_compression_if_later_writes_evict_a_marker() {
        let mut body = compressible_anthropic_tool_body(&compressible_prose());
        let mut second = body["messages"][2].clone();
        second["content"][0]["content"] = json!(format!("Extra. {}", compressible_prose()));
        body["messages"].as_array_mut().unwrap().insert(3, second);
        let store = CompressionStore::open(&headroom_store::ccr::StoreConfig {
            path: Some(":memory:".into()),
            max_entries: 1,
            ..Default::default()
        })
        .unwrap();
        let result = compress_request_body(
            &body,
            WireFormat::Anthropic,
            &compression_test_config(),
            Some(&store),
        )
        .unwrap();
        assert!(matches!(result, CompressOutcome::Unchanged { .. }));
    }
}
