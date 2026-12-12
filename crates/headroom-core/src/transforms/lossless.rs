//! Format-native folds that do not rely on the CCR store.
//!
//! Grep headings and repeated log lines are checked against their input
//! before publication. JSON minification only changes whitespace between
//! tokens. ANSI and diff cleanup, in contrast, are presentation helpers:
//! do not use them on file reads or in byte-exact mode.

use std::sync::LazyLock;

use regex::Regex;

use super::join_lines;

/// Folds runs of `path:line:content` rows for the same path into one
/// `"path:"` heading plus indented rows.
///
/// A row parses as grep output when it splits into a non-empty path, an
/// all-digit line number and the remaining content. Consecutive rows for
/// the same path (two or more) become a heading plus `"  line:content"`
/// rows; anything else passes through verbatim.
pub fn fold_grep_heading(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut group: Option<(String, Vec<String>)> = None;

    for line in text.split_terminator('\n') {
        match parse_grep_line(line) {
            Some((path, lineno, content)) => {
                let row = format!("{lineno}:{content}");
                let continues = matches!(&group, Some((current, _)) if *current == path);
                if continues {
                    if let Some((_, rows)) = group.as_mut() {
                        rows.push(row);
                    }
                } else {
                    flush_group(&mut out, group.take());
                    group = Some((path.to_string(), vec![row]));
                }
            }
            None => {
                flush_group(&mut out, group.take());
                out.push(line.to_string());
            }
        }
    }
    flush_group(&mut out, group.take());
    let candidate = join_lines(&out, text);
    if candidate.len() < text.len() && grep_matches(&candidate, text) {
        candidate
    } else {
        text.to_owned()
    }
}

// Decode the heading grammar against the input, without allocating an
// expanded copy. A pre-existing heading or indented row can otherwise be
// mistaken for part of a neighboring group.
fn grep_matches(candidate: &str, text: &str) -> bool {
    let mut original = text.split_terminator('\n');
    let mut heading = None;
    for line in candidate.split_terminator('\n') {
        if line.ends_with(':') && !line.contains(char::is_whitespace) {
            heading = Some(line);
        } else if let Some(row) = line.strip_prefix("  ") {
            let Some(prefix) = heading else { return false };
            if original.next().and_then(|s| s.strip_prefix(prefix)) != Some(row) {
                return false;
            }
        } else {
            heading = None;
            if original.next() != Some(line) {
                return false;
            }
        }
    }
    original.next().is_none()
}

/// Emits one folded group: a `"path:"` heading plus indented rows when the
/// group has two or more rows, the original lines otherwise.
fn flush_group(out: &mut Vec<String>, group: Option<(String, Vec<String>)>) {
    let Some((path, rows)) = group else {
        return;
    };
    if rows.len() >= 2 {
        out.push(format!("{path}:"));
        for row in rows {
            out.push(format!("  {row}"));
        }
    } else {
        for row in rows {
            out.push(format!("{path}:{row}"));
        }
    }
}

/// Timestamp shapes that can superficially split as `path:line:content`.
static TIMESTAMP_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?x)^(?:",
        r"\d{4}/\d{2}/\d{2}\s+\d{2}:\d{2}:\d{2}|", // Go log
        r"\d{4}-\d{2}-\d{2}[T\s]\d{2}:\d{2}:\d{2}|", // ISO-ish
        r"\d{2}/[A-Za-z]{3}/\d{4}:\d{2}:\d{2}:\d{2}|", // nginx access
        r"[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}|",       // klog
        r"[IWEF],\s+\[\d{4}-\d{2}-\d{2}[T\s]\d{2}:\d{2}:\d{2}", // Ruby Logger
        r")"
    ))
    .expect("timestamp guard regex must compile")
});

/// Splits a `path:line:content` grep row; `None` for anything else.
///
/// The parser searches for a colon followed by an all-digit line number and
/// a second colon, rather than blindly taking the first colon. That keeps
/// Windows drive-letter paths (`C:\src\main.rs:10:text`) intact. Lines that
/// are really log timestamps or markup are rejected before this fold can
/// relabel them as grep output.
fn parse_grep_line(line: &str) -> Option<(&str, &str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with('<')
        || trimmed.starts_with("```")
        || TIMESTAMP_LINE_RE.is_match(trimmed)
    {
        return None;
    }

    let bytes = line.as_bytes();
    for first in memchr_positions(b':', bytes) {
        let second_start = first + 1;
        let Some(second_rel) = bytes[second_start..].iter().position(|&b| b == b':') else {
            break;
        };
        let second = second_start + second_rel;
        let path = &line[..first];
        let lineno = &line[second_start..second];
        let content = &line[second + 1..];
        if path.is_empty() || lineno.is_empty() || !lineno.bytes().all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        if looks_like_clock_split(path, lineno, content) {
            return None;
        }
        return Some((path, lineno, content));
    }
    None
}

