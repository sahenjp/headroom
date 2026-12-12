// SPDX-License-Identifier: Apache-2.0
//! Local-only JSONL adapter and strict 30-case verification command.
//! All three artifacts must be explicit, trusted and hash-pinned. No listener,
//! runtime discovery, model fetching, prompt logging or persistent store.
use kompress::{Kompress, KompressConfig};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub mod kompress;
mod onnx_cpu;
static RUNTIME: OnceLock<PathBuf> = OnceLock::new();

fn load_verified_runtime() -> std::result::Result<(), String> {
    static INIT: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let path = crate::RUNTIME.get().ok_or("missing verified runtime")?;
        let env = ort::init_from(path).map_err(|e| e.to_string())?;
        if !env.with_telemetry(false).commit() {
            return Err("unexpected previous ONNX environment".into());
        }
        Ok(())
    })
    .clone()
}

fn hex(raw: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in raw.as_ref() {
        write!(&mut out, "{byte:02x}").expect("write to string");
    }
    out
}
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn checked(path: PathBuf, size: u64, expected: &str) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err("absolute file path required".into());
    }
    let path = path.canonicalize()?;
    if !path.is_file() {
        return Err("not a regular file".into());
    }
    let mut handle = File::open(&path)?;
    if handle.metadata()?.len() != size {
        return Err("wrong artifact byte length".into());
    }
    let mut hash = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = handle.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    if hex(hash.finalize()) != expected {
        return Err("wrong artifact sha256".into());
    }
    Ok(path)
}

fn load(runtime: PathBuf, tokenizer: PathBuf, model: PathBuf) -> Result<Kompress> {
    let rt = checked(
        runtime,
        22_159_232,
        "d132535d051344ff5c64c9c200004150559049a81ed330eb4422c1962fb6b7e4",
    )?;
    let tok = checked(
        tokenizer,
        2_132_967,
        "9fd55248d51d33976b324fc11592e28071da7d41e0e9401dfb7082e30574b7b1",
    )?;
    let model = checked(
        model,
        274_049_435,
        "c47ddd764dec5cf91fd1f10cf69e5538dd2a49d913828da7f6a993931cc7904f",
    )?;
    RUNTIME.set(rt).map_err(|_| "runtime already set")?;
    kompress::onnx_runtime_ready()?;
    let engine = Kompress::from_files(tok, model, KompressConfig::default())?;
    engine.run_canary();
    if !engine.is_enabled() {
        return Err("model canary failed".into());
    }
    Ok(engine)
}

fn verify(engine: &Kompress, fixtures: &Path) -> Result<()> {
    let mut files = Vec::new();
    for entry in fs::read_dir(fixtures)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            if !entry.file_type()?.is_file() || entry.metadata()?.len() > 65536 || files.len() >= 30
            {
                return Err("invalid fixture set".into());
            }
            files.push(path);
        }
    }
    files.sort();
    if files.len() != 30 {
        return Err("expected exactly 30 reference cases".into());
    }
    let mut dataset = Sha256::new();
    let mut cases = Vec::new();
    for path in files {
        let raw = fs::read(&path)?;
        let name = path.file_name().unwrap().to_str().ok_or("fixture name")?;
        dataset.update(format!(
            "{}  fixtures/{}\n",
            hex(Sha256::digest(&raw)),
            name
        ));
        let f: Value = serde_json::from_slice(&raw)?;

        if f["input_sha256"].as_str().and_then(|s| s.get(..16)) != name.strip_suffix(".json") {
            return Err("wrong fixture id".into());
        }
        cases.push((name.to_owned(), f));
    }
    if hex(dataset.finalize()) != "bad2ba671f1e3e1ad7297d54014feba6dd34393a1928cbcdf4cd85bae83e082c"
    {
        return Err("wrong fixture digest".into());
    }
    let (mut checked, mut compressed, mut short, mut failures) = (0, 0, 0, 0);
    for (name, f) in cases {
        let input = f["input"].as_str().ok_or("missing input")?;
        let expected = &f["output"];
        let actual = engine.compress(input);
        checked += 1;
        if actual.original_tokens < 64 {
            short += 1;
        }
        if actual.compressed != input {
            compressed += 1;
        }
        let identical = actual.compressed == expected["compressed"]
            && actual.original_tokens == expected["original_tokens"]
            && actual.compressed_tokens == expected["compressed_tokens"]
            && (actual.compression_ratio
                - expected["compression_ratio"].as_f64().ok_or("no ratio")?)
            .abs()
                < 1e-6;
        if !identical {
            failures += 1;
            eprintln!("mismatch: {name}");
        }
        if !engine.is_enabled() {
            return Err("model disabled".into());
        }
    }
    println!("checked={checked} compressed={compressed} short={short} failures={failures}");
    if (checked, compressed, short, failures) != (30, 22, 8, 0) {
        return Err("parity failed".into());
    }
    Ok(())
}

const MAX_FRAME: usize = 1024 * 1024;
const USAGE:&str = "usage: headroom-kompress-native --runtime ABS --tokenizer ABS --model ABS (--stdio | --verify ABS_DIR)";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    content: String,
    target_ratio: Option<f64>,
}

