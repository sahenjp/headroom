// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors
// Adapted from headroomlabs-ai/headroom v0.46.0, af9f752. See ../NOTICE.
// Local changes: explicit verified loader, two ORT threads, no Hub/cache path.

//! Word-level Kompress inference with pinned, local ModernBERT and int8 ONNX files.
//! The caller owns any CCR store and the decision to publish a lossy result.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

use ort::session::Session;
use ort::value::Tensor;
use thiserror::Error;
use tokenizers::tokenizer::TruncationParams;
use tokenizers::{EncodeInput, InputSequence, Tokenizer};

// ─── Tunable defaults (parity-pinned to kompress-v2-base) ───────────────

/// HuggingFace repo holding the trained ONNX weights.
pub const DEFAULT_MODEL_ID: &str = "chopratejas/kompress-v2-base";
/// HuggingFace repo holding the tokenizer Kompress reuses.
pub const DEFAULT_TOKENIZER_REPO: &str = "answerdotai/ModernBERT-base";
pub const DEFAULT_MODEL_REVISION: &str = "b1563631b35bfdcee37587ad530147497d820d4c";
pub const DEFAULT_TOKENIZER_REVISION: &str = "8949b909ec900327062f0ebf497f51aef5e6f0c8";
/// Words per inference chunk. Coupled to the model's training window;
/// kompress-v2-base was trained for 350.
pub const DEFAULT_CHUNK_WORDS: usize = 350;
/// Keep a word when its max per-token score exceeds this. Matches the
/// ONNX `get_keep_mask` hard-coded `> 0.5`.
pub const DEFAULT_SCORE_THRESHOLD: f32 = 0.5;
/// Floor under [`KompressConfig::min_words`]: inputs shorter than this many
/// words always pass through, whatever the config says.
pub const MIN_WORDS: usize = 10;
/// Default [`KompressConfig::min_words`], Python's `min_input_words`.
/// Word-dropping below this size is a net loss: a retrieval marker alone is
/// ~20 words, and short blocks are disproportionately instruction-like
/// (banners, section headers) where dropped words read as garbling.
pub const DEFAULT_MIN_INPUT_WORDS: usize = 64;
/// Max ModernBERT sequence length per chunk (truncation bound).
pub const MAX_SEQ_LEN: usize = 512;

/// Configuration for [`Kompress`]. Field defaults match kompress-v2-base;
/// domain-specific models override `model_id` + `chunk_words` together.
#[derive(Debug, Clone)]
pub struct KompressConfig {
    pub model_id: String,
    pub tokenizer_repo: String,
    pub chunk_words: usize,
    pub score_threshold: f32,
    /// Inputs with fewer words pass through untouched. Values below
    /// [`MIN_WORDS`] are raised to it.
    pub min_words: usize,
}

impl Default for KompressConfig {
    fn default() -> Self {
        Self {
            model_id: DEFAULT_MODEL_ID.to_string(),
            tokenizer_repo: DEFAULT_TOKENIZER_REPO.to_string(),
            chunk_words: DEFAULT_CHUNK_WORDS,
            score_threshold: DEFAULT_SCORE_THRESHOLD,
            min_words: DEFAULT_MIN_INPUT_WORDS,
        }
    }
}

/// Result of a Kompress compression. Mirrors the Python `KompressResult`
/// fields that the proxy path populates (CCR `cache_key` is owned by the
/// dispatcher, not this engine).
#[derive(Debug, Clone, PartialEq)]
pub struct KompressResult {
    pub compressed: String,
    pub original: String,
    /// Whitespace-split word count of the input.
    pub original_tokens: usize,
    /// Word count of the output.
    pub compressed_tokens: usize,
    /// `compressed_tokens / original_tokens`, computed in f64 to match the
    /// Python reference's `float` division bit-for-bit.
    pub compression_ratio: f64,
    pub model_used: String,
}

impl KompressResult {
    /// Words dropped (never negative).
    pub fn tokens_saved(&self) -> usize {
        self.original_tokens.saturating_sub(self.compressed_tokens)
    }

    /// True when nothing was compressed (output == input word stream).
    pub fn is_passthrough(&self) -> bool {
        self.compressed_tokens == self.original_tokens
    }
}

/// Per-call options for [`Kompress::compress_with`], mirroring the keyword
/// arguments of Python's `KompressCompressor.compress()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct CompressOptions {
    /// Keep the top `target_ratio` fraction of words by score instead of
    /// the threshold rule. The proxy never sets this.
    pub target_ratio: Option<f64>,
    /// When the request began, so every block of one request shares one
    /// `HEADROOM_COMPRESSION_DEADLINE_MS` deadline (#3693). `None` starts
    /// the clock at this call.
    pub deadline_started_at: Option<Instant>,
    /// Lowers this call's time budget to what the caller's request-scoped
    /// ML budget has left (#3721).
    pub time_budget_cap: Option<Duration>,
}

