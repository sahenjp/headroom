//! MCP stdio server loop: reads JSON-RPC lines, dispatches the four tools.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::protocol::{
    tools_for, RpcRequest, RpcResponse, ToolDef, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR,
};

/// Dependencies the tools need (store + ledger), injected by the CLI.
pub struct McpContext {
    pub store: Option<headroom_store::ccr::CompressionStore>,
    pub ledger: headroom_store::ledger::SavingsLedger,
    /// Proxy URL for proxy-store fallback (M2: local only for now).
    pub proxy_url: String,
    /// Content-hash cache for headroom_read.
    pub read_cache: ReadCache,
}

/// path -> (content hash) cache for headroom_read (last write wins).
#[derive(Default)]
pub struct ReadCache {
    inner: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl ReadCache {
    fn read(&self, path: &str, _hash: &str) -> Option<String> {
        self.inner.lock().unwrap().get(path).cloned()
    }

    fn write(&self, path: &str, hash: &str) {
        self.inner
            .lock()
            .unwrap()
            .insert(path.to_string(), hash.to_string());
    }
}

/// Run the stdio loop until EOF. Each line is one JSON-RPC message.
pub fn serve_stdio(ctx: McpContext) -> anyhow::Result<()> {
    // Orphaned stdio servers must not linger after their parent dies (#2185).
    #[cfg(all(unix, target_os = "linux"))]
    start_parent_death_watchdog();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = handle_raw_json(&ctx, &line) {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Parent PID from a `/proc/<pid>/stat` line (field 4). The comm field in
/// parentheses can itself contain spaces and parentheses, so parsing
/// resumes after the last `)`.
#[cfg(all(unix, target_os = "linux"))]
fn ppid_from_stat(stat: &str) -> Option<u32> {
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    fields.next()?; // field 3: state
    fields.next()?.parse().ok() // field 4: ppid
}

#[cfg(all(unix, target_os = "linux"))]
fn current_ppid() -> Option<u32> {
    ppid_from_stat(&std::fs::read_to_string("/proc/self/stat").ok()?)
}

/// Watchdog thread: poll the parent PID every 2 seconds and exit once the
/// process is reparented (ppid changed / became 1), i.e. the original
/// parent died (#2185). No new crate dependencies: reads /proc directly.
#[cfg(all(unix, target_os = "linux"))]
fn start_parent_death_watchdog() {
    let Some(initial_ppid) = current_ppid() else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("headroom-mcp-ppid-watchdog".to_string())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            match current_ppid() {
                Some(ppid) if ppid == initial_ppid => {}
                Some(_) => std::process::exit(0),
                // Transient /proc read failure: keep watching.
                None => {}
            }
        });
    if let Err(e) = spawned {
        eprintln!("headroom-mcp: parent-death watchdog not started ({e})");
    }
}

/// True when `HEADROOM_MCP_STATS` is set to a falsy value (#4954).
fn stats_disabled() -> bool {
    std::env::var("HEADROOM_MCP_STATS")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no" | "disabled"
            )
        })
        .unwrap_or(false)
}

// Keep the port's explicit opt-in. A label used for another boolean
// setting (e.g. "yes") must never silently grant file access.
fn read_enabled() -> bool {
    matches!(
        std::env::var("HEADROOM_MCP_READ").as_deref(),
        Ok("on" | "1")
    )
}

fn listed_tools() -> Vec<ToolDef> {
    let mut listed = tools_for(!stats_disabled());
    if !read_enabled() {
        listed.retain(|tool| tool.name != "headroom_read");
    }
    listed
}

/// Dispatch one already-decoded JSON-RPC request. Notifications return None.
pub fn handle_jsonrpc_value(ctx: &McpContext, req: RpcRequest) -> Option<RpcResponse> {
    if req.is_notification() {
        return None;
    }
    Some(dispatch(ctx, &req))
}

/// Handle one raw JSON-RPC payload (single object or batch array). Returns
/// None when the payload contains only notifications.
pub fn handle_raw_json(ctx: &McpContext, body: &str) -> Option<String> {
    let value: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => {
            return Some(response_string(RpcResponse::err(
                Value::Null,
                PARSE_ERROR,
                "invalid JSON-RPC request",
            )));
        }
    };

    if let Value::Array(items) = value {
        if items.is_empty() {
            return Some(response_string(RpcResponse::err(
                Value::Null,
                INVALID_REQUEST,
                "empty JSON-RPC batch",
            )));
        }
        let mut responses = Vec::new();
        for item in items {
            match serde_json::from_value::<RpcRequest>(item) {
                Ok(req) => {
                    if let Some(response) = handle_jsonrpc_value(ctx, req) {
                        responses.push(response);
                    }
                }
                Err(_) => responses.push(RpcResponse::err(
                    Value::Null,
                    INVALID_REQUEST,
                    "invalid JSON-RPC request",
                )),
            }
        }
        if responses.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&responses).expect("RpcResponse serialization is infallible"),
            )
        }
    } else {
        match serde_json::from_value::<RpcRequest>(value) {
            Ok(req) => handle_jsonrpc_value(ctx, req).map(response_string),
            Err(_) => Some(response_string(RpcResponse::err(
                Value::Null,
                INVALID_REQUEST,
                "invalid JSON-RPC request",
            ))),
        }
    }
}

fn response_string(response: RpcResponse) -> String {
    serde_json::to_string(&response).expect("RpcResponse serialization is infallible")
}

fn dispatch(ctx: &McpContext, req: &RpcRequest) -> RpcResponse {
    let id = req.id.clone().unwrap_or(Value::Null);
    match req.method.as_str() {
        "initialize" => RpcResponse::ok(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "headroom", "version": headroom_core::VERSION},
            }),
        ),
        "ping" => RpcResponse::ok(id, json!({})),
        "tools/list" => RpcResponse::ok(id, json!({"tools": listed_tools()})),
        "tools/call" => {
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = req.params.get("arguments").unwrap_or(&Value::Null);
            let result = call_tool(ctx, name, args);
            match result {
                Ok(text) => RpcResponse::ok(
                    id,
                    json!({
                        "content": [{"type": "text", "text": text}],
                        "isError": false,
                    }),
                ),
                Err(e) => {
                    // Tool-error text is itself JSON: build it with
                    // serde_json so messages containing quotes or
                    // punctuation never produce invalid JSON.
                    let text = json!({"error": e.to_string()}).to_string();
                    RpcResponse::ok(
                        id,
                        json!({
                            "content": [{"type": "text", "text": text}],
                            "isError": true,
                        }),
                    )
                }
            }
        }
        other => RpcResponse::err(id, METHOD_NOT_FOUND, format!("unknown method: {other}")),
    }
}

fn call_tool(ctx: &McpContext, name: &str, args: &Value) -> Result<String, anyhow::Error> {
    match name {
        "headroom_compress" => {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("missing required argument: content"))?;
            Ok(compress_tool(ctx, content))
        }
        "headroom_retrieve" => {
            let hash = args
                .get("hash")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("missing required argument: hash"))?;
            Ok(retrieve_tool(ctx, hash))
        }
        // v0.46.0's callback returns an "Unknown tool" text result for
        // hidden tools, without setting is_error. Deny before interpreting
        // any arguments, reading a path or consulting the savings ledger.
        "headroom_stats" if stats_disabled() => {
            Ok(r#"{"error": "Unknown tool: headroom_stats"}"#.to_owned())
        }
        "headroom_stats" => Ok(stats_tool(ctx)),
        "headroom_read" if !read_enabled() => {
            Ok(r#"{"error": "Unknown tool: headroom_read"}"#.to_owned())
        }
        "headroom_read" => {
            let file_path = args
                .get("file_path")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("missing required argument: file_path"))?;
            let fresh = args.get("fresh").and_then(Value::as_bool).unwrap_or(false);
            Ok(read_tool(ctx, file_path, fresh))
        }
        other => Err(anyhow::anyhow!("Unknown tool: {other}")),
    }
}