fn memchr_positions(needle: u8, haystack: &[u8]) -> Vec<usize> {
    haystack
        .iter()
        .enumerate()
        .filter_map(|(i, &b)| (b == needle).then_some(i))
        .collect()
}

/// `HH:MM:SS`-shaped accidental split: `path` ends in the hour, `lineno` is
/// the minute, and `content` begins with the seconds field.
fn looks_like_clock_split(path: &str, lineno: &str, content: &str) -> bool {
    if lineno.len() != 2 || lineno.parse::<u8>().unwrap_or(99) > 59 {
        return false;
    }
    let hour_text = &path[path.trim_end_matches(|c: char| c.is_ascii_digit()).len()..];
    if hour_text.len() > 2 || hour_text.parse::<u8>().unwrap_or(99) > 23 {
        return false;
    }
    let second: String = content.chars().take(2).collect();
    second.len() == 2
        && second.bytes().all(|b| b.is_ascii_digit())
        && second.parse::<u8>().unwrap_or(99) <= 59
        && content.chars().nth(2).is_none_or(|c| !c.is_ascii_digit())
}

/// Removes git `index <hex>..<hex>` bookkeeping lines from true unified
/// diffs. Non-diff text is returned byte-for-byte because this fold is
/// subtractive and has no local inverse.
pub fn strip_diff_index_lines(text: &str) -> String {
    if !looks_like_unified_diff(text) {
        return text.to_string();
    }
    let lines: Vec<String> = text
        .split_terminator('\n')
        .filter(|line| !is_diff_index_line(line))
        .map(str::to_string)
        .collect();
    join_lines(&lines, text)
}

fn looks_like_unified_diff(text: &str) -> bool {
    text.lines().any(|line| line.starts_with("diff --git "))
        || (text.lines().any(|line| line.starts_with("--- "))
            && text.lines().any(|line| line.starts_with("+++ ")))
}

fn is_diff_index_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("index ") else {
        return false;
    };
    let Some((left, right)) = rest.split_once("..") else {
        return false;
    };
    let right_hex: String = right
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    !left.is_empty()
        && left.bytes().all(|b| b.is_ascii_hexdigit())
        && !right_hex.is_empty()
        && right.starts_with(&right_hex)
        && right[right_hex.len()..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace())
}

/// Remove known invisible formatting from terminal output. A redraw,
/// hyperlink or unknown escape means *all* bytes must be retained.
pub fn strip_ansi(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut out = String::with_capacity(text.len());
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => {
                if invisible_escape(&mut chars).is_none() {
                    return text.to_owned();
                }
            }
            '\r' if matches!(chars.peek(), None | Some('\n')) => out.push(ch),
            '\n' | '\t' => out.push(ch),
            c if c.is_control() => return text.to_owned(),
            _ => out.push(ch),
        }
    }
    out
}

fn invisible_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
    match chars.next()? {
        '(' if chars.next()? == 'B' => Some(()),
        '[' if chars.peek() == Some(&'?') => {
            chars.next();
            let mode: String = std::iter::from_fn(|| chars.next_if(char::is_ascii_digit)).collect();
            (matches!(mode.as_str(), "25" | "2004") && matches!(chars.next()?, 'h' | 'l'))
                .then_some(())
        }
        '[' => {
            while chars
                .next_if(|c| c.is_ascii_digit() || matches!(c, ';' | ':'))
                .is_some()
            {}
            (chars.next()? == 'm').then_some(())
        }
        ']' => {
            // Window title only. OSC 8, for example, carries a link target.
            if !matches!(chars.next()?, '0'..='2') || chars.next()? != ';' {
                return None;
            }
            loop {
                match chars.next()? {
                    '\x07' => return Some(()),
                    '\x1b' => return (chars.next()? == '\\').then_some(()),
                    c if c.is_control() => return None,
                    _ => {}
                }
            }
        }
        _ => None,
    }
}

/// Collapse only byte-identical runs. A counter or status code is data.
pub fn collapse_log_runs(text: &str) -> String {
    if text.contains("[repeated ") {
        return text.to_owned();
    }
    let mut lines = text.split_terminator('\n').peekable();
    let mut out = Vec::new();
    while let Some(line) = lines.next() {
        let mut count = 1;
        if !line.trim().is_empty() {
            while lines.next_if_eq(&line).is_some() {
                count += 1;
            }
        }
        out.push(line.to_owned());
        if count >= 3 {
            let cr = if line.ends_with('\r') { "\r" } else { "" };
            out.push(format!("[repeated {count} times]{cr}"));
        } else if count == 2 {
            out.push(line.to_owned());
        }
    }
    let candidate = join_lines(&out, text);
    if candidate.len() < text.len() && runs_match(&candidate, text) {
        candidate
    } else {
        text.to_owned()
    }
}