#[derive(Debug, Error)]
pub enum KompressError {
    #[error("failed to load tokenizer for `{repo}`: {source}")]
    Tokenizer {
        repo: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("no loadable ONNX artifact in `{model_id}` (tried {tried:?}): {source}")]
    Onnx {
        model_id: String,
        tried: Vec<String>,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

// ─── Compressor ─────────────────────────────────────────────────────────

/// A loaded Kompress model + tokenizer. Construct once (model load is
/// expensive) and share; `compress` takes `&self`.
///
/// One inference runs at a time, through an execution slot with a bounded
/// wait — matching the Python reference, which caps ONNX execution to one
/// concurrent call (the CPU provider does not parallelize the batch
/// dimension for this model). The session `Mutex` only provides the
/// `&mut Session` that `run` needs.
pub struct Kompress {
    config: KompressConfig,
    tokenizer: Tokenizer,
    session: Mutex<Session>,
    /// `Some(n)` when the loaded ONNX has a **fixed** sequence dimension (a
    /// static `[1, n]` input), in which case `ChunkScorer::score` right-pads every
    /// chunk to `n`. `None` for the usual dynamic-`seq` models, which take the
    /// chunk's natural length. Detected from the session's `input_ids` shape
    /// (see [`detect_static_seq`]). The static path exists for execution
    /// providers that cannot compile dynamic shapes (OpenVINO NPU); masked
    /// padding leaves the real-token scores unchanged, so output is identical.
    static_seq: Option<usize>,
    /// Per-instance safety state: the execution slot and the cached
    /// request deadline.
    guards: Guards,
}

impl std::fmt::Debug for Kompress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kompress")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Inspect a built session's `input_ids` input: return `Some(n)` if its
/// sequence dimension is a fixed `n > 0` (a static-shape model), else `None`
/// (dynamic `seq`). ONNX inputs are `[batch, seq]`; a dynamic dim is reported
/// as `-1` by ONNX Runtime.
fn detect_static_seq(session: &Session) -> Option<usize> {
    let outlet = session.inputs().iter().find(|o| o.name() == "input_ids")?;
    let seq = *outlet.dtype().tensor_shape()?.get(1)?;
    (seq > 0).then_some(seq as usize)
}

impl Kompress {
    /// Wrap built artifacts into a `Kompress`, detecting whether the loaded
    /// model has a static sequence length (so `ChunkScorer::score` knows to pad).
    fn assemble(config: KompressConfig, tokenizer: Tokenizer, session: Session) -> Self {
        let static_seq = detect_static_seq(&session);
        Self {
            config,
            tokenizer,
            session: Mutex::new(session),
            static_seq,
            guards: Guards::default(),
        }
    }

    /// Build from local artifact paths — no network. Used by tests and
    /// the parity harness against the on-disk HuggingFace cache.
    pub fn from_files(
        tokenizer_path: impl AsRef<Path>,
        onnx_path: impl AsRef<Path>,
        config: KompressConfig,
    ) -> Result<Self, KompressError> {
        let tokenizer = load_tokenizer(tokenizer_path.as_ref(), &config.tokenizer_repo)?;
        let session = build_session(onnx_path.as_ref()).map_err(|e| KompressError::Onnx {
            model_id: config.model_id.clone(),
            tried: vec![onnx_path.as_ref().display().to_string()],
            source: e,
        })?;
        Ok(Self::assemble(config, tokenizer, session))
    }

    /// Model-decides compression (the proxy path): keep words scoring
    /// above `config.score_threshold`.
    pub fn compress(&self, content: &str) -> KompressResult {
        self.compress_with(content, CompressOptions::default())
    }

    /// Forced-ratio compression: keep the top `target_ratio` fraction of
    /// words by score (at least one). `None` defers to the threshold path.
    /// The proxy never sets this — only the user-facing API does.
    pub fn compress_with_ratio(&self, content: &str, target_ratio: Option<f64>) -> KompressResult {
        self.compress_with(
            content,
            CompressOptions {
                target_ratio,
                ..CompressOptions::default()
            },
        )
    }

    /// [`Self::compress`] with the per-call options Python's `compress()`
    /// takes: a forced ratio, the request-scoped deadline origin, and a cap
    /// on this call's time budget.
    pub fn compress_with(&self, content: &str, options: CompressOptions) -> KompressResult {
        compress_words(self, &self.guards, &self.config, content, options)
    }

    /// Probe inference latency and disable ML compression for this instance
    /// when it is too slow to finish inside a request (see
    /// `HEADROOM_KOMPRESS_CANARY_SECONDS`, default 5 s). Blocking, seconds on
    /// slow hardware: run it off the request path, after loading.
    pub fn run_canary(&self) {
        run_canary(self, &self.guards);
    }

    /// False once a failed canary or the failure latch has turned ML
    /// compression off for this instance: every call then passes through.
    pub fn is_enabled(&self) -> bool {
        self.guards.degraded.get().is_none()
    }

    /// Expose the active config (read-only).
    pub fn config(&self) -> &KompressConfig {
        &self.config
    }
}

// ─── Python-compatible text handling ────────────────────────────────────

/// `str.isspace()`: Unicode `White_Space` plus the four ASCII information
/// separators (`\x1c`-`\x1f`), which Python splits on and Rust does not.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Split into words like Python's `str.split()`, plus each word's source
/// line (lines split on `\n` only, as `content.split("\n")` does).
///
/// Reconstruction must never join words from different source lines onto
/// one line: that glues unrelated facts together (#3099).
fn words_by_line(content: &str) -> (Vec<&str>, Vec<usize>) {
    let mut words = Vec::new();
    let mut line_ids = Vec::new();
    for (line_idx, line) in content.split('\n').enumerate() {
        for word in line.split(py_isspace).filter(|w| !w.is_empty()) {
            words.push(word);
            line_ids.push(line_idx);
        }
    }
    (words, line_ids)
}

/// Rejoin kept words in order: a space between words of one source line, a
/// newline wherever consecutive kept words crossed a line boundary.
fn join_kept_words_by_line(
    words: &[&str],
    line_ids: &[usize],
    kept_ids: &BTreeSet<usize>,
) -> String {
    let mut out = String::new();
    let mut prev_line: Option<usize> = None;
    for &i in kept_ids {
        if let Some(prev) = prev_line {
            out.push(if line_ids[i] == prev { ' ' } else { '\n' });
        }
        out.push_str(words[i]);
        prev_line = Some(line_ids[i]);
    }
    out
}

/// `HEADROOM_KOMPRESS_MUST_KEEP=0` turns off the must-keep pattern and the
/// tabular-row protection; anything else (or unset) leaves both on. Read per
/// call, as Python does.
fn must_keep_enabled() -> bool {
    std::env::var("HEADROOM_KOMPRESS_MUST_KEEP").map_or(true, |v| v != "0")
}

/// Python `re` `\w` for a `str` pattern: `str.isalnum()` (letters and
/// numerics) or `_`. Not Rust's `\w`, which also takes combining marks.
fn py_is_word(c: char) -> bool {
    static NON_ASCII: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}]$").expect("valid regex"));
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || c == '_';
    }
    let mut buf = [0u8; 4];
    NON_ASCII.is_match(c.encode_utf8(&mut buf))
}

