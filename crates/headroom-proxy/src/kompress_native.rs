//! Optional local Kompress or v0.46.0 TextCrusher worker, never both.
//! The operator's configuration is captured once at router construction.
//! A missing/failed opt-in is not permission to switch to a different lossy
//! transform. Worker I/O runs from spawn_blocking, not on a Tokio reactor.
mod text_046;

use crate::compress_request::{
    compress_request_body, compress_request_with_native, CompressError, CompressOutcome,
    RequestCompressConfig, WireFormat,
};
use crate::server::SharedState;
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_core::transforms::kompress_wire::{decode_reply, KompressRequest, MAX_REPLY_BYTES};
use headroom_store::ccr::CompressionStore;
use serde_json::Value;
use std::borrow::Cow;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{watch, Mutex};
use tokio::time::{timeout_at, Instant};

const REQUEST_BUDGET: Duration = Duration::from_secs(20);
// Only the single cold pin check and process start can consume this.
// It never renews the 3 s shared request I/O budget or changes Kompress.
const TEXT_BOOT_ALLOWANCE: Duration = Duration::from_secs(7);
#[cfg(target_os = "linux")]
const MAX_EXECUTABLE: u64 = 128 * 1024 * 1024;
const STRATEGY: &str = "kompress_compressor";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Engine {
    #[default]
    Kompress,
    Text046,
}