fn compress_tool(ctx: &McpContext, content: &str) -> String {
    use headroom_core::content::{detect_for_compression, ContentType};
    use headroom_core::tokens::EstimatingTokenCounter;
    use headroom_core::transforms::diff_compressor::DiffCompressor;
    use headroom_core::transforms::log_compressor::LogCompressor;
    use headroom_core::transforms::search_compressor::SearchCompressor;
    use headroom_core::transforms::smart_crusher::SmartCrusher;
    use headroom_core::transforms::text_crusher::TextCrusher;

    let counter = EstimatingTokenCounter::default();
    let tokens_before = counter.count_text(content) as i64;

    let unchanged = || {
        json!({
            "compressed": content,
            "hash": null,
            "original_tokens": tokens_before,
            "compressed_tokens": tokens_before,
            "tokens_saved": 0,
            "savings_percent": 0.0,
            "transforms": ["none"],
            "note": "No compression applied; original returned unchanged.",
        })
        .to_string()
    };
    if headroom_core::ccr::contains_ccr_marker(content) {
        return unchanged();
    }
    let mut originals = Vec::new();
    let mut array_key = None;
    let Some(kind) = detect_for_compression(content) else {
        return unchanged();
    };
    let (transforms, compressed) = match kind {
        ContentType::JsonArray => {
            if !headroom_core::compaction::parses_faithfully(content) {
                return unchanged();
            }
            let Ok(Value::Array(items)) = serde_json::from_str(content.trim()) else {
                return unchanged();
            };
            if let Some(densified) = headroom_core::compaction::encode_compacted(&items) {
                ("compaction".to_string(), densified)
            } else {
                let result = SmartCrusher::default().crush_array(&items, "", 1.0);
                if !result.was_modified {
                    return unchanged();
                }
                let Some(leaves) = result.blob_originals() else {
                    return unchanged();
                };
                originals = leaves;
                array_key = result.cache_key;
                ("smart_crusher".to_string(), result.compressed.to_string())
            }
        }
        ContentType::SearchResults => {
            let r = SearchCompressor::default().compress(content, "", 1.0);
            ("search_compressor".to_string(), r.compressed)
        }
        ContentType::BuildOutput => {
            let r = LogCompressor::default().compress_for_ccr(content, "", 1.0);
            ("log_compressor".to_string(), r.compressed)
        }
        ContentType::GitDiff => {
            let r = DiffCompressor::default().compress_for_ccr(content, "");
            ("diff_compressor".to_string(), r.compressed)
        }
        ContentType::PlainText => {
            let r = TextCrusher::default().compress(content, "", None);
            ("text_crusher".to_string(), r.compressed)
        }
        // Conservative: leave structured/unknown formats untouched.
        ContentType::Html
        | ContentType::Tabular
        | ContentType::StructuredConfig
        | ContentType::SourceCode => ("none".to_string(), content.to_string()),
    };

    // Only stash + report when something was actually saved.
    let tokens_after = counter.count_text(&compressed) as i64;
    if tokens_after >= tokens_before || compressed.len() >= content.len() {
        return unchanged();
    }

    // Each emitted hash must resolve to the actual original. SmartCrusher's
    // 12-hex-character key is computed on compact JSON and need not be a
    // prefix of the hash of the client's pretty-printed bytes.
    let hash = if let Some(store) = &ctx.store {
        let mut keys = Vec::new();
        for (key, value) in originals {
            if store
                .store_original_with_hash(&key, &value, None, Some("smart_crusher"))
                .is_err()
            {
                return unchanged();
            }
            keys.push(key);
        }
        if let Some(key) = array_key {
            if store
                .store_original_with_hash(&key, content, Some(&compressed), Some("smart_crusher"))
                .is_err()
            {
                return unchanged();
            }
            keys.push(key);
        }
        let Ok(saved) = store.store_original(
            content,
            &compressed,
            tokens_before,
            tokens_after,
            None,
            Some("mcp"),
        ) else {
            return unchanged();
        };
        keys.push(saved.clone());
        if !store.all_live(&keys) {
            return unchanged();
        }
        Some(saved)
    } else if transforms == "compaction" {
        None
    } else {
        return unchanged();
    };
    let note = if hash.is_some() {
        "Original stored. Use headroom_retrieve with the returned hash."
    } else {
        "Lossless compaction; no CCR entry created."
    };
    let savings_percent = if tokens_before > 0 {
        (1.0 - tokens_after as f64 / tokens_before as f64) * 100.0
    } else {
        0.0
    };
    // Record the MCP-source savings event.
    let event = headroom_store::ledger::SavingsEvent::new_proxy(
        "claude-sonnet-4-5-20250929",
        "mcp",
        tokens_before,
        tokens_after,
    );
    ctx.ledger.record(&event);

    json!({
        "compressed": compressed,
        "hash": hash,
        "original_tokens": tokens_before,
        "compressed_tokens": tokens_after,
        "tokens_saved": tokens_before - tokens_after,
        "savings_percent": (savings_percent * 10.0).round() / 10.0,
        "transforms": [transforms],
        "note": note,
    })
    .to_string()
}

/// Max file size headroom_read will load (#4525): keeps a rogue
/// `file_path` from OOM-ing the server with a huge file.
pub const READ_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// One error message for every confinement failure (path escapes the
/// workspace, dangling symlink, nonexistent target): callers learn nothing
/// about the filesystem outside the workspace root.
const CONFINEMENT_ERROR: &str = "file_path must resolve inside the workspace root (set HEADROOM_WORKSPACE_ROOT); absolute paths, traversal and out-of-workspace symlinks are rejected";

/// Expired-entry guidance shared by the local store and proxy retrieval
/// paths (#258): the original aged out of the TTL, so the model should
/// re-run the source command for fresh output.
const EXPIRED_GUIDANCE_MESSAGE: &str = "Original content expired (aged out of the CCR store). Re-run the source command or re-read the file to get fresh output.";

/// Workspace root for headroom_read: `HEADROOM_WORKSPACE_ROOT` if set,
/// else the current working directory.
fn workspace_root() -> PathBuf {
    std::env::var("HEADROOM_WORKSPACE_ROOT")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default()
}

/// Canonicalize `requested` (relative paths resolve against `root`) and
/// require the result to stay inside the canonical `root` (#4525).
/// Symlinks are resolved by canonicalize, so a link pointing outside the
/// workspace is rejected.
fn confined_path(root: &Path, requested: &str) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|_| CONFINEMENT_ERROR.to_string())?;
    let requested_path = Path::new(requested);
    let candidate = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        root.join(requested_path)
    };
    let canonical = candidate
        .canonicalize()
        .map_err(|_| CONFINEMENT_ERROR.to_string())?;
    if !canonical.starts_with(&root) {
        return Err(CONFINEMENT_ERROR.to_string());
    }
    Ok(canonical)
}

/// Confinement + size-capped file read for headroom_read.
fn read_file_confined(
    root: &Path,
    requested: &str,
    max_bytes: u64,
) -> Result<(PathBuf, String), String> {
    let path = confined_path(root, requested)?;
    let metadata = std::fs::metadata(&path).map_err(|e| format!("read failed: {e}"))?;
    if metadata.len() > max_bytes {
        return Err(format!(
            "file too large: {} bytes exceeds the {} byte limit",
            metadata.len(),
            max_bytes
        ));
    }
    let content = std::fs::read_to_string(&path).map_err(|e| format!("read failed: {e}"))?;
    Ok((path, content))
}