/// Directive words and boolean connectives the must-keep pattern pins,
/// matched case-insensitively as whole words. Dropping one inverts or
/// rewrites the surrounding instruction ("do not guess"), it does not
/// shorten it (#3545).
const MUST_KEEP_WORDS: &[&str] = &[
    "not",
    "never",
    "none",
    "cannot",
    "can't",
    "don't",
    "doesn't",
    "didn't",
    "won't",
    "shouldn't",
    "mustn't",
    "isn't",
    "aren't",
    "avoid",
    "refuse",
    "prohibited",
    "forbidden",
    "disallow",
    "unless",
    "except",
    "without",
    "must",
    "should",
    "shall",
    "required",
    "always",
    "only",
    "mandatory",
    "and",
    "or",
    "nor",
    "xor",
];

/// Whether `word` matches Python's `_KOMPRESS_MUST_KEEP_RE` anywhere (a
/// `re.search`): hex ids, standalone numbers, ALLCAPS, dotted paths, unix
/// paths, file extensions, CLI flags, CamelCase, and [`MUST_KEEP_WORDS`].
/// These carry meaning an agent cannot reconstruct, so the model never drops
/// them. Hand-written because two alternatives need look-around, which the
/// `regex` crate lacks; each branch is the search-equivalent of its
/// alternative, with Python's Unicode `\w`, `\d` and `\b`.
fn is_must_keep(word: &str) -> bool {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d+(?:\.\d+)?").expect("valid regex"));
    let c: Vec<char> = word.chars().collect();
    let n = c.len();
    let at = |i: usize| c.get(i).copied();
    let word_at = |i: usize| at(i).is_some_and(py_is_word);
    let lower_az = |x: char| x.is_ascii_lowercase();
    let lower_az09_ = |x: char| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '_';
    // Index of the first char at or after `i` that fails `pred`.
    let run_end =
        |i: usize, pred: &dyn Fn(char) -> bool| (i..n).find(|&j| !pred(c[j])).unwrap_or(n);

    for i in 0..n {
        let starts_word = i == 0 || !py_is_word(c[i - 1]);
        // \b0x[0-9A-Fa-f]+\b
        if starts_word && c[i] == '0' && at(i + 1) == Some('x') {
            let end = run_end(i + 2, &|x| x.is_ascii_hexdigit());
            if end > i + 2 && !word_at(end) {
                return true;
            }
        }
        // [A-Z_]{2,}
        let caps = |x: char| x.is_ascii_uppercase() || x == '_';
        if caps(c[i]) && at(i + 1).is_some_and(caps) {
            return true;
        }
        if c[i] == '.' && i + 1 < n {
            // [a-z_][a-z0-9_]*\.[a-z0-9_]+
            if lower_az09_(c[i + 1])
                && c[..i]
                    .iter()
                    .rev()
                    .take_while(|&&x| lower_az09_(x))
                    .any(|&x| lower_az(x) || x == '_')
            {
                return true;
            }
            // \.[a-z]{2,4}\b
            let end = run_end(i + 1, &lower_az);
            if (2..=4).contains(&(end - i - 1)) && !word_at(end) {
                return true;
            }
        }
        // /[a-z0-9/._-]{2,}
        let path = |x: char| lower_az09_(x) || matches!(x, '/' | '.' | '-');
        if c[i] == '/' && at(i + 1).is_some_and(path) && at(i + 2).is_some_and(path) {
            return true;
        }
        // --?[a-z][\w-]*
        if c[i] == '-' && at(i + 1).is_some_and(lower_az) {
            return true;
        }
        // \b[A-Z][a-z]+[A-Z]\w*
        if starts_word
            && c[i].is_ascii_uppercase()
            && at(i + 1).is_some_and(lower_az)
            && at(run_end(i + 1, &lower_az)).is_some_and(|x| x.is_ascii_uppercase())
        {
            return true;
        }
        // (?i:\b(?:not|never|...|xor)\b)
        if starts_word
            && MUST_KEEP_WORDS.iter().any(|w| {
                let len = w.chars().count();
                i + len <= n
                    && w.chars()
                        .zip(&c[i..i + len])
                        .all(|(p, &t)| py_ignorecase_eq(p, t))
                    && !word_at(i + len)
            })
        {
            return true;
        }
    }

    // (?<![\w.])\d+(?:\.\d+)?(?![\w.]): the leftmost-longest number at
    // each run start is the only candidate Python's backtracking can accept.
    let boundary = |x: Option<char>| !x.is_some_and(|x| x == '.' || py_is_word(x));
    NUMBER.find_iter(word).any(|m| {
        boundary(word[..m.start()].chars().next_back()) && boundary(word[m.end()..].chars().next())
    })
}