impl Engine {
    fn budget(self) -> Duration {
        match self {
            Self::Kompress => REQUEST_BUDGET,
            Self::Text046 => Duration::from_secs(3),
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct Launch {
    digest: String,
    executable: Executable,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum Executable {
    Kompress {
        binary: PathBuf,
        runtime: PathBuf,
        tokenizer: PathBuf,
        model: PathBuf,
    },
    // Hold the trusted local inode from router creation. A file replacement
    // (including a blocking special file) cannot be opened by a request.
    Text046(std::fs::File),
}

impl Launch {
    fn read(get: &impl Fn(&str) -> Option<OsString>, engine: Engine) -> Option<Self> {
        let path = |name: &str| {
            let path = PathBuf::from(get(name)?);
            (path.is_absolute() && path.is_file()).then_some(path)
        };
        let (prefix, name) = match engine {
            Engine::Kompress => ("HEADROOM_KOMPRESS_NATIVE", "headroom-kompress-native"),
            Engine::Text046 => ("HEADROOM_TEXT_CRUSHER_046", "headroom-text-046"),
        };
        let binary = path(&format!("{prefix}_BIN"))?;
        if binary.file_name()? != name || (engine == Engine::Text046 && binary.is_symlink()) {
            return None;
        }
        let digest = get(&format!("{prefix}_BIN_SHA256"))?.into_string().ok()?;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            digest: digest.to_ascii_lowercase(),
            executable: match engine {
                Engine::Kompress => Executable::Kompress {
                    binary,
                    runtime: path("HEADROOM_KOMPRESS_NATIVE_RUNTIME")?,
                    tokenizer: path("HEADROOM_KOMPRESS_NATIVE_TOKENIZER")?,
                    model: path("HEADROOM_KOMPRESS_NATIVE_MODEL")?,
                },
                Engine::Text046 => Executable::Text046(std::fs::File::open(binary).ok()?),
            },
        })
    }

    #[cfg(target_os = "linux")]
    fn start(self, deadline: Instant) -> Option<Process> {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        let (mut file, assets) = match self.executable {
            Executable::Kompress {
                binary,
                runtime,
                tokenizer,
                model,
            } => (
                std::fs::File::open(binary).ok()?,
                Some([runtime, tokenizer, model]),
            ),
            Executable::Text046(file) => (file, None),
        };
        let meta = file.metadata().ok()?;
        let rejected = if assets.is_some() { 0o022 } else { 0o6022 };
        if !meta.is_file()
            || meta.len() > MAX_EXECUTABLE
            || meta.permissions().mode() & rejected != 0
        {
            return None;
        }
        let mut hash = Sha256::new();
        let n = std::io::copy(&mut file.by_ref().take(MAX_EXECUTABLE + 1), &mut hash).ok()?;
        if n != meta.len()
            || format!("{:x}", hash.finalize()) != self.digest
            || Instant::now() >= deadline
        {
            return None;
        }
        // Execute the very same opened inode, not a subsequent path lookup.
        // The separately pinned Kompress worker also checks its assets.
        // TextCrusher takes no model, file, network or user-supplied arguments.
        let mut command =
            tokio::process::Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
        if let Some([runtime, tokenizer, model]) = assets {
            command
                .arg("--runtime")
                .arg(runtime)
                .arg("--tokenizer")
                .arg(tokenizer)
                .arg("--model")
                .arg(model);
        }
        let mut child = command
            .current_dir("/")
            .env_clear()
            .env("ORT_DISABLE_TELEMETRY", "1")
            .env("HEADROOM_OFFLINE", "1")
            .env("TOKENIZERS_PARALLELISM", "false")
            .env("RAYON_NUM_THREADS", "1")
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let input = child.stdin.take()?;
        let output = child.stdout.take()?;
        Some(Process {
            _child: child,
            sequence: 0,
            input,
            output: BufReader::new(output),
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn start(self, _deadline: Instant) -> Option<Process> {
        None
    }
}

struct Process {
    _child: Child,
    sequence: u64,
    input: tokio::process::ChildStdin,
    output: BufReader<tokio::process::ChildStdout>,
}

async fn exchange(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut BufReader<impl AsyncRead + Unpin>,
    body: &[u8],
) -> Option<Vec<u8>> {
    input.write_all(body).await.ok()?;
    input.write_all(b"\n").await.ok()?;
    input.flush().await.ok()?;
    let mut line = Vec::new();
    output
        .take(MAX_REPLY_BYTES as u64)
        .read_until(b'\n', &mut line)
        .await
        .ok()?;
    if line.last() != Some(&b'\n') || !output.buffer().is_empty() {
        return None;
    }
    decode_reply(200, &line)?;
    Some(line)
}

// Sub-64-word handshake: the pinned worker validates its assets, loads
// ONNX and runs its own latency canary before accepting a line. The
// exchange itself neither scores a user prompt nor writes a CCR entry.
const HANDSHAKE: &[u8] = br#"{"content":"local preflight","target_ratio":null}"#;

fn valid_handshake(line: &[u8]) -> bool {
    serde_json::from_slice::<Value>(line).is_ok_and(|body| {
        body == serde_json::json!({
            "compressed":"local preflight",
            "original_tokens":2, "compressed_tokens":2, "compression_ratio":1.0,
            "model_used":"chopratejas/kompress-v2-base"
        })
    })
}

async fn preflight(launch: Launch, deadline: Instant) -> Option<Process> {
    let mut process = tokio::task::spawn_blocking(move || launch.start(deadline))
        .await
        .ok()??;
    let line = exchange(&mut process.input, &mut process.output, HANDSHAKE).await?;
    valid_handshake(&line).then_some(process)
}

enum State {
    Launch(Launch),
    Ready(Process),
    #[cfg(test)]
    Mock(fn(&[u8]) -> Vec<u8>),
}

// None outside the Arc means off. None inside means explicitly selected but
// unavailable. We never reconnect from a request after a protocol/timeout
// failure: that would risk response cross-talk or a process restart storm.
#[derive(Clone, Default)]
pub(crate) struct Native {
    worker: Option<Arc<Mutex<Option<State>>>>,
    responses: bool,
    readiness: Option<watch::Receiver<&'static str>>,
    engine: Engine,
}

impl Native {
    pub(crate) fn from_env(has_store: bool) -> Self {
        Self::from_config(has_store, |name| std::env::var_os(name))
    }

    fn from_config(has_store: bool, get: impl Fn(&str) -> Option<OsString>) -> Self {
        let enabled = |key| get(key).is_some_and(|v| v == "1");
        let kompress = enabled("HEADROOM_KOMPRESS_NATIVE");
        let text = enabled("HEADROOM_TEXT_CRUSHER_046");
        if !has_store || !(kompress || text) {
            return Self::default();
        }
        if text {
            // Conflicting opt-ins disable both workers, not the guard against
            // falling back to another lossy prose transform.
            let spec = if kompress {
                None
            } else {
                Launch::read(&get, Engine::Text046)
            };
            return Self {
                engine: Engine::Text046,
                worker: Some(Arc::new(Mutex::new(spec.map(State::Launch)))),
                responses: enabled("HEADROOM_TEXT_CRUSHER_046_RESPONSES")
                    || (kompress && enabled("HEADROOM_KOMPRESS_RESPONSES")),
                readiness: None,
            };
        }
        let spec = Launch::read(&get, Engine::Kompress);
        let (worker, readiness) =
            if get("HEADROOM_KOMPRESS_NATIVE_PREFLIGHT").is_some_and(|v| v == "1") {
                let worker = Arc::new(Mutex::new(None));
                let rx = Self::start_preflight(worker.clone(), spec);
                (worker, Some(rx))
            } else {
                // No extra inference or child process in the existing lazy profile.
                (Arc::new(Mutex::new(spec.map(State::Launch))), None)
            };
        Self {
            engine: Engine::Kompress,
            worker: Some(worker),
            readiness,
            // Existing installations opted in to Messages and Chat only.
            // Expanding what the model can see requires a second explicit opt-in.
            responses: get("HEADROOM_KOMPRESS_RESPONSES").is_some_and(|v| v == "1"),
        }
    }

    // Reserve no request input during boot. The empty slot makes every
    // concurrent attempt return unchanged, including after startup failure.
    fn start_preflight(
        worker: Arc<Mutex<Option<State>>>,
        spec: Option<Launch>,
    ) -> watch::Receiver<&'static str> {
        let (tx, rx) = watch::channel("pending");
        let (Some(launch), Ok(runtime)) = (spec, tokio::runtime::Handle::try_current()) else {
            tx.send_replace("failed");
            return rx;
        };
        let deadline = Instant::now() + REQUEST_BUDGET;
        runtime.spawn(async move {
            let process = tokio::select! {
                biased;
                _ = tx.closed() => return,
                result = timeout_at(deadline, preflight(launch, deadline)) => result.ok().flatten(),
            };
            if let Some(process) = process.filter(|_| Instant::now() < deadline) {
                *worker.lock().await = Some(State::Ready(process));
                tx.send_replace("passed");
            } else {
                tx.send_replace("failed");
            }
        });
        rx
    }

    // This is the once-only handshake result, not a promise about any
    // later inference or worker availability. No health request launches it.
    pub(crate) fn preflight_result(&self) -> Option<&'static str> {
        let rx = self.readiness.as_ref()?;
        let closed = rx.has_changed().is_err();
        let result = *rx.borrow();
        Some(if closed && result == "pending" {
            "failed"
        } else {
            result
        })
    }

    pub(crate) fn responses_attempt(&self, config: &RequestCompressConfig) -> Option<Attempt> {
        if config.lossless || !self.responses {
            return None;
        }
        Some(Attempt {
            engine: self.engine,
            sources: None, // Responses already validates the producer on HTTP and WS.
            worker: self.worker.clone()?,
            deadline: Instant::now() + self.engine.budget(),
            verified_deadline: OnceLock::new(),
        })
    }

    pub(crate) async fn messages(
        self,
        state: &SharedState,
        parsed: &Value,
        format: WireFormat,
        config: RequestCompressConfig,
        wire_len: usize,
    ) -> Result<CompressOutcome, CompressError> {
        if config.lossless {
            return compress_request_body(parsed, format, &config, None);
        }
        let Some(worker) = self.worker else {
            return compress_request_body(parsed, format, &config, state.store.as_ref());
        };
        if wire_len > 16 * 1024 * 1024 {
            return Ok(CompressOutcome::Unchanged {
                reason: "native request limit",
            });
        }
        let state = state.clone();
        let deadline = Instant::now() + self.engine.budget();
        let parsed = parsed.clone();
        tokio::task::spawn_blocking(move || {
            let attempt = Attempt {
                engine: self.engine,
                sources: (self.engine == Engine::Text046)
                    .then(|| text_046::Sources::new(&parsed, format, &config)),
                worker,
                deadline,
                verified_deadline: OnceLock::new(),
            };
            compress_request_with_native(
                &parsed,
                format,
                &config,
                state.store.as_ref(),
                Some(&attempt),
            )
        })
        .await
        .unwrap_or(Ok(CompressOutcome::Unchanged {
            reason: "native worker unavailable",
        }))
    }
}

pub(crate) struct Attempt {
    engine: Engine,
    sources: Option<text_046::Sources>,
    worker: Arc<Mutex<Option<State>>>,
    deadline: Instant,
    verified_deadline: OnceLock<Instant>,
}

impl Attempt {
    fn io_deadline(&self) -> Instant {
        self.verified_deadline
            .get()
            .copied()
            .unwrap_or(self.deadline)
    }

    fn start(&self, launch: Launch) -> Option<Process> {
        if self.engine != Engine::Text046 {
            return launch.start(self.deadline);
        }
        let began = Instant::now();
        let worker = launch.start(self.deadline + TEXT_BOOT_ALLOWANCE)?;
        self.verified_deadline
            .set(self.deadline + began.elapsed().min(TEXT_BOOT_ALLOWANCE))
            .ok()?;
        (Instant::now() < self.io_deadline()).then_some(worker)
    }

    pub(crate) fn protects(&self, result: &Value, id: Option<&str>, name: Option<&str>) -> bool {
        self.sources
            .as_ref()
            .is_some_and(|s| !s.allows(result, id, name))
    }

    fn post<T>(&self, body: &[u8], accept: impl FnOnce(Vec<u8>, u64) -> Option<T>) -> Option<T> {
        if body.len() >= MAX_REPLY_BYTES || Instant::now() >= self.io_deadline() {
            return None;
        }
        // At most one in-flight request, no queue of copies of tool results.
        let mut slot = self.worker.try_lock().ok()?;
        let mut process = match slot.take()? {
            State::Launch(launch) => self.start(launch)?,
            State::Ready(process) => process,
            #[cfg(test)]
            State::Mock(reply) => {
                *slot = Some(State::Mock(reply));
                return accept(reply(body), 1);
            }
        };
        let line = tokio::runtime::Handle::current()
            .block_on(async {
                timeout_at(
                    self.io_deadline(),
                    exchange(&mut process.input, &mut process.output, body),
                )
                .await
            })
            .ok()??;
        process.sequence = process.sequence.checked_add(1)?;
        let result = accept(line, process.sequence)?;
        *slot = Some(State::Ready(process));
        Some(result)
    }

    pub(crate) fn compress(
        &self,
        original: &str,
        query: &str,
        target_ratio: f64,
        store: &CompressionStore,
    ) -> Option<(String, String, &'static str)> {
        // Do not split hidden tag blocks or feed oversized records to a worker.
        if original.len() >= MAX_REPLY_BYTES || original.contains('<') {
            return None;
        }
        if self.engine == Engine::Text046 {
            return text_046::compress(self, original, query, target_ratio, store);
        }
        let counter = EstimatingTokenCounter::default();
        let req = KompressRequest {
            content: original,
            target_ratio: None,
        };
        let result = req.compress_with(
            None,
            |_, body| self.post(body, |line, _| Some((200, line))),
            |text| counter.count_text(text),
            |key, source, compressed| {
                let saved = store
                    .store_original(
                        source,
                        compressed,
                        counter.count_text(source) as i64,
                        counter.count_text(compressed) as i64,
                        None,
                        Some(STRATEGY),
                    )
                    .ok()?;
                if saved != key {
                    return None;
                }
                Some(store.retrieve(key)?.original_content)
            },
        );
        match result {
            Cow::Owned(text) => Some((text, headroom_core::ccr::ccr_hash(original), STRATEGY)),
            Cow::Borrowed(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_is_explicit_and_requires_an_absolute_pinned_worker() {
        let off = Native::from_config(true, |_| None);
        assert!(off.worker.is_none());
        assert!(Native::from_config(false, |_| Some("1".into()))
            .worker
            .is_none());
        let invalid = Native::from_config(true, |_| Some("1".into()));
        assert!(invalid.worker.unwrap().try_lock().unwrap().is_none());
    }

    #[test]
    fn preflight_is_opt_in_and_does_not_replace_missing_workers() {
        for (store, enabled, flag, result) in [
            (false, "1", "1", None),
            (true, "0", "1", None),
            (true, "1", "true", None),
            (true, "1", "0", None),
            (true, "1", "1", Some("failed")),
        ] {
            let native = Native::from_config(store, |name| match name {
                "HEADROOM_KOMPRESS_NATIVE" => Some(enabled.into()),
                "HEADROOM_KOMPRESS_NATIVE_PREFLIGHT" => Some(flag.into()),
                _ => None,
            });
            assert_eq!(native.preflight_result(), result);
            if let Some(worker) = &native.worker {
                assert!(worker.try_lock().unwrap().is_none());
            }
        }
    }

    #[test]
    fn preflight_validates_the_worker_echo_and_metadata() {
        let request: Value = serde_json::from_slice(HANDSHAKE).unwrap();
        assert_eq!(request["content"], "local preflight");
        let reply = serde_json::json!({
            "compressed":"local preflight", "original_tokens":2, "compressed_tokens":2,
            "compression_ratio":1.0, "model_used":"chopratejas/kompress-v2-base"
        });
        assert!(valid_handshake(&serde_json::to_vec(&reply).unwrap()));
        for key in reply.as_object().unwrap().keys() {
            let mut bad = reply.clone();
            bad[key] = Value::Null;
            assert!(!valid_handshake(&serde_json::to_vec(&bad).unwrap()));
        }
        assert!(!valid_handshake(b"{}"));
    }

    #[test]
    fn responses_need_both_flags_and_stateful_lossy_mode() {
        let config = RequestCompressConfig::default();
        for (stores, native, responses, expected) in [
            (true, "1", "1", true),
            (true, "0", "1", false),
            (true, "1", "0", false),
            (false, "1", "1", false),
        ] {
            let worker = Native::from_config(stores, |key| match key {
                "HEADROOM_KOMPRESS_NATIVE" => Some(native.into()),
                "HEADROOM_KOMPRESS_RESPONSES" => Some(responses.into()),
                _ => None,
            });
            assert_eq!(worker.responses_attempt(&config).is_some(), expected);
            let mut lossless = config.clone();
            lossless.lossless = true;
            assert!(worker.responses_attempt(&lossless).is_none());
        }
    }

    #[tokio::test]
    async fn framed_io_rejects_ambiguous_oversize_and_incomplete_replies() {
        for input in [
            b"{\"compressed\":\"ok\"}\n".to_vec(),
            b"{\"compressed\":\"bad\"}".to_vec(),
            b"{\"compressed\":\"bad\",\"compressed\":\"ok\"}\n".to_vec(),
            b"{\"compressed\":\"one\"}\n{\"compressed\":\"two\"}\n".to_vec(),
            vec![b'x'; MAX_REPLY_BYTES + 1],
        ] {
            let mut response = BufReader::new(input.as_slice());
            let mut sent = Vec::new();
            let result = exchange(&mut sent, &mut response, b"{}").await;
            assert_eq!(sent, b"{}\n");
            assert_eq!(result.is_some(), input == b"{\"compressed\":\"ok\"}\n");
        }
    }

    #[tokio::test]
    async fn stalled_reply_obeys_absolute_deadline() {
        let (rx, _tx) = tokio::io::duplex(256);
        let mut reader = BufReader::new(rx);
        let mut out = Vec::new();
        let result = timeout_at(Instant::now(), exchange(&mut out, &mut reader, b"{}")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn native_tool_result_requires_verified_recovery_and_honors_protections() {
        use crate::server::{ProxyConfig, ProxyState};
        use headroom_core::ccr::{ccr_hash, kompress_words_marker};
        use serde_json::json;
        let original = "The quick brown fox jumps over the lazy dog. ".repeat(96);
        let parsed = json!({"messages":[
            {"role":"user","content":original},
            {"role":"tool","tool_call_id":"a","content":original}
        ]});
        let config = RequestCompressConfig {
            protect_recent: 0,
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
        let worker = Arc::new(Mutex::new(Some(State::Mock(|body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(
                request["content"],
                "The quick brown fox jumps over the lazy dog. ".repeat(96)
            );
            assert_eq!(request["target_ratio"], Value::Null);
            br#"{"compressed":"quick fox"}"#.to_vec()
        }))));
        let native = Native {
            engine: Engine::Kompress,
            worker: Some(worker.clone()),
            responses: false,
            readiness: None,
        };
        let run = |cfg| {
            native
                .clone()
                .messages(&state, &parsed, WireFormat::OpenAi, cfg, 8192)
        };
        let guard = worker.lock().await;
        assert!(matches!(
            run(config.clone()).await.unwrap(),
            CompressOutcome::Unchanged { .. }
        ));
        drop(guard);
        for protected in [
            RequestCompressConfig {
                lossless: true,
                ..config.clone()
            },
            RequestCompressConfig {
                protect_recent: 1,
                ..config.clone()
            },
            RequestCompressConfig {
                frozen_message_count: 2,
                ..config.clone()
            },
            RequestCompressConfig {
                protect_all_tool_results: true,
                ..config.clone()
            },
        ] {
            assert!(matches!(
                run(protected).await.unwrap(),
                CompressOutcome::Unchanged { .. }
            ));
        }
        let hash = ccr_hash(&original);
        let store = state.store.as_ref().unwrap();
        assert!(store.retrieve(&hash).is_none());
        let CompressOutcome::Compressed { body, summary } = run(config.clone()).await.unwrap()
        else {
            panic!("native output missing")
        };
        assert_eq!(summary.strategies, [STRATEGY]);
        assert_eq!(summary.ccr_hashes.as_slice(), std::slice::from_ref(&hash));
        assert_eq!(body["messages"][0], parsed["messages"][0]);
        assert_eq!(
            body["messages"][1]["content"],
            format!("quick fox{}", kompress_words_marker(864, 2, 1, &hash))
        );
        assert_eq!(store.retrieve(&hash).unwrap().original_content, original);
        *worker.lock().await = Some(State::Mock(|_| br#"{"compressed":"invented"}"#.to_vec()));
        assert!(matches!(
            run(config).await.unwrap(),
            CompressOutcome::Unchanged { .. }
        ));
    }
}