fn request(line: &[u8]) -> Result<Request> {
    // Suppress serde diagnostics: they can contain the caller's payload.
    let parsed: Request = serde_json::from_slice(line).map_err(|_| "invalid request")?;
    if parsed
        .target_ratio
        .is_some_and(|v| !(0.0..=1.0).contains(&v))
    {
        return Err("invalid target_ratio".into());
    }
    Ok(parsed)
}

fn next_frame(input: &mut impl BufRead) -> Result<Option<Request>> {
    let mut line = Vec::new();
    let n = input
        .take((MAX_FRAME + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if n > MAX_FRAME {
        return Err("frame exceeds 1 MiB".into());
    }
    request(&line).map(Some)
}

fn serve(engine: &Kompress, mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    while let Some(req) = next_frame(&mut input)? {
        let r = engine.compress_with_ratio(&req.content, req.target_ratio);
        let reply = serde_json::to_vec(&serde_json::json!({
           "compressed": r.compressed,
           "original_tokens": r.original_tokens,
           "compressed_tokens":r.compressed_tokens,
           "compression_ratio":r.compression_ratio,
           "model_used":r.model_used,
        }))?;
        if reply.len() >= MAX_FRAME {
            return Err("response exceeds 1 MiB".into());
        }
        output.write_all(&reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

struct Options {
    runtime: PathBuf,
    tokenizer: PathBuf,
    model: PathBuf,
    verify: Option<PathBuf>,
}
fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Options> {
    let mut args = args.into_iter();
    let file = |arg: Option<OsString>| PathBuf::from(arg.unwrap_or_default());
    let mut next = |flag: &str| -> Result<PathBuf> {
        if args.next().is_none_or(|v| v != flag) {
            return Err(USAGE.into());
        }
        let p = file(args.next());
        if !p.is_absolute() {
            return Err(USAGE.into());
        }
        Ok(p)
    };
    let runtime = next("--runtime")?;
    let tokenizer = next("--tokenizer")?;
    let model = next("--model")?;
    let verify = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("--stdio") => None,
        Some("--verify") => {
            let p = file(args.next());
            if !p.is_absolute() {
                return Err(USAGE.into());
            }
            Some(p)
        }
        _ => return Err(USAGE.into()),
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    Ok(Options {
        runtime,
        tokenizer,
        model,
        verify,
    })
}

fn main() -> Result<()> {
    let opts = parse(std::env::args_os().skip(1))?;
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err("this pinned runtime supports Linux x86-64 only".into());
    }
    let engine = load(opts.runtime, opts.tokenizer, opts.model)?;
    match opts.verify {
        Some(dir) => verify(&engine, &dir),
        None => serve(&engine, io::stdin().lock(), io::stdout().lock()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_modes_and_absolute_files_only() {
        fn valid(s: &str) -> bool {
            parse(s.split_whitespace().map(OsString::from)).is_ok()
        }
        assert!(valid("--runtime /r --tokenizer /t --model /m --stdio"));
        assert!(valid(
            "--runtime /r --tokenizer /t --model /m --verify /dir"
        ));
        assert!(!valid("--runtime ./r --tokenizer /t --model /m --stdio"));
        assert!(!valid("--runtime /r --tokenizer /t --model /m --verify ."));
        assert!(!valid("--runtime /r --tokenizer /t --model /m"));
        assert!(!valid(
            "--runtime /r --tokenizer /t --model /m --stdio --extra"
        ));
    }
    #[test]
    fn malformed_requests_fail_without_echoing_bytes() {
        for body in [
            r#"{"content":"not logged","content":"private"}"#,
            r#"{"content":1}"#,
            r#"{"content":"private","target_ratio":-0.2}"#,
            r#"{"content":"private","target_ratio":1.2}"#,
            r#"{"content":"private","target_ratio":"private"}"#,
            r#"{"content":"private","secret":"private"}"#,
        ] {
            let err = request(body.as_bytes()).err().unwrap();
            assert!(!err.to_string().contains("private"));
        }
    }
    #[test]
    fn one_frame_per_request_and_bounded_read() {
        let mut data = r#"{"content":"first\nline","target_ratio":null}
{"content":"日本語","target_ratio":0.5}"#
            .as_bytes();
        assert_eq!(
            next_frame(&mut data).unwrap().unwrap().content,
            "first\nline"
        );
        assert_eq!(
            next_frame(&mut data).unwrap().unwrap().target_ratio,
            Some(0.5)
        );
        assert!(next_frame(&mut data).unwrap().is_none());
        let bytes = vec![b'X'; MAX_FRAME * 2];
        let mut data = bytes.as_slice();
        assert!(next_frame(&mut data).is_err());
        assert_eq!(data.len(), MAX_FRAME - 1);
    }
    #[test]
    fn checked_paths_require_real_pinned_bytes() {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let len = p.metadata().unwrap().len();
        let digest = hex(Sha256::digest(fs::read(&p).unwrap()));
        assert!(checked(p.clone(), len, &digest).is_ok());
        assert!(checked(p.clone(), len, "incorrect").is_err());
        assert!(checked(p, len + 1, &digest).is_err());
    }
}