/// Python `re.IGNORECASE` equality of an ASCII pattern char `p` with a text
/// char `t`: simple lowercase mapping, plus the two extra folds `sre` applies
/// to ASCII letters (`ı` matches `i`, `ſ` matches `s`).
fn py_ignorecase_eq(p: char, t: char) -> bool {
    if p == t {
        return true;
    }
    if !p.is_ascii_alphabetic() {
        return false;
    }
    let lower = match t {
        '\u{130}' => 'i', // İ: simple lowercase is `i` (the full mapping adds U+0307)
        '\u{131}' => 'i',
        '\u{17f}' => 's',
        _ => {
            let mut l = t.to_lowercase();
            match (l.next(), l.next()) {
                (Some(x), None) => x,
                _ => return false,
            }
        }
    };
    lower == p.to_ascii_lowercase()
}

/// Add the must-keep words of a chunk (global indices) to `kept_ids`, unless
/// [`must_keep_enabled`] is off.
fn add_must_keep_words(kept_ids: &mut BTreeSet<usize>, chunk_words: &[&str], chunk_start: usize) {
    if !must_keep_enabled() {
        return;
    }
    for (i, w) in chunk_words.iter().enumerate() {
        if is_must_keep(w) {
            kept_ids.insert(chunk_start + i);
        }
    }
}

/// Lines in a run of at least 3 consecutive lines that share a column count
/// of at least 3, where columns are separated by 2+ whitespace characters
/// (`ls -l`, `ps`, fixed-width tables). Such rows are kept whole (#3099).
/// Empty when [`must_keep_enabled`] is off.
fn tabular_protected_line_ids(content: &str) -> HashSet<usize> {
    let mut protected = HashSet::new();
    if !must_keep_enabled() {
        return protected;
    }
    let cols: Vec<usize> = content.split('\n').map(column_count).collect();
    let mut run_start = 0;
    for i in 1..=cols.len() {
        if i == cols.len() || cols[i] != cols[run_start] {
            if cols[run_start] >= 3 && i - run_start >= 3 {
                protected.extend(run_start..i);
            }
            run_start = i;
        }
    }
    protected
}

/// `len(re.split(r"\s{2,}", line.strip()))`, or 0 for a blank line.
fn column_count(line: &str) -> usize {
    let stripped = line.trim_matches(py_isspace);
    if stripped.is_empty() {
        return 0;
    }
    let mut columns = 1;
    let mut run = 0;
    for c in stripped.chars() {
        if py_isspace(c) {
            run += 1;
        } else {
            if run >= 2 {
                columns += 1;
            }
            run = 0;
        }
    }
    columns
}

// ─── Safety bounds ──────────────────────────────────────────────────────
//
// Ports of the Python reference's wall-clock and overload guards. Defaults
// sit well under the proxy's 30 s compression-stage timeout, so a slow model
// gives up (passes through) before the request is abandoned. Environment
// variables are read with Python's semantics, so one setting governs both.

/// Wall-clock budget for one call, seconds (`<= 0` disables).
const TIME_BUDGET_ENV: &str = "HEADROOM_KOMPRESS_TIME_BUDGET_SECONDS";
const DEFAULT_TIME_BUDGET_SECONDS: f64 = 20.0;
/// Max wait for the execution slot, seconds (`<= 0` disables this bound).
const ACQUIRE_TIMEOUT_ENV: &str = "HEADROOM_KOMPRESS_ACQUIRE_TIMEOUT_SECONDS";
const DEFAULT_ACQUIRE_TIMEOUT_SECONDS: f64 = 5.0;
/// Second bound on the slot wait, milliseconds (negative means don't wait).
const EXECUTION_WAIT_MS_ENV: &str = "HEADROOM_KOMPRESS_EXECUTION_TIMEOUT_MS";
const DEFAULT_EXECUTION_WAIT_MS: i64 = 3000;
/// Request-scoped deadline, milliseconds (`0` disables). Shared with the
/// rest of the compression pipeline.
const REQUEST_DEADLINE_ENV: &str = "HEADROOM_COMPRESSION_DEADLINE_MS";
const DEFAULT_REQUEST_DEADLINE_SECONDS: f64 = 20.0;

/// Python's `_env_float`: `None` when unset or blank, or (with a warning)
/// when not a number.
fn env_float(name: &str) -> Option<f64> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<f64>() {
        Ok(v) => Some(v),
        Err(_) => {
            tracing::warn!(env = name, value = %raw, "must be a number; ignoring");
            None
        }
    }
}

/// `default` when `name` is unset, the value when positive, else `None`.
fn positive_env_or(name: &str, default: f64) -> Option<f64> {
    match env_float(name) {
        None => Some(default),
        Some(v) if v > 0.0 => Some(v),
        Some(_) => None,
    }
}

fn acquire_timeout_seconds() -> Option<f64> {
    positive_env_or(ACQUIRE_TIMEOUT_ENV, DEFAULT_ACQUIRE_TIMEOUT_SECONDS)
}

/// The per-call budget, lowered to `cap` when the caller has less to give.
fn capped_time_budget(cap: Option<f64>) -> Option<f64> {
    let budget = positive_env_or(TIME_BUDGET_ENV, DEFAULT_TIME_BUDGET_SECONDS);
    match (budget, cap.map(|c| c.max(0.0))) {
        (budget, None) => budget,
        (None, cap) => cap,
        (Some(b), Some(c)) => Some(b.min(c)),
    }
}

fn execution_wait_budget_seconds() -> f64 {
    let Ok(raw) = std::env::var(EXECUTION_WAIT_MS_ENV) else {
        return DEFAULT_EXECUTION_WAIT_MS as f64 / 1000.0;
    };
    match raw.trim().parse::<i64>() {
        Ok(ms) if ms < 0 => {
            tracing::warn!(
                env = EXECUTION_WAIT_MS_ENV,
                value = %raw,
                "negative; not waiting for a busy execution slot"
            );
            0.0
        }
        Ok(ms) => ms as f64 / 1000.0,
        Err(_) => {
            tracing::warn!(env = EXECUTION_WAIT_MS_ENV, value = %raw, "invalid; using the default");
            DEFAULT_EXECUTION_WAIT_MS as f64 / 1000.0
        }
    }
}