// Check the inverse without allocating expanded data or trusting a count.
fn runs_match(candidate: &str, text: &str) -> bool {
    let mut original = text.split_terminator('\n');
    let mut previous = None;
    for line in candidate.split_terminator('\n') {
        if let Some(count) = line.trim_end_matches('\r').strip_prefix("[repeated ") {
            let Some(n) = count
                .strip_suffix(" times]")
                .and_then(|s| s.parse::<usize>().ok())
            else {
                return false;
            };
            if previous.is_none()
                || n < 3
                || n > text.len()
                || !(1..n).all(|_| original.next() == previous)
            {
                return false;
            }
            previous = None;
        } else {
            if original.next() != Some(line) {
                return false;
            }
            previous = Some(line);
        }
    }
    original.next().is_none()
}

/// Strip only JSON whitespace outside strings. Parsing validates the
/// input, but re-serializing a Value would lose duplicate object keys,
/// round large numbers and normalize escapes.
pub fn minify_json(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text).ok()?;
    let mut compact = String::with_capacity(text.len());
    let mut quoted = false;
    let mut escaped = false;
    for ch in text.chars() {
        if !quoted && matches!(ch, ' ' | '\t' | '\r' | '\n') {
            continue;
        }
        compact.push(ch);
        if escaped {
            escaped = false;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch == '\\' && quoted {
            escaped = true;
        }
    }
    (compact.len() < text.len()).then_some(compact)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_grep_heading_groups_same_path() {
        let text = "src/main.rs:10:fn main() {}\nsrc/main.rs:12:    println!(\"hi\");\nsrc/lib.rs:1:pub mod x;\n";
        let out = fold_grep_heading(text);
        assert!(out.contains("src/main.rs:\n  10:fn main() {}\n  12:    println!(\"hi\");"));
        assert!(out.contains("src/lib.rs:1:pub mod x;"));
    }

    #[test]
    fn fold_grep_heading_is_reversible_by_concatenation() {
        let lines = [
            "src/a.rs:1:one".to_string(),
            "src/a.rs:2:two".to_string(),
            "src/b.rs:3:three".to_string(),
        ];
        let text = format!("{}\n", lines.join("\n"));
        let folded = fold_grep_heading(&text);

        let mut rebuilt: Vec<String> = Vec::new();
        let mut current_path: Option<String> = None;
        for line in folded.lines() {
            if let Some(row) = line.strip_prefix("  ") {
                let path = current_path.as_deref().expect("row follows a heading");
                rebuilt.push(format!("{path}:{row}"));
            } else if line.ends_with(':') && !line.contains(char::is_whitespace) {
                current_path = Some(line.trim_end_matches(':').to_string());
            } else {
                rebuilt.push(line.to_string());
            }
        }
        assert_eq!(rebuilt, lines);
    }

    #[test]
    fn fold_grep_heading_keeps_single_rows_and_prose() {
        let text = "just prose\nsrc/a.rs:1:only one row\nmore prose\n";
        assert_eq!(fold_grep_heading(text), text);
    }

    #[test]
    fn grep_fold_supports_windows_and_backslash_paths() {
        let text = "C:\\repo\\src\\main.rs:10:fn main() {}\nC:\\repo\\src\\main.rs:12:println!(\"hi\");\nsrc\\lib.rs:1:pub mod x;\nsrc\\lib.rs:2:pub mod y;\n";
        let out = fold_grep_heading(text);
        assert!(out.contains("C:\\repo\\src\\main.rs:\n  10:fn main() {}\n  12:println!(\"hi\");"));
        assert!(out.contains("src\\lib.rs:\n  1:pub mod x;\n  2:pub mod y;"));
    }

    #[test]
    fn grep_fold_rejects_timestamp_shapes() {
        let samples = [
            "2026/12/03 10:20:30 startup complete\n2026/12/03 10:20:31 ready\n",
            "2026-12-03T10:20:30 INFO startup\n2026-12-03T10:20:31 INFO ready\n",
            "I1203 10:20:30.123456 worker started\nI1203 10:20:31.123456 worker ready\n",
            "I, [2026-12-03 10:20:30] INFO -- startup\nI, [2026-12-03 10:20:31] INFO -- ready\n",
            "prefix 10:20:30 clock text\nprefix 10:20:31 clock text\n",
        ];
        for sample in samples {
            assert_eq!(
                fold_grep_heading(sample),
                sample,
                "timestamp folded: {sample:?}"
            );
        }
    }

    #[test]
    fn grep_fold_rejects_markup_lines() {
        let text = "<div:10:content>\n<span:12:more>\n```rust\nsrc/a.rs:1:x\n```\n";
        assert_eq!(fold_grep_heading(text), text);
    }

    #[test]
    fn diff_index_lines_strip_only_from_real_diffs() {
        let diff = "diff --git a/x b/x\nindex 1111111..2222222 100644\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            strip_diff_index_lines(diff),
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n"
        );
        let prose = "release notes\nindex 1111111..2222222 100644\nnot a diff\n";
        assert_eq!(strip_diff_index_lines(prose), prose);
    }

    #[test]
    fn strip_ansi_removes_csi_osc_and_charset_sequences() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("a\x1b[1;32mgreen"), "agreen");
        assert_eq!(strip_ansi("\x1b]0;title\x07after"), "after");
        assert_eq!(strip_ansi("\x1b(Bplain"), "plain");
        assert_eq!(strip_ansi("no escapes here"), "no escapes here");
    }

    #[test]
    fn strip_ansi_keeps_malformed_escapes_verbatim() {
        assert_eq!(strip_ansi("\x1b[31"), "\x1b[31");
        assert_eq!(strip_ansi("\x1b"), "\x1b");
        assert_eq!(strip_ansi("\x1b]unterminated"), "\x1b]unterminated");
    }

    #[test]
    fn collapse_log_runs_folds_repeats() {
        let text = "GET /api 200\nGET /api 200\nGET /api 200\ndone\n";
        assert_eq!(
            collapse_log_runs(text),
            "GET /api 200\n[repeated 3 times]\ndone\n"
        );
    }

    #[test]
    fn collapse_log_runs_preserves_trailing_digit_variants() {
        let text = "req 200\nreq 201\nreq 202\nok\n";
        assert_eq!(collapse_log_runs(text), text);
    }

    #[test]
    fn collapse_log_runs_keeps_pairs_and_blank_lines() {
        let text = "a\na\n\nb\nb\n";
        assert_eq!(collapse_log_runs(text), text);
    }

    #[test]
    fn ambiguous_grep_rows_and_repetition_markers_are_left_alone() {
        let text = "src/long_file.rs:1:x\nsrc/long_file.rs:2:y\n  3:not a hit\n";
        assert_eq!(fold_grep_heading(text), text);
        let clock = "日本語 9:04:14 first\n日本語 9:04:15 next\n";
        assert_eq!(fold_grep_heading(clock), clock);
        let text = "hello\n[repeated 3 times]\nlong message\nlong message\nlong message\n";
        assert_eq!(collapse_log_runs(text), text);
        assert_eq!(collapse_log_runs("x\nx\nx"), "x\nx\nx");
        let lines = "long message\r\nlong message\r\nlong message\r\n";
        assert_eq!(
            collapse_log_runs(lines),
            "long message\r\n[repeated 3 times]\r\n"
        );
    }

    #[test]
    fn terminal_cleanup_declines_non_formatting_and_partial_sequences() {
        for tail in [
            "\x1b[2K",
            "\x1b]8;;https://example.test\x07",
            "\rnext",
            "\x08",
            "\x1b[3",
        ] {
            let text = format!("\x1b[32mhello{tail}");
            assert_eq!(strip_ansi(&text), text);
        }
        assert_eq!(strip_ansi("\x1b[?25l日本語\x1b[?25h\r\n"), "日本語\r\n");
    }

    #[test]
    fn minify_json_retains_duplicate_keys_numbers_and_escapes() {
        let json = r#"{ "n": 18446744073709551617, "n": -0, "s": "a \" b \\ \u2603" }"#;
        assert_eq!(
            minify_json(json).as_deref(),
            Some(r#"{"n":18446744073709551617,"n":-0,"s":"a \" b \\ \u2603"}"#)
        );
    }

    #[test]
    fn minify_json_compacts_and_preserves_key_order() {
        let pretty = "{\n  \"b\": 1,\n  \"a\": [1, 2, 3]\n}\n";
        let out = minify_json(pretty).unwrap();
        assert_eq!(out, "{\"b\":1,\"a\":[1,2,3]}");

        let nested = "{\n  \"z\": {\"m\": 1, \"k\": 2},\n  \"a\": 3\n}";
        assert_eq!(
            minify_json(nested).unwrap(),
            "{\"z\":{\"m\":1,\"k\":2},\"a\":3}"
        );
    }

    #[test]
    fn minify_json_rejects_non_shortening_or_invalid_input() {
        assert!(minify_json("{\"a\":1}").is_none()); // already compact
        assert!(minify_json("not json").is_none());
        assert!(minify_json("").is_none());
    }
}