/// headroom_read: read a file with content-hash caching (Python parity;
/// gated behind HEADROOM_MCP_READ=on) confined to the workspace root
/// (#4525). Unchanged re-reads return a light cache marker; fresh=true
/// bypasses the cache.
fn read_tool(ctx: &McpContext, file_path: &str, fresh: bool) -> String {
    if !read_enabled() {
        return json!({
            "error": "headroom_read is disabled (set HEADROOM_MCP_READ=on to enable)",
        })
        .to_string();
    }
    let (path, content) = match read_file_confined(&workspace_root(), file_path, READ_MAX_BYTES) {
        Ok(v) => v,
        Err(e) => return json!({"error": e}).to_string(),
    };
    let path_key = path.to_string_lossy().to_string();
    let hash = headroom_core::ccr::ccr_hash(&content);
    if !fresh {
        if let Some(cached) = ctx.read_cache.read(&path_key, &hash) {
            if cached == hash {
                return json!({
                    "file_path": file_path,
                    "cache": "unchanged",
                    "hash": hash,
                    "note": "File unchanged since last read; content cached. Use fresh=true to bypass.",
                })
                .to_string();
            }
        }
    }
    if let Some(store) = &ctx.store {
        let counter = headroom_core::tokens::EstimatingTokenCounter::default();
        let _ = store.store_original(
            &content,
            "",
            counter.count_text(&content) as i64,
            counter.count_text(&content) as i64,
            Some("headroom_read"),
            Some("read"),
        );
    }
    ctx.read_cache.write(&path_key, &hash);
    json!({
        "file_path": file_path,
        "content": content,
        "hash": hash,
    })
    .to_string()
}

fn retrieve_tool(ctx: &McpContext, hash: &str) -> String {
    // Accept every supported spelling: bare 12-24 char hash, `<<ccr:HASH>>`
    // pointers, `Retrieve original/more: hash=HASH` phrases, JSON objects.
    let Some(normalized) = headroom_core::ccr::extract_ccr_hash(hash) else {
        return json!({
            "error": "no valid CCR hash found in the provided hash or marker",
        })
        .to_string();
    };
    if let Some(store) = &ctx.store {
        use headroom_store::retrieve::RetrieveOutcome;
        match store.retrieve_outcome(&normalized) {
            RetrieveOutcome::Found(entry) => {
                return json!({
                    "hash": entry.hash,
                    "source": "local",
                    "original_content": entry.original_content,
                    "original_item_count": entry.original_item_count,
                    "compressed_item_count": entry.compressed_item_count,
                    "retrieval_count": entry.retrieval_count,
                })
                .to_string();
            }
            // Stored once but past its TTL (#258): tell the model to
            // re-run the source command for fresh output.
            RetrieveOutcome::Expired => {
                return json!({
                    "error": EXPIRED_GUIDANCE_MESSAGE,
                    "hash": normalized,
                    "outcome": "expired",
                })
                .to_string();
            }
            RetrieveOutcome::Miss => {}
        }
    }
    // Proxy-store fallback: the local store missed (or is unavailable), so
    // ask the shared proxy store before reporting a miss.
    if !ctx.proxy_url.trim().is_empty() {
        match fetch_original_from_proxy(&ctx.proxy_url, &normalized) {
            Some(ProxyFetch::Found(hit)) => return hit.render(&normalized),
            Some(ProxyFetch::Expired) => {
                return json!({
                    "error": EXPIRED_GUIDANCE_MESSAGE,
                    "hash": normalized,
                    "outcome": "expired",
                })
                .to_string();
            }
            // Network error, timeout or unrecognised response: fail open.
            None => {}
        }
    }
    json!({
        "error": headroom_store::retrieve::CCR_MISS_MESSAGE,
        "hash": normalized,
        "outcome": "miss",
    })
    .to_string()
}

// The v0.46.0 CCR proxy returns five public fields in addition to the
// original. Select them individually, never flatten the upstream object.
// Outer None means absent/invalid; inner None is an explicit nullable value.
#[derive(Default, serde::Serialize)]
struct ProxyHit {
    original_content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_item_count: Option<Option<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compressed_item_count: Option<Option<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retrieval_count: Option<i64>,
}

impl ProxyHit {
    fn select_metadata(&mut self, object: &Value, hash: &str) {
        // Preserve legacy string/alias hits, but never enrich an ambiguous
        // response, a different hash or a body that also claims an error.
        if object.get("hash").and_then(Value::as_str) != Some(hash)
            || !object["original_content"].is_string()
            || object.get("original").is_some()
            || object.get("error").is_some()
            || object
                .get("found")
                .is_some_and(|v| v.as_bool() != Some(true))
            || object
                .get("status")
                .is_some_and(|v| v.as_str() != Some("found"))
        {
            return;
        }
        let count = |key: &str| object.get(key)?.as_i64().filter(|n| *n >= 0);
        let items = |key: &str| {
            if object.get(key).is_some_and(Value::is_null) {
                Some(None)
            } else {
                count(key).map(Some)
            }
        };
        self.original_tokens = count("original_tokens");
        self.original_item_count = items("original_item_count");
        self.compressed_item_count = items("compressed_item_count");
        self.retrieval_count = count("retrieval_count");
        self.tool_name = match object.get("tool_name") {
            Some(Value::Null) => Some(None),
            Some(Value::String(name))
                if (1..=128).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) =>
            {
                Some(Some(name.clone()))
            }
            _ => None,
        };
    }

    fn render(self, hash: &str) -> String {
        #[derive(serde::Serialize)]
        struct Reply<'a> {
            hash: &'a str,
            source: &'static str,
            #[serde(flatten)]
            hit: ProxyHit,
        }
        serde_json::to_string(&Reply {
            hash,
            source: "proxy",
            hit: self,
        })
        .expect("proxy hit contains only typed JSON fields")
    }
}

/// Outcome of the proxy retrieval fallback (`{proxy}/v1/retrieve/{hash}`).
enum ProxyFetch {
    /// The proxy store had the original content.
    Found(ProxyHit),
    /// The proxy stored it once but it aged out of its TTL (#258).
    Expired,
}

/// HTTP timeout for one proxy retrieval attempt (bounded fail-open GET).
const PROXY_FETCH_HTTP_TIMEOUT: Duration = Duration::from_secs(3);
/// Wall-clock bound waiting for the fetch thread; slightly above the HTTP
/// timeout so a responsive proxy is never cut off by the outer wait.
const PROXY_FETCH_WAIT_TIMEOUT: Duration = Duration::from_secs(4);

/// Bounded synchronous GET `{base}/v1/retrieve/{hash}` against the proxy
/// store, used as the fallback when the local store misses. The fetch runs
/// on a dedicated thread with its own current-thread runtime so it is safe
/// both on the stdio loop (no runtime) and inside the HTTP server's Tokio
/// runtime. Returns `None` on any network error, timeout, spawn failure or
/// unrecognised response — the caller fails open to the miss message.
fn fetch_original_from_proxy(base_url: &str, hash: &str) -> Option<ProxyFetch> {
    let (tx, rx) = std::sync::mpsc::channel();
    let hash = hash.to_owned();
    let url = format!("{}/v1/retrieve/{hash}", base_url.trim_end_matches('/'));
    let spawned = std::thread::Builder::new()
        .name("headroom-mcp-proxy-fetch".to_string())
        .spawn(move || {
            let fetch = (|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                rt.block_on(async {
                    let client = reqwest::Client::builder()
                        .timeout(PROXY_FETCH_HTTP_TIMEOUT)
                        .build()
                        .ok()?;
                    let mut request = client.get(&url);
                    if let Ok(token) = std::env::var("HEADROOM_PROXY_TOKEN") {
                        let token = token.trim();
                        if !token.is_empty() {
                            request = request.bearer_auth(token);
                        }
                    }
                    let response = request.send().await.ok()?;
                    if response.status() == reqwest::StatusCode::GONE {
                        return Some(ProxyFetch::Expired);
                    }
                    if response.status() != reqwest::StatusCode::OK {
                        return None;
                    }
                    let body = response.text().await.ok()?;
                    parse_proxy_body(&body, &hash)
                })
            })();
            let _ = tx.send(fetch);
        });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(PROXY_FETCH_WAIT_TIMEOUT).ok().flatten()
}