fn request_deadline_seconds() -> f64 {
    match std::env::var(REQUEST_DEADLINE_ENV) {
        Err(_) => DEFAULT_REQUEST_DEADLINE_SECONDS,
        Ok(raw) => raw
            .trim()
            .parse::<f64>()
            .map_or(DEFAULT_REQUEST_DEADLINE_SECONDS, |ms| {
                (ms / 1000.0).max(0.0)
            }),
    }
}

/// First give-up is a warning with the knobs to turn; repeats are debug, so
/// a persistently slow machine doesn't log once per message.
fn log_giveup(reason: &str, n_words: usize) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if WARNED.swap(true, Ordering::Relaxed) {
        tracing::debug!(event = "kompress_giveup", reason, n_words);
    } else {
        tracing::warn!(
            event = "kompress_giveup",
            reason,
            n_words,
            "Kompress giving up; content passes through uncompressed. If this \
             persists, inference is too slow for inline compression: tune {TIME_BUDGET_ENV} / \
             {ACQUIRE_TIMEOUT_ENV} or disable Kompress"
        );
    }
}

/// One model execution at a time, with a bounded wait: Python's execution
/// semaphore (`HEADROOM_KOMPRESS_MAX_CONCURRENT` defaults to 1, and the one
/// ONNX session here can only run one call anyway). Without the bound, one
/// pathologically slow inference would queue every later request behind it.
#[derive(Default)]
struct ExecGate {
    busy: Mutex<bool>,
    freed: Condvar,
}

/// Holds the [`ExecGate`] until dropped.
struct ExecSlot<'a>(&'a ExecGate);

impl ExecGate {
    fn lock(&self) -> MutexGuard<'_, bool> {
        self.busy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take the slot, waiting at most `timeout` (`None` waits for as long as
    /// it takes; zero only takes a free slot). `None` when it stayed busy.
    fn acquire(&self, timeout: Option<Duration>) -> Option<ExecSlot<'_>> {
        let mut busy = self.lock();
        match timeout {
            None => {
                while *busy {
                    busy = self
                        .freed
                        .wait(busy)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            Some(timeout) => {
                if *busy && !timeout.is_zero() {
                    busy = self
                        .freed
                        .wait_timeout_while(busy, timeout, |busy| *busy)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0;
                }
                if *busy {
                    return None;
                }
            }
        }
        *busy = true;
        Some(ExecSlot(self))
    }
}

impl Drop for ExecSlot<'_> {
    fn drop(&mut self) {
        *self.0.lock() = false;
        self.0.freed.notify_one();
    }
}

/// Safety state one [`Kompress`] instance carries across calls.
#[derive(Default)]
struct Guards {
    gate: ExecGate,
    /// `HEADROOM_COMPRESSION_DEADLINE_MS` in seconds, read on first use:
    /// operator config, not re-read per call (as in Python).
    deadline_s: OnceLock<f64>,
    /// Why ML compression is off for the rest of the process (failed
    /// canary, or the failure latch); every call then passes through.
    degraded: OnceLock<String>,
    /// Consecutive failed calls, reset by any call that compressed.
    failures: AtomicU32,
}

/// Consecutive inference failures before Kompress latches to passthrough for
/// the rest of the process: rides out a transient error, but catches a model
/// that is broken for this install within the first few requests.
const INFERENCE_FAILURE_LATCH: u32 = 3;

impl Guards {
    /// Count a failed call and, at [`INFERENCE_FAILURE_LATCH`] in a row,
    /// disable ML compression. A model that fails every call would otherwise
    /// log one warning per request forever while nothing gets compressed.
    fn record_failure(&self, error: &BoxError) {
        let failures = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if self.degraded.get().is_some() {
            return;
        }
        if failures < INFERENCE_FAILURE_LATCH {
            tracing::warn!(
                event = "kompress_inference_failed",
                failures,
                latch = INFERENCE_FAILURE_LATCH,
                error = %error,
                "Kompress compression failed; passing the input through"
            );
            return;
        }
        let reason = format!("{failures} consecutive inference failures: {error}");
        if self.degraded.set(reason).is_ok() {
            tracing::error!(
                event = "kompress_degraded",
                failures,
                error = %error,
                "Kompress inference failed {failures} times in a row; ML compression is \
                 DISABLED for this run and content passes through uncompressed"
            );
        }
    }
}

/// Startup canary threshold, seconds: a probe inference slower than this
/// disables Kompress (`<= 0` disables the check).
const CANARY_THRESHOLD_ENV: &str = "HEADROOM_KOMPRESS_CANARY_SECONDS";
const DEFAULT_CANARY_THRESHOLD_SECONDS: f64 = 5.0;
const CANARY_SENTENCE: &str = "Headroom probes model latency at startup so a degraded runtime is \
     detected before live traffic depends on it.";
/// Words in the canary probe, sized like a small real chunk.
const CANARY_WORDS: usize = 120;

/// Time one inference over the canary probe (the slot wait excluded).
fn timed_canary(scorer: &impl ChunkScorer, guards: &Guards) -> Result<Duration, BoxError> {
    let words: Vec<&str> = CANARY_SENTENCE
        .split_whitespace()
        .cycle()
        .take(CANARY_WORDS)
        .collect();
    let encoded = scorer.encode(&words)?;
    let _slot = guards.gate.acquire(None);
    let started = Instant::now();
    scorer.score(encoded)?;
    Ok(started.elapsed())
}

/// The startup canary: a machine where one small inference takes seconds
/// (degraded ONNX runtimes on Windows) can never compress inside the
/// proxy's stage timeout, so it passes everything through instead of timing
/// out every request. One retry, since the first run pays one-off warmup.
/// A probe that errors is skipped: `compress` handles a broken model.
fn run_canary(scorer: &impl ChunkScorer, guards: &Guards) {
    let Some(threshold) = positive_env_or(CANARY_THRESHOLD_ENV, DEFAULT_CANARY_THRESHOLD_SECONDS)
    else {
        return;
    };
    let probe = || -> Result<f64, BoxError> {
        let elapsed = timed_canary(scorer, guards)?.as_secs_f64();
        if elapsed > threshold {
            return Ok(timed_canary(scorer, guards)?.as_secs_f64());
        }
        Ok(elapsed)
    };
    let elapsed = match probe() {
        Ok(elapsed) => elapsed,
        Err(e) => {
            tracing::debug!(event = "kompress_canary_skipped", error = %e);
            return;
        }
    };
    if elapsed <= threshold {
        tracing::debug!(event = "kompress_canary", elapsed_s = elapsed);
        return;
    }
    let reason = format!("canary inference took {elapsed:.1}s (threshold {threshold:.1}s)");
    if guards.degraded.set(reason).is_ok() {
        tracing::warn!(
            event = "kompress_degraded",
            elapsed_s = elapsed,
            threshold_s = threshold,
            "Kompress canary inference took {elapsed:.1}s ({CANARY_WORDS}-word probe); ML \
             compression is DISABLED for this run and content passes through uncompressed. \
             Tune or disable the check with {CANARY_THRESHOLD_ENV}"
        );
    }
}

// ─── Chunk scoring ──────────────────────────────────────────────────────

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// One tokenized chunk: the model inputs, and the word each token came from
/// (`None` for special tokens).
struct EncodedChunk {
    ids: Vec<i64>,
    attn: Vec<i64>,
    word_ids: Vec<Option<u32>>,
}

/// The two model-facing steps of scoring one chunk. [`Kompress`] implements
/// them with the ModernBERT tokenizer and the ONNX session; the unit tests
/// substitute a fake so the chunking and safety logic run without the model.
trait ChunkScorer {
    /// Tokenize `words` as pre-split input, truncated to [`MAX_SEQ_LEN`].
    fn encode(&self, words: &[&str]) -> Result<EncodedChunk, BoxError>;
    /// Per-token salience for an encoded chunk, one score per token.
    fn score(&self, chunk: EncodedChunk) -> Result<Vec<f32>, BoxError>;
}

impl ChunkScorer for Kompress {
    fn encode(&self, words: &[&str]) -> Result<EncodedChunk, BoxError> {
        let encoding = self.tokenizer.encode(
            EncodeInput::Single(InputSequence::from(words.to_vec())),
            true,
        )?;
        Ok(EncodedChunk {
            ids: encoding.get_ids().iter().map(|&x| x as i64).collect(),
            attn: encoding
                .get_attention_mask()
                .iter()
                .map(|&x| x as i64)
                .collect(),
            word_ids: encoding.get_word_ids().to_vec(),
        })
    }

