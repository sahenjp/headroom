//! Bounded single preview or local proxy worker. Never echo input on failure.
#![forbid(unsafe_code)]

use std::io::{self, BufRead, Read, Write};
use std::process::ExitCode;

use headroom_text_046::{preview, TextCrusherResult, UPSTREAM_REVISION};
use serde::Deserialize;
use serde_json::json;

const MAX_REQUEST: u64 = 1024 * 1024;
const HELP: &str = "Usage: headroom-text-046 --preview | --stdio
Read one JSON object on stdin: content (prose), optional context and target_ratio.
Limits: 1 MiB request, 128 KiB content, 1 KiB context, all measured in bytes.
--preview: print one JSON preview on stdout. Lossy: keep your original.
--stdio: local proxy protocol, one LF-terminated request and reply per line.
No storage or network.";

type Error = Box<dyn std::error::Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    content: String,
    #[serde(default)]
    context: String,
    target_ratio: Option<f64>,
}

fn process(data: &[u8]) -> Result<TextCrusherResult, Error> {
    if data.len() as u64 > MAX_REQUEST {
        return Err("request exceeds 1 MiB".into());
    }
    if data.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err("expected a JSON object".into());
    }
    let req: Request = serde_json::from_slice(data).map_err(|_| "invalid preview request")?;
    Ok(preview(&req.content, &req.context, req.target_ratio)?)
}

// Strict request/reply ordering. Re-create all data per line, and close the
// channel on any framing or validation error, never resynchronize on user data.
fn serve(mut input: impl BufRead, mut output: impl Write) -> Result<(), Error> {
    for sequence in 1u64.. {
        let mut frame = Vec::new();
        if input
            .by_ref()
            .take(MAX_REQUEST + 1)
            .read_until(b'\n', &mut frame)?
            == 0
        {
            return Ok(());
        }
        if frame.last() != Some(&b'\n') {
            return Err("incomplete or oversized frame".into());
        }
        let result = process(&frame)?;
        let reply = json!({"sequence": sequence, "compressed": result.compressed});
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

fn run() -> Result<(), Error> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    if args.next().is_some() {
        return Err(HELP.into());
    }
    match mode.as_deref().and_then(|s| s.to_str()) {
        Some("--help" | "-h") => {
            println!("{HELP}");
            return Ok(());
        }
        Some("--version") => {
            println!(
                "headroom-text-046 {} (Headroom v0.46.0 {UPSTREAM_REVISION})",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        Some("--stdio") => return serve(io::stdin().lock(), io::stdout().lock()),
        Some("--preview") => {}
        _ => return Err(HELP.into()),
    }

    let mut data = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut data)?;
    let result = process(&data)?;
    let record = json!({
        "compressed": result.compressed,
        "original_tokens": result.original_tokens,
        "compressed_tokens": result.compressed_tokens,
        "compression_ratio": result.compression_ratio,
        "kept_segments": result.kept_segments,
        "total_segments": result.total_segments,
    });
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &record)?;
    output.write_all(b"\n")?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
