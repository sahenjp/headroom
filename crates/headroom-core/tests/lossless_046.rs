//! Public API differential and resource tests. Expected bytes are generated
//! offline by generate_lossless_046.py from af9f752, not by Rust itself.
use headroom_core::pipeline::{compact_lossless, compact_search_compat, LosslessCodec};
use serde_json::Value;

#[test]
fn python_dispatcher_pairs_and_exact_byte_budgets() {
    let data: Value = serde_json::from_str(include_str!("fixtures/lossless_046.json")).unwrap();
    let cases = data["dispatch"].as_object().unwrap();
    assert_eq!(cases.len(), 38);
    let mut shorter = 0;
    for (name, case) in cases {
        let input = case["input"].as_str().unwrap();
        let kind = case["kind"].as_str().unwrap();
        let result = compact_lossless(input, kind, case["listing"] == true);
        if kind == "search" {
            assert_eq!(result, compact_search_compat(input), "{name}");
        }
        assert_eq!(
            result.as_ref().map(|r| r.text.as_str()),
            case["expected"].as_str(),
            "{name}"
        );
        if let Some(fold) = result {
            assert!(fold.text.len() < input.len(), "{name}");
            assert!(fold.text.chars().count() < input.chars().count(), "{name}");
            assert_eq!(fold.expand().as_deref(), Some(input), "{name}");
            assert_eq!(
                fold.codec.expand(&fold.text, input.len() - 1),
                None,
                "{name}"
            );
            shorter += 1;
        }
    }
    assert_eq!(shorter, 22);
}

#[test]
fn python_last_resort_clock_split_is_reversible_and_opt_in_only() {
    let data: Value = serde_json::from_str(include_str!("fixtures/lossless_046.json")).unwrap();
    let case = &data["clock_fallback"];
    let input = case["input"].as_str().unwrap();
    assert!(compact_lossless(input, "search", false).is_none());
    let fold = compact_search_compat(input).unwrap();
    assert_eq!(fold.text, case["expected"].as_str().unwrap());
    assert_eq!(fold.codec, LosslessCodec::SearchHeadingLegacy);
    assert_eq!(fold.expand().as_deref(), Some(input));
    assert!(fold.codec.expand(&fold.text, input.len() - 1).is_none());
}

#[test]
fn no_presentation_cleanup_no_unbacked_ccr_and_no_marker_reinterpretation() {
    let ansi = "\x1b[32mgreen\x1b[0m\n".repeat(12);
    let fold = compact_lossless(&ansi, "log", false).unwrap();
    assert!(fold.text.contains("\x1b[32m"));
    assert_eq!(fold.expand(), Some(ansi));
    let diff = "diff --git a/x b/x\nindex abc..def 100644\n--- a/x\n+++ b/x\n";
    assert!(compact_lossless(diff, "diff", false).is_none());
    for opaque in [
        "<<ccr:abcdef123456>>",
        "Retrieve original: hash=abcdefffffff",
        "... (repeated 0 times)",
        "... (repeated １１ times)",
        "... (repeats 3 lines from 3 lines back)",
    ] {
        let text = format!("{opaque}\n{}", "the exact repeated row\n".repeat(12));
        for kind in ["log", "text", "config"] {
            assert!(
                compact_lossless(&text, kind, false).is_none(),
                "{opaque}: {kind}"
            );
        }
    }
}

#[test]
fn declines_run_overflow_amplification_and_invalid_backreferences() {
    use LosslessCodec::*;
    for count in [
        "0",
        "1",
        "-4",
        "2000000",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        let wire = format!("{}\n... (repeated {count} times)\n", "wide".repeat(4096));
        assert_eq!(LineRuns.expand(&wire, usize::MAX), None);
        assert_eq!(LineRuns.expand(&wire, wire.len()), None);
    }
    for (length, distance) in [(0, 1), (3, 0), (3, 1), (3, 4), (1000000, 2000000)] {
        let wire = format!("a\nb\nc\n... (repeats {length} lines from {distance} lines back)");
        assert_eq!(ConfigBlocks.expand(&wire, usize::MAX), None);
    }
    let bulky = format!("{}\n{}\n{}\n", "value".repeat(20000), "b", "c");
    let wire = format!(
        "{bulky}{}",
        "... (repeats 3 lines from 3 lines back)\n".repeat(80)
    );
    assert_eq!(ConfigBlocks.expand(&wire, wire.len()), None);
    for (codec, name, row) in [
        (SearchHeading, "", "12:hit\n"),
        (SearchDirHeading { backslash: true }, "\\", "a:12:hit\n"),
        (SearchDirHeading { backslash: false }, "/", "a:12:hit\n"),
        (PathHeading { backslash: false }, "/", "x\n"),
    ] {
        let wire = format!("{}{name}\n{}", "a".repeat(65536), row.repeat(2048));
        assert_eq!(codec.expand(&wire, wire.len()), None);
    }
}

#[test]
fn all_inverses_charge_newlines_and_count_utf8_bytes() {
    use LosslessCodec::*;
    for codec in [
        LineRuns,
        ConfigBlocks,
        SearchHeading,
        SearchDirHeading { backslash: false },
        PathHeading { backslash: false },
    ] {
        for sample in ["", "\n", "\n\n", "a\nb", "a\nb\n", "𠮷\nあ", "𠮷\nあ\n"] {
            assert_eq!(codec.expand(sample, sample.len()).as_deref(), Some(sample));
            if !sample.is_empty() {
                assert_eq!(codec.expand(sample, sample.len() - 1), None, "{codec:?}");
            }
        }
    }
}

#[test]
fn boundaries_do_not_drop_tail_lines_or_overlook_adjacent_headers() {
    let lines = [
        "",
        "src/long/file.ts:4:hit",
        "src/long/file.ts:12:hit",
        "src/long/x:7:hit",
        "ts=19:01:11 ok",
        "99:literal",
        ":12:34:56 abc",
        "dir/",
        "Windows\\dir\\file:6:w",
        "plain\r",
    ];
    for kind in ["search", "log", "config", "paths"] {
        for a in lines {
            for b in lines {
                for c in lines {
                    for ending in ["", "\n"] {
                        let input = format!("{a}\n{b}\n{c}{ending}");
                        if let Some(fold) = compact_lossless(&input, kind, true) {
                            assert!(fold.text.len() < input.len());
                            assert_eq!(fold.expand(), Some(input));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn block_search_is_bounded_at_exactly_twenty_thousand_rows() {
    let pattern = "service: worker\nname: process\nmode: passive\nwait: 60\n";
    let config = pattern.repeat(5000);
    let fold = compact_lossless(&config, "config", false).unwrap();
    assert_eq!(fold.codec, LosslessCodec::ConfigBlocks);
    assert_eq!(fold.expand().as_deref(), Some(config.as_str()));
    assert!(compact_lossless(&(config + "sentinel: final\n"), "config", false).is_none());
}