    fn score(&self, chunk: EncodedChunk) -> Result<Vec<f32>, BoxError> {
        let EncodedChunk {
            mut ids, mut attn, ..
        } = chunk;
        // Static-shape models (e.g. the OpenVINO NPU build, which cannot
        // compile a dynamic `seq`) require a fixed `[1, static_seq]` input, so
        // right-pad every chunk to that length. Real tokens occupy
        // `0..real_seq`; the tail is padding with `attention_mask = 0`, which
        // masks those positions out of self-attention — the scores at real
        // positions are identical to an unpadded run, so keep/discard decisions
        // (hence parity) are unchanged. The tokenizer truncates to
        // `MAX_SEQ_LEN`, so the chunk never exceeds a `static_seq` of that size.
        // Dynamic models (`static_seq == None`) take the chunk's natural length
        // and pay no padding cost — the default for CPU/GPU.
        let seq = match self.static_seq {
            Some(n) => {
                debug_assert!(ids.len() <= n);
                ids.resize(n, 0);
                attn.resize(n, 0);
                n
            }
            None => ids.len(),
        };

        let input_ids = Tensor::from_array(([1usize, seq], ids))?;
        let attention_mask = Tensor::from_array(([1usize, seq], attn))?;
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outputs = session.run(ort::inputs![
            "input_ids" => input_ids,
            "attention_mask" => attention_mask
        ])?;
        // `.get`, not indexing: ort panics on a missing output, which would
        // unwind into the request instead of reaching the failure latch.
        let (_shape, data) = outputs
            .get("final_scores")
            .ok_or("the ONNX model has no `final_scores` output")?
            .try_extract_tensor::<f32>()?;
        Ok(data.to_vec())
    }
}

/// The compression path shared by every [`Kompress`] entry point, generic
/// over the scorer so tests can drive it without the model. A port of
/// Python's `KompressCompressor.compress` (ONNX path, `enable_ccr=False`).
fn compress_words(
    scorer: &impl ChunkScorer,
    guards: &Guards,
    config: &KompressConfig,
    content: &str,
    options: CompressOptions,
) -> KompressResult {
    let started_at = options.deadline_started_at.unwrap_or_else(Instant::now);
    let (words, line_ids) = words_by_line(content);
    let n_words = words.len();
    if n_words < config.min_words.max(MIN_WORDS) || guards.degraded.get().is_some() {
        return passthrough(config, content, n_words);
    }
    let protected_lines = tabular_protected_line_ids(content);

    // Cooperative wall-clock bounds. Inference is non-preemptible, so each
    // is checked at a chunk boundary (#1171):
    // - the request deadline keeps the unprocessed tail verbatim and returns
    //   the partial result;
    // - the per-call time budget gives up and passes the input through;
    // - the execution slot is waited for at most the smallest bound left.
    let deadline_s = *guards.deadline_s.get_or_init(request_deadline_seconds);
    let acquire_timeout = acquire_timeout_seconds();
    let budget = capped_time_budget(options.time_budget_cap.map(|d| d.as_secs_f64()));
    let budget_deadline = budget
        .and_then(|b| Duration::try_from_secs_f64(b).ok())
        .and_then(|b| Instant::now().checked_add(b));
    let request_left = || deadline_s - started_at.elapsed().as_secs_f64();

    let mut kept_ids: BTreeSet<usize> = BTreeSet::new();
    let mut chunk_count = 0usize;
    // Whether any chunk ran inference successfully. A call the deadline
    // cut off before its first score is no evidence the model works.
    let mut inference_landed = false;
    // The model reads at most MAX_SEQ_LEN tokens per chunk. A chunk of URLs,
    // code or citation markers tokenizes past that, and a word beyond the
    // cut would get no keep decision at all. Advance by the words the
    // tokenizer kept whole, so the rest start the next chunk and every word
    // is scored or kept (#4175, #4328, #4669).
    let mut chunk_start = 0usize;
    while chunk_start < n_words {
        let budget_left = budget_deadline.map(|d| signed_secs_until(d, Instant::now()));
        if budget_left.is_some_and(|left| left <= 0.0) {
            log_giveup("time budget exhausted", n_words);
            return passthrough(config, content, n_words);
        }
        if deadline_s > 0.0 && request_left() < 0.0 {
            // A partial compression that returns now beats a full one that
            // holds a non-preemptible worker for minutes.
            keep_remainder(&mut kept_ids, chunk_start, n_words, deadline_s, chunk_count);
            break;
        }
        chunk_count += 1;
        let end = (chunk_start + config.chunk_words).min(n_words);
        let chunk_words = &words[chunk_start..end];
        let encoded = match scorer.encode(chunk_words) {
            Ok(encoded) => encoded,
            Err(e) => {
                guards.record_failure(&e);
                return passthrough(config, content, n_words);
            }
        };
        let word_ids = encoded.word_ids.clone();
        let scored = words_seen_whole(&word_ids, word_ids.len(), chunk_words.len());
        if scored == 0 {
            // One word fills the window by itself (a long URL or a minified
            // line). The model cannot see it whole: keep it.
            kept_ids.insert(chunk_start);
            chunk_start += 1;
            continue;
        }

        let request_remaining = (deadline_s > 0.0).then(request_left);
        if request_remaining.is_some_and(|left| left <= 0.0) {
            keep_remainder(&mut kept_ids, chunk_start, n_words, deadline_s, chunk_count);
            break;
        }
        let wait = [acquire_timeout, budget_left, request_remaining]
            .into_iter()
            .flatten()
            .fold(execution_wait_budget_seconds(), f64::min)
            .max(0.0);
        let Some(slot) = guards.gate.acquire(Some(
            Duration::try_from_secs_f64(wait).unwrap_or(Duration::ZERO),
        )) else {
            tracing::warn!(
                event = "kompress_execution_saturated",
                wait_s = wait,
                chunk_start,
                "Kompress execution slot busy; passing the input through"
            );
            return passthrough(config, content, n_words);
        };
        // A chunk that fails inference passes the whole input through, as
        // the Python reference does.
        let scores = scorer.score(encoded);
        drop(slot);
        let scores = match scores {
            Ok(scores) => scores,
            Err(e) => {
                guards.record_failure(&e);
                return passthrough(config, content, n_words);
            }
        };
        inference_landed = true;
        // A word past `scored` is a prefix the cut left behind: it is
        // rescored with the next chunk and must not take a slot here.
        let word_scores = max_score_per_word(&word_ids, &scores, scored);
        select_words(
            config,
            &word_scores,
            chunk_start,
            options.target_ratio,
            &mut kept_ids,
        );
        add_must_keep_words(&mut kept_ids, &chunk_words[..scored], chunk_start);
        chunk_start += scored;
    }

    // Tabular rows stay whole, so a column is never dropped in one row and
    // kept in the next.
    kept_ids.extend((0..n_words).filter(|&i| protected_lines.contains(&line_ids[i])));

    if kept_ids.is_empty() {
        return passthrough(config, content, n_words);
    }

    // A real inference landed: clear the count, so only consecutive failures
    // reach the latch (as Python's `_inference_failures = 0`).
    if inference_landed {
        guards.failures.store(0, Ordering::Relaxed);
    }
    let compressed_tokens = kept_ids.len();
    KompressResult {
        compressed: join_kept_words_by_line(&words, &line_ids, &kept_ids),
        original: content.to_string(),
        original_tokens: n_words,
        compressed_tokens,
        compression_ratio: compressed_tokens as f64 / n_words as f64,
        model_used: config.model_id.clone(),
    }
}

/// The request deadline passed: keep every word from `chunk_start` on
/// verbatim, so the caller gets the partial result now.
fn keep_remainder(
    kept_ids: &mut BTreeSet<usize>,
    chunk_start: usize,
    n_words: usize,
    deadline_s: f64,
    chunks_done: usize,
) {
    kept_ids.extend(chunk_start..n_words);
    tracing::warn!(
        event = "kompress_deadline",
        deadline_s,
        words_done = chunk_start,
        n_words,
        chunks_done,
        "Kompress hit its request deadline; kept the remainder verbatim"
    );
}

/// `deadline - now` in seconds, negative once `deadline` has passed.
fn signed_secs_until(deadline: Instant, now: Instant) -> f64 {
    match deadline.checked_duration_since(now) {
        Some(left) => left.as_secs_f64(),
        None => -(now - deadline).as_secs_f64(),
    }
}

/// How many leading words of a chunk the model saw in full. `word_ids` maps
/// each token to its word; truncation can stop inside a word, so once the
/// chunk was cut (words are missing, or the token cap was hit) the last word
/// present may be a prefix and is not counted.
fn words_seen_whole(word_ids: &[Option<u32>], n_tokens: usize, n_words: usize) -> usize {
    let Some(last) = word_ids.iter().flatten().max().map(|&w| w as usize) else {
        return 0;
    };
    let cut = last + 1 < n_words || n_tokens >= MAX_SEQ_LEN;
    if cut {
        last
    } else {
        last + 1
    }
}

/// Reduce per-token scores to the **max score per word**, as
/// `(chunk-local word index, score)` in first-seen (word) order. Words at
/// index `limit` or beyond are left out.
fn max_score_per_word(word_ids: &[Option<u32>], scores: &[f32], limit: usize) -> Vec<(usize, f32)> {
    let mut word_scores: Vec<(usize, f32)> = Vec::new();
    let mut slot_of: HashMap<usize, usize> = HashMap::new();
    for (wid, &s) in word_ids.iter().zip(scores) {
        let Some(w) = wid.map(|w| w as usize).filter(|&w| w < limit) else {
            continue;
        };
        match slot_of.get(&w) {
            Some(&slot) if s > word_scores[slot].1 => word_scores[slot].1 = s,
            Some(_) => {}
            None => {
                slot_of.insert(w, word_scores.len());
                word_scores.push((w, s));
            }
        }
    }
    word_scores
}

/// Apply the threshold or top-k rule to one chunk's per-word scores,
/// inserting kept **global** word indices into `kept_ids`.
fn select_words(
    config: &KompressConfig,
    word_scores: &[(usize, f32)],
    chunk_start: usize,
    target_ratio: Option<f64>,
    kept_ids: &mut BTreeSet<usize>,
) {
    if word_scores.is_empty() {
        return;
    }
    match target_ratio {
        Some(ratio) => {
            // Stable top-k over words in first-seen order, so equal scores
            // break toward the lower word index — CPython's stable `sorted()`
            // over the insertion-ordered score dict.
            let mut ordered = word_scores.to_vec();
            ordered.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let num_keep = ((ordered.len() as f64 * ratio) as usize).max(1);
            for &(w, _) in ordered.iter().take(num_keep) {
                kept_ids.insert(w + chunk_start);
            }
        }
        None => {
            for &(w, s) in word_scores {
                if s > config.score_threshold {
                    kept_ids.insert(w + chunk_start);
                }
            }
        }
    }
}

fn passthrough(config: &KompressConfig, content: &str, n_words: usize) -> KompressResult {
    KompressResult {
        compressed: content.to_string(),
        original: content.to_string(),
        original_tokens: n_words,
        compressed_tokens: n_words,
        compression_ratio: 1.0,
        model_used: config.model_id.clone(),
    }
}

// ─── Loading helpers ────────────────────────────────────────────────────

fn load_tokenizer(path: &Path, repo: &str) -> Result<Tokenizer, KompressError> {
    let mut tokenizer = Tokenizer::from_file(path).map_err(|e| KompressError::Tokenizer {
        repo: repo.to_string(),
        source: e,
    })?;
    // Match the Python reference: truncation=True, max_length=512.
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: MAX_SEQ_LEN,
            ..Default::default()
        }))
        .map_err(|e| KompressError::Tokenizer {
            repo: repo.to_string(),
            source: e,
        })?;
    Ok(tokenizer)
}

