//! Offline, test-only bridge compiled once against each explicitly selected
//! headroom-core rlib by compare_native_046.py. Never used in the proxy.
use std::io::{Read, Write};
use std::time::Instant;

use headroom_core::transforms::diff_compressor::DiffCompressor;
use headroom_core::transforms::log_compressor::{LogCompressor, LogCompressorConfig};
use headroom_core::transforms::text_crusher::TextCrusher;

fn main() {
    let mut args = std::env::args().skip(1);
    let kind = args.next().unwrap();
    let mut raw = String::new();
    std::io::stdin()
        .take(131_073)
        .read_to_string(&mut raw)
        .unwrap();
    assert!(raw.len() <= 131_072);
    let (text, meta) = match kind.as_str() {
        "text_crusher" => {
            let context = args.next().unwrap();
            assert!(context.len() <= 1024);
            let ratio = args.next().map(|s| s.parse::<f64>().unwrap());
            let engine = TextCrusher::default();
            let t = Instant::now();
            let r = engine.compress(&raw, &context, ratio);
            let elapsed = t.elapsed().as_nanos();
            (
                r.compressed,
                format!(
                    "{} {} {} {} {} {elapsed}",
                    r.original_tokens,
                    r.compressed_tokens,
                    r.kept_segments,
                    r.total_segments,
                    r.compression_ratio
                ),
            )
        }
        "log_compressor" => {
            let engine = LogCompressor::new(LogCompressorConfig::default());
            #[cfg(reference)]
            let (r, _) = engine.compress(&raw, 1.0);
            #[cfg(not(reference))]
            let r = engine.compress(&raw, "", 1.0);
            assert_eq!(r.original, raw);
            (
                r.compressed,
                format!(
                    "{} {} {:?} {} {}",
                    r.original_line_count,
                    r.compressed_line_count,
                    r.format_detected,
                    r.compression_ratio,
                    r.cache_key.as_deref().unwrap_or("-")
                ),
            )
        }
        "diff_compressor" => {
            let r = DiffCompressor::default().compress(&raw, "");
            (
                r.compressed,
                format!(
                    "{} {} {} {} {} {} {} {}",
                    r.original_line_count,
                    r.compressed_line_count,
                    r.files_affected,
                    r.additions,
                    r.deletions,
                    r.hunks_kept,
                    r.hunks_removed,
                    r.cache_key.as_deref().unwrap_or("-")
                ),
            )
        }
        _ => panic!("unexpected transform"),
    };
    let mut out = std::io::stdout().lock();
    writeln!(out, "{meta}").unwrap();
    out.write_all(text.as_bytes()).unwrap();
}
