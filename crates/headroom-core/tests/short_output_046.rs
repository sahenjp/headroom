//! v0.46.0 log_compressor.rs and diff_compressor.rs short-input contract.
//! The configured line gate is independent of whether a store is available.
use headroom_core::transforms::{
    DiffCompressor, DiffCompressorConfig, LogCompressor, LogCompressorConfig, LogFormat,
};

#[test]
fn log_and_diff_keep_all_short_output_including_crlf_and_whitespace() {
    let log = format!(
        "{}Finished computing totals",
        "INFO shipment details\r\n".repeat(48)
    );
    let diff = format!(
        "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,44 +1,44 @@\n{}-old\n+new",
        " same context\n".repeat(43)
    );
    for enabled in [false, true] {
        let logs = LogCompressor::new(LogCompressorConfig {
            enable_ccr: enabled,
            ..Default::default()
        });
        let diffs = DiffCompressor::new(DiffCompressorConfig {
            enable_ccr: enabled,
            ..Default::default()
        });
        for raw in ["", " ", "\n", &log, &diff] {
            let n = raw.split('\n').count();
            assert!(n < 50);
            let l = logs.compress(raw, "", 1.0);
            assert_eq!(l.compressed, raw);
            assert_eq!((l.original_line_count, l.compressed_line_count), (n, n));
            assert_eq!(l.format_detected, LogFormat::Generic);
            assert_eq!(l.compression_ratio, 1.0);
            assert!(l.cache_key.is_none());
            let d = diffs.compress(raw, "");
            assert_eq!(d.compressed, raw);
            assert_eq!((d.original_line_count, d.compressed_line_count), (n, n));
            assert_eq!(
                (
                    d.files_affected,
                    d.additions,
                    d.deletions,
                    d.hunks_kept,
                    d.hunks_removed
                ),
                (0, 0, 0, 0, 0)
            );
            assert!(d.cache_key.is_none());
        }
        for suffix in ["\n", "\nmore"] {
            let a = logs.compress_for_ccr(&(log.clone() + suffix), "", 1.0);
            let b = diffs.compress(&(diff.clone() + suffix), "");
            assert_eq!((a.original_line_count, b.original_line_count), (50, 50));
            assert!(a.compressed_line_count < 50 && b.compressed_line_count < 50);
            assert_eq!(a.cache_key.is_some(), enabled);
            assert_eq!(b.cache_key.is_some(), enabled);
        }
    }
}