/// Interpret a proxy retrieve response body: `{"found": true,
/// "original_content": "..."}` (also accepting the `original` alias or a
/// bare JSON string body) is a hit, `"status": "expired"` is the aged-out
/// case, anything else is a miss. Mirrors the contract of the headroom-proxy
/// `/v1/retrieve/{hash}` endpoint.
fn parse_proxy_body(body: &str, hash: &str) -> Option<ProxyFetch> {
    let value: Value = serde_json::from_str(body).ok()?;
    // Bare JSON string: the body is the original content itself.
    if let Value::String(original_content) = value {
        return Some(ProxyFetch::Found(ProxyHit {
            original_content,
            ..Default::default()
        }));
    }
    if value.get("status").and_then(Value::as_str) == Some("expired") {
        return Some(ProxyFetch::Expired);
    }
    if value.get("found").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let original = value
        .get("original_content")
        .or_else(|| value.get("original"))
        .and_then(Value::as_str)?;
    let mut hit = ProxyHit {
        original_content: original.to_owned(),
        ..Default::default()
    };
    hit.select_metadata(&value, hash);
    Some(ProxyFetch::Found(hit))
}

fn stats_tool(ctx: &McpContext) -> String {
    let events = ctx.ledger.read_all();
    let agg = headroom_store::ledger::aggregate(&events);
    let lifetime = &agg["lifetime"];
    let today = &agg["windows"]["today"];
    let bucket = |v: &Value, key: &str| v[key].as_i64().unwrap_or(0);
    let pct = |saved: i64, before: i64| {
        if before > 0 {
            saved as f64 / before as f64 * 100.0
        } else {
            0.0
        }
    };
    let lifetime_saved = bucket(lifetime, "tokens_saved");
    let lifetime_before = bucket(lifetime, "tokens_before");
    let session_saved = bucket(today, "tokens_saved");
    let session_before = bucket(today, "tokens_before");
    let mut out = json!({
        // Rolling session (24h window) savings.
        "rolling_session": {
            "window": "last 24 hours",
            "compressions": bucket(today, "calls"),
            "total_input_tokens": session_before,
            "total_tokens_saved": session_saved,
            "savings_percent": pct(session_saved, session_before),
            "estimated_cost_saved_usd": today["cost_usd"].as_f64().unwrap_or(0.0),
        },
        // Lifetime (all-time) savings.
        "lifetime": {
            "compressions": bucket(lifetime, "calls"),
            "total_input_tokens": lifetime_before,
            "total_tokens_saved": lifetime_saved,
            "savings_percent": pct(lifetime_saved, lifetime_before),
            "estimated_cost_saved_usd": lifetime["cost_usd"].as_f64().unwrap_or(0.0),
        },
        "recent_events": [],
    });
    if let Some(store) = &ctx.store {
        if let Ok(stats) = store.stats() {
            out["ccr_store"] = json!({
                "entries": stats.entries,
                "max_entries": stats.max_entries,
                "ttl_secs": stats.ttl_secs,
            });
        }
    }
    out.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_guard, EnvVarGuard};
    use headroom_store::ccr::CompressionStore;
    use headroom_store::ledger::{SavingsEvent, SavingsLedger};

    fn test_context_with_store(store: Option<CompressionStore>) -> McpContext {
        McpContext {
            store,
            ledger: SavingsLedger::open(std::env::temp_dir().join(format!(
                "headroom-mcp-server-test-{}.jsonl",
                std::process::id()
            ))),
            proxy_url: String::new(),
            read_cache: Default::default(),
        }
    }

    fn test_context() -> McpContext {
        test_context_with_store(Some(CompressionStore::open_memory().expect("memory store")))
    }

    /// Fresh temp workspace directory for headroom_read confinement tests.
    fn temp_workspace(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("headroom-mcp-ws-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create workspace dir");
        dir
    }

    fn request(id: i64, method: &str, params: Value) -> RpcRequest {
        RpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(id)),
            method: method.into(),
            params,
        }
    }

    #[test]
    fn dispatch_initialize_and_list() {
        let _env = env_guard();
        let _read = EnvVarGuard::set("HEADROOM_MCP_READ", "off");
        let _stats = EnvVarGuard::set("HEADROOM_MCP_STATS", "on");
        let ctx = test_context();
        let resp = dispatch(&ctx, &request(1, "initialize", json!({})));
        assert!(resp.result.is_some());

        let resp = dispatch(&ctx, &request(2, "tools/list", json!({})));
        let tools = resp.result.unwrap()["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 3);
        assert!(tools.iter().all(|tool| tool["name"] != "headroom_read"));
    }

    #[test]
    fn hidden_read_is_denied_before_argument_validation() {
        let _env = env_guard();
        let ctx = test_context();
        for value in [
            "off", "0", "false", "disabled", "yes", "true", "ON", " on ", "",
        ] {
            let _read = EnvVarGuard::set("HEADROOM_MCP_READ", value);
            assert!(!listed_tools().iter().any(|t| t.name == "headroom_read"));
            for args in [json!({}), json!({"file_path": ""}), json!(null)] {
                let req = request(
                    3,
                    "tools/call",
                    json!({"name": "headroom_read", "arguments": args}),
                );
                let result = dispatch(&ctx, &req).result.unwrap();
                assert_eq!(result["isError"], false);
                assert_eq!(
                    result["content"][0]["text"],
                    r#"{"error": "Unknown tool: headroom_read"}"#
                );
            }
        }
    }

    #[test]
    fn explicit_read_opt_in_is_independent_of_stats() {
        let _env = env_guard();
        for value in ["on", "1"] {
            let _read = EnvVarGuard::set("HEADROOM_MCP_READ", value);
            for (stats, show) in [("on", true), ("off", false), ("disabled", false)] {
                let _stats = EnvVarGuard::set("HEADROOM_MCP_STATS", stats);
                let tools = listed_tools();
                assert_eq!(tools.last().unwrap().name, "headroom_read");
                assert_eq!(tools.iter().any(|t| t.name == "headroom_stats"), show);
            }
        }
    }

    #[test]
    fn unknown_method_is_error() {
        let _env = env_guard();
        let ctx = test_context();
        let resp = dispatch(&ctx, &request(3, "bogus", json!({})));
        assert_eq!(resp.error.unwrap().code, METHOD_NOT_FOUND);
    }

    #[test]
    fn invalid_json_is_parse_error_32700() {
        let ctx = test_context();
        let out = handle_raw_json(&ctx, "{not json").expect("parse error response");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], PARSE_ERROR);
    }

    // ---- HEADROOM_MCP_STATS gating (#4954) ----

    #[test]
    fn stats_disabled_truth_table() {
        let _env = env_guard();
        for value in [
            "off",
            "OFF",
            "Off",
            "0",
            "false",
            "FALSE",
            "no",
            "No",
            "disabled",
            " DiSaBlEd ",
        ] {
            let _guard = EnvVarGuard::set("HEADROOM_MCP_STATS", value);
            assert!(stats_disabled(), "value={value}");
        }
        for value in ["on", "1", "true", "yes", ""] {
            let _guard = EnvVarGuard::set("HEADROOM_MCP_STATS", value);
            assert!(!stats_disabled(), "value={value}");
        }
        assert!(!stats_disabled());
    }

    #[test]
    fn stats_off_hides_and_blocks_headroom_stats() {
        let _env = env_guard();
        for value in ["off", "disabled", " DiSaBlEd "] {
            let _stats = EnvVarGuard::set("HEADROOM_MCP_STATS", value);
            let _read = EnvVarGuard::set("HEADROOM_MCP_READ", "off");
            let ctx = test_context();

            // Hidden from tools/list.
            let resp = dispatch(&ctx, &request(10, "tools/list", json!({})));
            let tools = resp.result.unwrap()["tools"].as_array().unwrap().clone();
            assert_eq!(tools.len(), 2);
            assert!(tools.iter().all(|t| t["name"] != "headroom_stats"));

            // Rejected on tools/call.
            let resp = dispatch(
                &ctx,
                &request(
                    11,
                    "tools/call",
                    json!({"name": "headroom_stats", "arguments": {}}),
                ),
            );
            let result = resp.result.unwrap();
            assert_eq!(result["isError"], false);
            assert_eq!(
                result["content"][0]["text"],
                r#"{"error": "Unknown tool: headroom_stats"}"#
            );
        }
    }

    #[test]
    fn stats_on_still_lists_and_calls_headroom_stats() {
        let _env = env_guard();
        let _read = EnvVarGuard::set("HEADROOM_MCP_READ", "off");
        let _stats = EnvVarGuard::set("HEADROOM_MCP_STATS", "on");
        let ctx = test_context();
        let resp = dispatch(&ctx, &request(12, "tools/list", json!({})));
        let tools = resp.result.unwrap()["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 3);
        assert!(tools.iter().any(|t| t["name"] == "headroom_stats"));

        let resp = dispatch(
            &ctx,
            &request(
                13,
                "tools/call",
                json!({"name": "headroom_stats", "arguments": {}}),
            ),
        );
        let result = resp.result.unwrap();
        assert_eq!(result["isError"], false);
        let body = parse(result["content"][0]["text"].as_str().unwrap());
        assert!(body["lifetime"].is_object());
        assert!(body.get("error").is_none());
    }

    // ---- headroom_read workspace confinement (#4525) ----

    fn read_env(ws: &Path) -> (EnvVarGuard, EnvVarGuard) {
        let read = EnvVarGuard::set("HEADROOM_MCP_READ", "on");
        let root = EnvVarGuard::set("HEADROOM_WORKSPACE_ROOT", &ws.to_string_lossy());
        (read, root)
    }

    fn parse(out: &str) -> Value {
        serde_json::from_str(out).unwrap_or_else(|e| panic!("non-JSON tool output: {out} ({e})"))
    }

    #[test]
    fn read_tool_inside_workspace_succeeds() {
        let _env = env_guard();
        let ws = temp_workspace("read-ok");
        let _guards = read_env(&ws);
        std::fs::write(ws.join("notes.txt"), "hello workspace").unwrap();
        let ctx = test_context();

        // Relative path resolves against the workspace root.
        let v = parse(&read_tool(&ctx, "notes.txt", false));
        assert_eq!(v["content"], "hello workspace");
        assert_eq!(v["file_path"], "notes.txt");
        assert!(v["hash"].as_str().unwrap().len() >= 12);

        // Absolute path inside the workspace is fine too (fresh=true because
        // the canonical path is already in the cache from the read above).
        let abs = ws.join("notes.txt").to_string_lossy().to_string();
        let v = parse(&read_tool(&ctx, &abs, true));
        assert_eq!(v["content"], "hello workspace");

        // Unchanged re-read hits the cache marker.
        let v = parse(&read_tool(&ctx, "notes.txt", false));
        assert_eq!(v["cache"], "unchanged");

        // fresh=true bypasses the cache.
        let v = parse(&read_tool(&ctx, "notes.txt", true));
        assert_eq!(v["content"], "hello workspace");
        assert!(v.get("cache").is_none());
    }

    #[test]
    fn read_tool_is_disabled_by_default() {
        let _env = env_guard();
        let ws = temp_workspace("read-disabled");
        let _guards = read_env(&ws);
        let _off = EnvVarGuard::set("HEADROOM_MCP_READ", "off");
        let ctx = test_context();
        let v = parse(&read_tool(&ctx, "anything.txt", false));
        assert!(v["error"].as_str().unwrap().contains("disabled"));
    }

    #[test]
    fn read_tool_rejects_escaping_paths() {
        let _env = env_guard();
        let ws = temp_workspace("read-escape");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::write(ws.join("sub/ok.txt"), "inside").unwrap();
        let _guards = read_env(&ws);
        let ctx = test_context();

        // Absolute path outside the workspace.
        let v = parse(&read_tool(&ctx, "/etc/passwd", false));
        assert!(v["error"].as_str().unwrap().contains("workspace"));

        // Traversal out of the workspace.
        for bad in [
            "../../etc/passwd",
            "sub/../../../../etc/passwd",
            "sub/../../../../../etc/passwd",
        ] {
            let v = parse(&read_tool(&ctx, bad, false));
            assert!(
                v["error"].as_str().unwrap().contains("workspace"),
                "path={bad} got {}",
                v["error"]
            );
        }

        // Dangling symlink: same confinement error, no existence leak.
        let v = parse(&read_tool(&ctx, "/etc/headroom-definitely-missing", false));
        assert!(v["error"].as_str().unwrap().contains("workspace"));

        // A file inside the workspace still works while escapes fail.
        let v = parse(&read_tool(&ctx, "sub/ok.txt", false));
        assert_eq!(v["content"], "inside");
    }

    #[cfg(unix)]
    #[test]
    fn read_tool_rejects_symlink_escape() {
        let _env = env_guard();
        let ws = temp_workspace("read-symlink");
        std::fs::write(ws.join("inside.txt"), "inside").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", ws.join("escape.txt")).unwrap();
        // Symlink that stays inside the workspace is allowed.
        std::os::unix::fs::symlink("inside.txt", ws.join("internal.txt")).unwrap();
        let _guards = read_env(&ws);
        let ctx = test_context();

        let v = parse(&read_tool(&ctx, "escape.txt", false));
        assert!(
            v["error"].as_str().unwrap().contains("workspace"),
            "symlink escape must be rejected, got {}",
            v["error"]
        );

        let v = parse(&read_tool(&ctx, "internal.txt", false));
        assert_eq!(v["content"], "inside");
    }

    #[test]
    fn read_tool_caps_file_size() {
        assert_eq!(READ_MAX_BYTES, 10 * 1024 * 1024);
        let _env = env_guard();
        let ws = temp_workspace("read-size");
        std::fs::write(ws.join("big.txt"), "0123456789abcdef").unwrap();
        let _guards = read_env(&ws);

        let (path, content) =
            read_file_confined(&ws, "big.txt", 16).expect("small file fits the cap");
        assert_eq!(content, "0123456789abcdef");
        assert!(path.ends_with("big.txt"));

        let err = read_file_confined(&ws, "big.txt", 15).expect_err("over cap must fail");
        assert!(err.contains("file too large"), "got: {err}");
    }

    #[test]
    fn confined_path_uses_env_root_and_falls_back_to_cwd() {
        let _env = env_guard();
        let ws = temp_workspace("confine-root");
        std::fs::write(ws.join("f.txt"), "x").unwrap();
        let root = ws.canonicalize().unwrap();

        // Explicit env root.
        let p = confined_path(&ws, "f.txt").unwrap();
        assert!(p.starts_with(&root));

        // Missing workspace root -> generic confinement error.
        let err = confined_path(Path::new("/nonexistent-root-xyz"), "f.txt")
            .expect_err("bad root must fail");
        assert!(err.contains("workspace"));
    }

    // ---- headroom_retrieve hash & outcome handling ----

    #[test]
    fn retrieve_tool_handles_prefix_and_marker_forms() {
        let _env = env_guard();
        let ctx = test_context();
        let store = ctx.store.as_ref().unwrap();
        let hash = store
            .store_original(
                "original payload text",
                "compressed",
                100,
                10,
                None,
                Some("mcp"),
            )
            .unwrap();
        assert_eq!(hash.len(), 24);

        // Bare full hash.
        let v = parse(&retrieve_tool(&ctx, &hash));
        assert_eq!(v["original_content"], "original payload text");
        assert_eq!(v["source"], "local");

        // 12-char prefix.
        let v = parse(&retrieve_tool(&ctx, &hash[..12]));
        assert_eq!(v["original_content"], "original payload text");

        // <<ccr:HASH,...>> pointer with suffix and uppercase hash.
        let marker = format!("<<ccr:{},base64,4.5KB>>", hash.to_uppercase());
        let v = parse(&retrieve_tool(&ctx, &marker));
        assert_eq!(v["original_content"], "original payload text");

        // "Retrieve original: hash=HASH" phrase, uppercase.
        let phrase = format!("Retrieve original: hash={}", hash.to_uppercase());
        let v = parse(&retrieve_tool(&ctx, &phrase));
        assert_eq!(v["original_content"], "original payload text");

        // No valid hash at all.
        let v = parse(&retrieve_tool(&ctx, "not-a-hash"));
        assert!(v["error"].as_str().unwrap().contains("no valid CCR hash"));
    }

    #[test]
    fn retrieve_tool_distinguishes_expired_and_miss() {
        let _env = env_guard();
        let ctx = test_context();
        let store = ctx.store.as_ref().unwrap();

        // Unknown hash -> Miss with the model-facing miss message.
        let v = parse(&retrieve_tool(&ctx, "ffffffffffffffffffffffff"));
        assert_eq!(v["outcome"], "miss");
        let miss_msg = v["error"].as_str().unwrap();
        assert!(miss_msg.contains("not found"), "got: {miss_msg}");

        // Expired row -> distinct outcome and re-run guidance.
        let template = store
            .retrieve(
                &store
                    .store_original("seed", "seed", 1, 1, None, Some("mcp"))
                    .unwrap(),
            )
            .expect("seed entry");
        let expired_hash = "feedface001122aabbccdd99";
        let mut expired = template;
        expired.hash = expired_hash.to_string();
        expired.original_content = "aged out".to_string();
        expired.ttl = 60;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_secs_f64();
        expired.created_at = now - 70.0;
        store.store(expired).unwrap();

        let v = parse(&retrieve_tool(&ctx, expired_hash));
        assert_eq!(v["outcome"], "expired");
        let expired_msg = v["error"].as_str().unwrap();
        assert!(expired_msg.contains("expired"), "got: {expired_msg}");
        assert!(expired_msg.contains("re-run") || expired_msg.contains("Re-run"));
        assert_ne!(expired_msg, miss_msg);
    }

    #[test]
    fn retrieve_tool_without_store_reports_miss() {
        let _env = env_guard();
        let ctx = test_context_with_store(None);
        let v = parse(&retrieve_tool(&ctx, "aabbccddeeff0011"));
        assert_eq!(v["outcome"], "miss");
        assert!(v["error"].as_str().unwrap().contains("not found"));
    }

    // ---- tool-error responses are valid JSON (Critic P2-4) ----

    #[test]
    fn tool_error_text_is_always_valid_json() {
        let _env = env_guard();
        let ctx = test_context();

        // Unknown tool whose name contains quotes and punctuation: the
        // old `{e:?}` formatting emitted invalid JSON here.
        let resp = dispatch(
            &ctx,
            &request(20, "tools/call", json!({"name": "x\"y'z", "arguments": {}})),
        );
        let result = resp.result.unwrap();
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("invalid JSON tool error: {text} ({e})"));
        assert!(
            parsed["error"].as_str().unwrap().contains("x\"y'z"),
            "got: {text}"
        );

        // Missing required argument: quotes inside the message must not
        // break the JSON either.
        let resp = dispatch(
            &ctx,
            &request(
                21,
                "tools/call",
                json!({"name": "headroom_compress", "arguments": {}}),
            ),
        );
        let result = resp.result.unwrap();
        assert_eq!(result["isError"], true);
        let text = result["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("invalid JSON tool error: {text} ({e})"));
        assert!(
            parsed["error"]
                .as_str()
                .unwrap()
                .contains("missing required argument: content"),
            "got: {text}"
        );
    }

    #[test]
    fn structured_prose_is_preserved_by_the_mcp_tool() {
        let _env = env_guard();
        let ctx = test_context();
        let prose = (0..80)
            .map(|i| {
                format!(
            "Checklist item {i} contains a mandatory revision. All records must preserve the \
             original identifier of shipment {i}, including notes. See detail {i}. "
        )
            })
            .collect::<String>();
        let compress = |content: &str| {
            parse(&call_tool(&ctx, "headroom_compress", &json!({"content": content})).unwrap())
        };
        assert_eq!(compress(&prose)["transforms"][0], "text_crusher");
        let doc = json!({"rows":[{"notes":prose},{"id":2}]}).to_string();
        for input in [
            doc.clone(),
            format!("Output:\n{doc}"),
            format!("{prose} {doc} {prose}"),
            doc[..doc.len() - 3].to_owned(),
            format!("{}\n{}", json!({"msg":prose}), json!({"id":2})),
        ] {
            let result = compress(&input);
            assert_eq!(result["compressed"], input);
            assert_eq!(result["tokens_saved"], 0);
            assert_eq!(result["transforms"], json!(["none"]));
            assert!(result["hash"].is_null());
        }
    }

    // ---- SmartCrusher opaque-blob leaf storage (Advocate P1-2) ----

    #[test]
    fn compress_stores_opaque_blob_leaves_for_retrieval() {
        let _env = env_guard();
        let ctx = test_context();
        let blob: String = "Abc123+/".repeat(150); // 1200 base64-looking chars
        let content = json!([
            {"id": 0, "msg": "plain object zero"},
            {"id": 1, "msg": "plain object one"},
            {"id": 2, "msg": "plain object two"},
            {"id": 3, "msg": "plain object three"},
            {"id": 4, "payload": blob},
            "plain scalar for mixing",
        ])
        .to_string();

        let out = call_tool(&ctx, "headroom_compress", &json!({"content": content}))
            .expect("compress succeeds");
        let v = parse(&out);
        assert_eq!(v["transforms"][0], "smart_crusher");
        let compressed = v["compressed"].as_str().expect("compressed text");
        let start = compressed
            .find("<<ccr:")
            .expect("blob marker in compressed output");
        let end = start + compressed[start..].find(">>").expect("marker end") + 2;
        let marker = &compressed[start..end];
        assert!(marker.contains("base64"), "marker: {marker}");

        // The exact original leaf comes back via headroom_retrieve.
        let retrieved = parse(
            &call_tool(&ctx, "headroom_retrieve", &json!({"hash": marker}))
                .expect("retrieve succeeds"),
        );
        assert_eq!(retrieved["original_content"], blob, "retrieved leaf");
        assert_eq!(retrieved["source"], "local");
    }

    // ---- proxy retrieval fallback (Advocate P1-4) ----

    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::Router;
    use std::sync::{Arc, Mutex};

    /// Hash the mock proxy answers with 200 + content; others get 404/410.
    const PROXY_FOUND_HASH: &str = "111111111111111111111111";
    const PROXY_METADATA_HASH: &str = "0123456789ab";
    const PROXY_EXPIRED_HASH: &str = "222222222222222222222222";

    #[derive(Default)]
    struct MockProxyState {
        /// Authorization header per received request ("" when absent).
        auth_headers: Mutex<Vec<String>>,
    }

    async fn mock_proxy_retrieve(
        AxumState(state): AxumState<Arc<MockProxyState>>,
        headers: HeaderMap,
        AxumPath(hash): AxumPath<String>,
    ) -> Response {
        state.auth_headers.lock().unwrap().push(
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .unwrap_or_default(),
        );
        let (status, body) = if hash == PROXY_FOUND_HASH {
            (
                StatusCode::OK,
                json!({"found": true, "status": "found", "hash": hash, "original_content": "remote original payload"}),
            )
        } else if hash == PROXY_METADATA_HASH {
            (
                StatusCode::OK,
                json!({
                    "hash":hash, "source":"untrusted", "original_content":"fixture 雪\n",
                    "original_tokens":17, "original_item_count":15, "compressed_item_count":2,
                    "tool_name":"fixture-table", "retrieval_count":3,
                    "query_context":"private", "diagnostics":{"other":"private"},
                }),
            )
        } else if hash == PROXY_EXPIRED_HASH {
            (
                StatusCode::GONE,
                json!({"found": false, "status": "expired", "hash": hash, "message": "aged out"}),
            )
        } else {
            (
                StatusCode::NOT_FOUND,
                json!({"found": false, "status": "miss", "hash": hash, "message": "not found"}),
            )
        };
        (status, axum::Json(body)).into_response()
    }

    /// Start a mock proxy serving `/v1/retrieve/{hash}` on 127.0.0.1 in a
    /// dedicated thread with its own runtime. The listener is bound before
    /// the thread starts, so the returned URL accepts connections
    /// immediately. Returns the base URL and the request-audit state.
    fn spawn_mock_proxy() -> (String, Arc<MockProxyState>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock proxy");
        let addr = listener.local_addr().expect("mock proxy addr");
        let state = Arc::new(MockProxyState::default());
        let app_state = state.clone();
        std::thread::Builder::new()
            .name("headroom-mcp-mock-proxy".to_string())
            .spawn(move || {
                listener
                    .set_nonblocking(true)
                    .expect("nonblocking listener");
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("mock proxy runtime");
                rt.block_on(async move {
                    let listener =
                        tokio::net::TcpListener::from_std(listener).expect("tokio listener");
                    let app = Router::new()
                        .route("/v1/retrieve/{hash}", get(mock_proxy_retrieve))
                        .with_state(app_state);
                    axum::serve(listener, app)
                        .await
                        .expect("mock proxy serving");
                });
            })
            .expect("spawn mock proxy thread");
        (format!("http://{addr}"), state)
    }

    fn context_with_proxy(base: &str) -> McpContext {
        McpContext {
            proxy_url: base.to_string(),
            ..test_context()
        }
    }

    // Equivalent to the public object returned through the v0.46.0
    // headroom_retrieve callback. The proxy may also send private fields.
    #[test]
    fn retrieve_proxy_metadata_survives_mcp_dispatch_once() {
        let _env = env_guard();
        let _token = EnvVarGuard::set("HEADROOM_PROXY_TOKEN", "");
        let (base, state) = spawn_mock_proxy();
        let ctx = context_with_proxy(&base);
        let params = json!({"name":"headroom_retrieve","arguments":{"hash":PROXY_METADATA_HASH}});
        let response = dispatch(&ctx, &request(1, "tools/call", params))
            .result
            .unwrap();
        assert_eq!(response["isError"], false);
        assert_eq!(
            parse(response["content"][0]["text"].as_str().unwrap()),
            json!({
                "hash":PROXY_METADATA_HASH, "source":"proxy", "original_content":"fixture 雪\n",
                "original_tokens":17, "original_item_count":15, "compressed_item_count":2,
                "tool_name":"fixture-table", "retrieval_count":3,
            })
        );
        let seen = state.auth_headers.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].is_empty());
    }

    fn proxy_result(reply: Value) -> Value {
        match parse_proxy_body(&reply.to_string(), PROXY_METADATA_HASH) {
            Some(ProxyFetch::Found(hit)) => parse(&hit.render(PROXY_METADATA_HASH)),
            _ => panic!("expected a synthetic proxy hit"),
        }
    }

    #[test]
    fn retrieve_proxy_metadata_distinguishes_null_zero_and_omission() {
        let canonical = json!({
            "hash":PROXY_METADATA_HASH, "original_content":"exact", "found":true, "status":"found",
            "original_tokens":0, "original_item_count":null, "compressed_item_count":null,
            "tool_name":null, "retrieval_count":0,
        });
        assert_eq!(
            proxy_result(canonical),
            json!({
                "hash":PROXY_METADATA_HASH, "source":"proxy", "original_content":"exact",
                "original_tokens":0, "original_item_count":null, "compressed_item_count":null,
                "tool_name":null, "retrieval_count":0,
            })
        );
        let minimal =
            json!({"hash":PROXY_METADATA_HASH,"source":"proxy","original_content":"exact"});
        for body in [
            json!("exact"),
            json!({"original":"exact","hash":PROXY_METADATA_HASH,"original_tokens":9}),
            json!({"original_content":"exact","hash":PROXY_METADATA_HASH}),
            json!({"original_content":"exact","original_tokens":9}),
            json!({"original_content":"exact","hash":PROXY_FOUND_HASH,"original_tokens":9}),
            json!({"original_content":"exact","hash":PROXY_METADATA_HASH,"error":"private","original_tokens":9}),
            json!({"original_content":"exact","hash":PROXY_METADATA_HASH,"original":"other","original_tokens":9}),
            json!({"original_content":"exact","hash":PROXY_METADATA_HASH,"status":"miss","original_tokens":9}),
        ] {
            assert_eq!(proxy_result(body), minimal);
        }
    }

    #[test]
    fn retrieve_proxy_metadata_filters_bad_fields_independently() {
        for name in [
            json!("line\nbreak"),
            json!("x".repeat(129)),
            json!({"other":"private"}),
            json!(true),
        ] {
            let body = json!({
                "original_content":"exact","hash":PROXY_METADATA_HASH, "original_tokens":-1,
                "original_item_count":1.5, "compressed_item_count":"2", "tool_name":name,
                "retrieval_count":4, "extra":"private",
            });
            assert_eq!(
                proxy_result(body),
                json!({"hash":PROXY_METADATA_HASH,"source":"proxy","original_content":"exact","retrieval_count":4})
            );
        }
        let name = "a".repeat(128);
        assert_eq!(
            proxy_result(json!({
                "hash":PROXY_METADATA_HASH, "original_content":"ok", "original_tokens":null,
                "original_item_count":false,"compressed_item_count":i64::MAX,"retrieval_count":u64::MAX,
                "tool_name":name,
            })),
            json!({"hash":PROXY_METADATA_HASH,"source":"proxy","original_content":"ok",
                   "compressed_item_count":i64::MAX,"tool_name":name})
        );
    }

    #[test]
    fn proxy_fallback_found_expired_and_bearer_token() {
        let _env = env_guard();
        let _token = EnvVarGuard::set("HEADROOM_PROXY_TOKEN", "sekrit-token");
        // Trailing slash exercises the URL normalization.
        let (base, state) = spawn_mock_proxy();
        let ctx = context_with_proxy(&format!("{base}/"));

        // Local miss -> proxy hit (200 with found + original_content).
        let v = parse(&retrieve_tool(&ctx, PROXY_FOUND_HASH));
        assert_eq!(v["source"], "proxy");
        assert_eq!(v["hash"], PROXY_FOUND_HASH);
        assert_eq!(v["original_content"], "remote original payload");

        // Proxy 410 Gone -> expired guidance message.
        let v = parse(&retrieve_tool(&ctx, PROXY_EXPIRED_HASH));
        assert_eq!(v["outcome"], "expired");
        let msg = v["error"].as_str().unwrap();
        assert!(msg.contains("expired"), "got: {msg}");
        assert!(msg.to_lowercase().contains("re-run"), "got: {msg}");

        // Proxy miss (404) -> standard miss message.
        let v = parse(&retrieve_tool(&ctx, "333333333333333333333333"));
        assert_eq!(v["outcome"], "miss");
        assert!(v["error"].as_str().unwrap().contains("not found"));

        // Every request carried the bearer token.
        let auths = state.auth_headers.lock().unwrap().clone();
        assert_eq!(auths.len(), 3, "got: {auths:?}");
        assert!(
            auths.iter().all(|a| a == "Bearer sekrit-token"),
            "got: {auths:?}"
        );
    }

    #[test]
    fn proxy_fallback_without_token_sends_no_auth_header() {
        let _env = env_guard();
        // Pin the var explicitly so ambient env cannot leak into the fetch.
        let _token = EnvVarGuard::set("HEADROOM_PROXY_TOKEN", "");
        let (base, state) = spawn_mock_proxy();
        let ctx = context_with_proxy(&base);
        let v = parse(&retrieve_tool(&ctx, PROXY_FOUND_HASH));
        assert_eq!(v["original_content"], "remote original payload");
        let auths = state.auth_headers.lock().unwrap().clone();
        assert_eq!(auths, vec![String::new()]);
    }

    #[test]
    fn proxy_fallback_fails_open_when_proxy_is_unreachable() {
        let _env = env_guard();
        let _token = EnvVarGuard::set("HEADROOM_PROXY_TOKEN", "tok");
        // Reserve a port and release it: the proxy URL points at a closed port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let ctx = context_with_proxy(&format!("http://127.0.0.1:{port}"));
        let started = std::time::Instant::now();
        let v = parse(&retrieve_tool(&ctx, PROXY_FOUND_HASH));
        assert_eq!(v["outcome"], "miss");
        assert!(v["error"].as_str().unwrap().contains("not found"));
        assert!(
            started.elapsed() < PROXY_FETCH_WAIT_TIMEOUT + Duration::from_secs(1),
            "fallback must be bounded, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn proxy_fallback_does_not_shadow_local_hits() {
        let _env = env_guard();
        let (base, _state) = spawn_mock_proxy();
        let ctx = context_with_proxy(&base);
        let hash = ctx
            .store
            .as_ref()
            .unwrap()
            .store_original("local original", "c", 10, 5, None, Some("mcp"))
            .unwrap();
        let v = parse(&retrieve_tool(&ctx, &hash));
        assert_eq!(v["source"], "local");
        assert_eq!(v["original_content"], "local original");
    }

    #[test]
    fn parse_proxy_body_accepts_found_expired_and_string_forms() {
        let parse_hit = |body: &str| parse_proxy_body(body, PROXY_FOUND_HASH);
        let found = parse_hit(r#"{"found": true, "status": "found", "original_content": "abc"}"#);
        assert!(matches!(found, Some(ProxyFetch::Found(ref s)) if s.original_content == "abc"));
        let alias = parse_hit(r#"{"found": true, "original": "xyz"}"#);
        assert!(matches!(alias, Some(ProxyFetch::Found(ref s)) if s.original_content == "xyz"));
        let bare = parse_hit(r#""plain string body""#);
        assert!(
            matches!(bare, Some(ProxyFetch::Found(ref s)) if s.original_content == "plain string body")
        );
        assert!(matches!(
            parse_hit(r#"{"status": "expired"}"#),
            Some(ProxyFetch::Expired)
        ));
        assert!(parse_hit(r#"{"found": false, "status": "miss"}"#).is_none());
        assert!(parse_hit("not json at all").is_none());
    }

    // ---- headroom_stats output (#102) ----

    #[test]
    fn stats_tool_labels_session_and_lifetime_and_includes_store_stats() {
        let _env = env_guard();
        let ledger_path = std::env::temp_dir().join(format!(
            "headroom-mcp-stats-test-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&ledger_path);
        let ctx = McpContext {
            store: Some(CompressionStore::open_memory().unwrap()),
            ledger: SavingsLedger::open(ledger_path),
            proxy_url: String::new(),
            read_cache: Default::default(),
        };
        ctx.ledger.record(&SavingsEvent::new_proxy(
            "claude-sonnet-4-5-20250929",
            "mcp",
            1000,
            200,
        ));
        ctx.store
            .as_ref()
            .unwrap()
            .store_original("some original", "compressed", 1000, 200, None, Some("mcp"))
            .unwrap();

        let v = parse(&stats_tool(&ctx));
        assert_eq!(v["rolling_session"]["total_tokens_saved"], 800);
        assert_eq!(v["rolling_session"]["total_input_tokens"], 1000);
        assert_eq!(v["rolling_session"]["window"], "last 24 hours");
        assert_eq!(v["lifetime"]["total_tokens_saved"], 800);
        assert_eq!(v["lifetime"]["total_input_tokens"], 1000);
        assert_eq!(v["ccr_store"]["entries"], 1);
        assert!(v["ccr_store"]["max_entries"].as_i64().unwrap() > 0);
        assert!(v["ccr_store"]["ttl_secs"].as_i64().unwrap() > 0);
    }

    #[test]
    fn stats_tool_without_store_omits_ccr_block() {
        let _env = env_guard();
        let ledger_path = std::env::temp_dir().join(format!(
            "headroom-mcp-stats-nostore-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&ledger_path);
        let ctx = McpContext {
            store: None,
            ledger: SavingsLedger::open(ledger_path),
            proxy_url: String::new(),
            read_cache: Default::default(),
        };
        let v = parse(&stats_tool(&ctx));
        assert!(v.get("ccr_store").is_none());
        assert_eq!(v["lifetime"]["total_tokens_saved"], 0);
    }

    // ---- parent-death watchdog (#2185) ----

    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn ppid_from_stat_parses_field_4() {
        // comm with spaces and nested parens must not confuse the parser.
        let stat = "1234 (headroom (mcp) serve) R 5 100 1 1 0 ...";
        assert_eq!(ppid_from_stat(stat), Some(5));
        assert_eq!(ppid_from_stat("1234 (plain) S 42"), Some(42));
        assert_eq!(ppid_from_stat(""), None);
        assert_eq!(ppid_from_stat("1234 (nocomm)"), None);
    }

    #[cfg(all(unix, target_os = "linux"))]
    #[test]
    fn current_ppid_is_readable_on_linux() {
        // The test process has a parent (the test harness) while it runs.
        let ppid = current_ppid().expect("/proc/self/stat must be readable");
        assert!(ppid > 0);
    }

    #[test]
    fn release_046_mcp_no_phantom_store_or_duplicate_key_loss() {
        let _env = env_guard();
        let mut ctx = test_context();
        let row = r#"{"external_id":1,"external_id":2,"state":"available"}"#;
        let raw = format!("[{}]", vec![row; 60].join(","));
        let out = parse(&compress_tool(&ctx, &raw));
        assert_eq!(out["compressed"], raw);
        assert!(out["hash"].is_null());
        ctx.store = None;
        let raw = json!([1, 2, 3, 4, 5, "Abc123+/".repeat(200)]).to_string();
        let out = parse(&compress_tool(&ctx, &raw));
        assert_eq!(out["compressed"], raw);
        assert!(out["hash"].is_null());
        assert_eq!(out["tokens_saved"], 0);
    }

    #[test]
    fn release_046_mcp_uses_stored_sha256_not_the_legacy_diff_preview_hint() {
        let _env = env_guard();
        let ctx = test_context();
        let patch = format!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,61 +1,61 @@\n{}-before\n+after\n",
            " adjacent changes in the current file\n".repeat(60)
        );
        let preview = headroom_core::transforms::DiffCompressor::default().compress(&patch, "");
        let hint = preview.cache_key.unwrap();
        let out = parse(&compress_tool(&ctx, &patch));
        let text = out["compressed"].as_str().unwrap();
        let key = headroom_core::ccr::extract_ccr_hash(text).unwrap();
        assert_eq!(out["transforms"], json!(["diff_compressor"]));
        assert_eq!(headroom_core::ccr::ccr_hash(&patch), key);
        assert_eq!(out["hash"], key);
        assert!(!text.contains(&hint));
        let storage = ctx.store.as_ref().unwrap();
        assert_eq!(storage.retrieve(&key).unwrap().original_content, patch);
        assert!(storage.retrieve(&hint).is_none());
        let disabled = parse(&compress_tool(&test_context_with_store(None), &patch));
        assert_eq!(disabled["compressed"], patch);
        assert!(disabled["hash"].is_null());
    }

    #[test]
    fn release_046_mcp_pretty_json_drop_marker_resolves_original_bytes() {
        let _env = env_guard();
        let ctx = test_context();
        let rows: Vec<Value> = (0..50)
            .map(|i| json!(format!("row {i}: {}", "word ".repeat(20))))
            .collect();
        let raw = serde_json::to_string_pretty(&rows).unwrap();
        let out = parse(&compress_tool(&ctx, &raw));
        let compressed = out["compressed"].as_str().unwrap();
        let key = headroom_core::ccr::extract_ccr_hash(compressed).expect("row drop marker");
        let store = ctx.store.as_ref().unwrap();
        assert_eq!(store.retrieve(&key).unwrap().original_content, raw);
        assert_eq!(
            store
                .retrieve(out["hash"].as_str().unwrap())
                .unwrap()
                .original_content,
            raw
        );
    }
}