/// Decision behind [`ort_session_preconditions`]: an ONNX Runtime session may
/// only be built when the CPU can run the precompiled binary (else `SIGILL`,
/// #1723) and the dynamic loader is pinned (else `ort` deadlocks, #1715).
/// The CPU check comes first and `loader` is only invoked when it passes:
/// the loader initializes the native runtime, which itself can `SIGILL` on
/// a CPU without AVX2 (same order as the magika guard). `Err` carries a
/// stable `reason` tag plus detail for logging.
pub(crate) fn ort_session_gate(
    cpu_ok: bool,
    loader: impl FnOnce() -> Result<(), String>,
) -> Result<(), (&'static str, String)> {
    if !cpu_ok {
        return Err((
            "cpu_unsupported",
            "ONNX Runtime backend requires AVX2 on this x86 CPU".to_string(),
        ));
    }
    loader().map_err(|e| ("ort_loader_unavailable", e))
}

/// Run the two guards the crate requires before any `ort` session is built
/// (same pair, same order, as magika and the embedding scorer).
pub(crate) fn ort_session_preconditions() -> Result<(), (&'static str, String)> {
    ort_session_gate(
        crate::onnx_cpu::onnx_runtime_supported_by_cpu(),
        crate::load_verified_runtime,
    )
}

fn build_session(path: &Path) -> Result<Session, Box<dyn std::error::Error + Send + Sync>> {
    ort_session_preconditions().map_err(|(reason, e)| format!("{reason}: {e}"))?;
    let session = Session::builder()?
        .with_intra_threads(2)
        .map_err(|e| e.to_string())?
        .with_inter_threads(1)
        .map_err(|e| e.to_string())?
        .commit_from_file(path)?;
    Ok(session)
}

/// Verifies CPU and explicitly supplied runtime before any ORT session.
pub fn onnx_runtime_ready() -> Result<(), String> {
    onnx_runtime_ready_with(
        crate::onnx_cpu::onnx_runtime_supported_by_cpu(),
        crate::load_verified_runtime,
    )
}

/// [`onnx_runtime_ready`] with the CPU verdict and loader passed in, so tests
/// can check the loader never runs on an unsupported CPU.
fn onnx_runtime_ready_with(
    cpu_ok: bool,
    loader: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    ort_session_gate(cpu_ok, loader).map_err(|(reason, e)| format!("{reason}: {e}"))
}
