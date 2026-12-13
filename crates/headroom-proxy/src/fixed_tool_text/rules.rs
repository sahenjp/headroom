// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../../NOTICE and ../../LICENSE-APACHE.
// Bounded v0.46.0 live_zone subset adapted from log_compressor.rs and
// diff_compressor.rs at af9f752. No store keys are emitted or consumed.
use headroom_core::{
    content::{detect_for_compression, ContentType},
    tokens::EstimatingTokenCounter,
};

pub(super) const MAX_TEXT: usize = 131_072;

#[derive(Clone, Copy)]
pub(super) struct Arms {
    logs: bool,
    diffs: bool,
}

impl Arms {
    pub(super) fn parse(disabled: &str) -> Self {
        let mut out = Self {
            logs: true,
            diffs: true,
        };
        for name in disabled.split(',').map(str::trim) {
            match name {
                "build" | "build_output" => out.logs = false,
                "diff" | "git_diff" => out.diffs = false,
                _ => {}
            }
        }
        out
    }
}

pub(super) fn preview(text: &str, arms: Arms) -> Option<String> {
    if !(512..=MAX_TEXT).contains(&text.len())
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n'))
    {
        return None;
    }
    // Do not archive previous summaries, retrieval results or apparent
    // credential dumps. This is not a promise to redact arbitrary tool
    // output: the owner must explicitly allow plaintext local retention.
    let lower = text.to_ascii_lowercase();
    if [
        "<<ccr:",
        "hash=",
        "lines omitted",
        "files changed,",
        "authorization:",
        "x-headroom-",
        "x-api-key",
        "bearer ",
        "private key-----",
        "api_key=",
        "password=",
        "access_token=",
        "secret=",
        "set-cookie:",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return None;
    }
    let lines: Vec<_> = text.split('\n').take(4097).collect();
    if !(50..=4096).contains(&lines.len()) || lines.iter().any(|s| s.len() > 4096) {
        return None;
    }
    let rendered = match detect_for_compression(text)? {
        ContentType::BuildOutput if arms.logs => log(&lines)?,
        ContentType::GitDiff if arms.diffs => diff(&lines)?,
        _ => return None,
    };
    let counter = EstimatingTokenCounter::new();
    (!rendered.is_empty()
        && rendered.len() < text.len()
        && counter.count_text(&rendered) < counter.count_text(text))
    .then_some(rendered)
}

fn severity(line: &str) -> Option<&str> {
    if line.is_empty() {
        return Some("");
    }
    // A plain severity or an unambiguous timestamp followed by severity.
    // The level must be the first word, as in the native leftmost matcher.
    let mut rest = line;
    if line.as_bytes()[0].is_ascii_digit() {
        // In af9f752, ISO timestamps joined with 'T' are routed to the
        // search detector by the earlier path:line:content pattern.
        let stamp = line.get(..19)?;
        let pattern = b"0000-00-00 00:00:00";
        if !stamp.bytes().zip(pattern).all(|(a, &b)| {
            if b == b'0' {
                a.is_ascii_digit()
            } else {
                a == b
            }
        }) {
            return None;
        }
        rest = &line[19..];
        if let Some(fraction) = rest.strip_prefix('.') {
            let next = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
            if !(1..=9).contains(&(fraction.len() - next.len())) {
                return None;
            }
            rest = next;
        }
        rest = rest.strip_prefix('Z').unwrap_or(rest).strip_prefix(' ')?;
    }
    match rest.split_once(' ')?.0.trim_end_matches(':') {
        "INFO" | "Info" | "info" => Some("INFO"),
        "TRACE" | "Trace" | "trace" | "DEBUG" | "Debug" | "debug" => Some(""),
        "ERROR" | "Error" | "error" | "FATAL" | "Fatal" | "fatal" | "CRITICAL" | "critical" => {
            Some("ERROR")
        }
        "FAIL" | "FAILED" | "Fail" | "Failed" | "fail" | "failed" => Some("FAIL"),
        "WARN" | "WARNING" | "Warn" | "Warning" | "warn" | "warning" => Some("WARN"),
        _ => None,
    }
}

fn log(lines: &[&str]) -> Option<String> {
    let mut keep = vec![false; lines.len()];
    let mut warning = None;
    let mut levels = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let level = severity(line)?;
        levels.push(level);
        match level {
            "ERROR" | "FAIL" => {}
            "WARN" if warning == Some(line) => continue,
            // Avoid guessing the native path/number warning normalizer.
            "WARN" if warning.is_some() => return None,
            "WARN" => warning = Some(line),
            _ => continue,
        }
        keep[i.saturating_sub(3)..(i + 4).min(lines.len())].fill(true);
    }
    let mut out: Vec<_> = lines
        .iter()
        .zip(&keep)
        .filter_map(|(&s, &yes)| yes.then_some(s))
        .collect();
    // At bias=0 the native adaptive cap is never below ten. Never guess
    // whether the zlib or redundancy path would lower it for larger sets.
    if out.len() > 10 {
        return None;
    }
    let n = lines.len() - out.len();
    let mut parts = Vec::new();
    for label in ["ERROR", "FAIL", "WARN", "INFO"] {
        let count = levels
            .iter()
            .zip(&keep)
            .filter(|(l, yes)| **l == label && !**yes)
            .count();
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    let summary = if parts.is_empty() {
        format!("[{n} lines omitted]")
    } else {
        format!("[{n} lines omitted: {}]", parts.join(", "))
    };
    out.push(&summary);
    Some(out.join("\n"))
}

// A well-formed non-combined hunk. Unfamiliar metadata is not context.
// File/hunk caps are admission limits, not permission to drop edits.
fn diff(lines: &[&str]) -> Option<String> {
    let mut input = lines.iter().copied().peekable();
    let mut out = Vec::new();
    let mut files = 0;
    let (mut added, mut deleted) = (0, 0);
    while let Some(start) = input.next() {
        files += 1;
        let (old, new) = start.strip_prefix("diff --git a/")?.split_once(" b/")?;
        if files > 20 || old.is_empty() || old != new || old.chars().any(char::is_whitespace) {
            return None;
        }
        out.push(start.to_owned());
        if let Some(index) = input.peek().and_then(|s| s.strip_prefix("index ")) {
            let (left, right) = index.strip_suffix(" 100644")?.split_once("..")?;
            if ![left, right]
                .iter()
                .all(|s| (4..=64).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit()))
            {
                return None;
            }
            input.next();
        }
        let before = input.next()?;
        let after = input.next()?;
        if before.strip_prefix("--- a/")? != old || after.strip_prefix("+++ b/")? != new {
            return None;
        }
        out.extend([before.to_owned(), after.to_owned()]);
        let mut hunks = 0;
        while input.peek().is_some_and(|line| line.starts_with("@@ ")) {
            let header = input.next()?;
            hunks += 1;
            if hunks > 10 {
                return None;
            }
            let mut body = Vec::new();
            while let Some(&line) = input.peek() {
                if line.starts_with("@@ ") || line.starts_with("diff --git ") {
                    break;
                }
                input.next();
                if line.is_empty() && input.peek().is_some() {
                    return None;
                }
                body.push(line);
            }
            let (a, d) = trim_hunk(header, &body, &mut out)?;
            added += a;
            deleted += d;
        }
        if hunks == 0 {
            return None;
        }
    }
    out.push(format!(
        "[{files} files changed, +{added} -{deleted} lines]"
    ));
    // Native emits an MD5 retrieval hint here below 80%. Do not advertise
    // a lookup that cannot be resolved with this owner's full SHA-256.
    (out.len() as f64 >= lines.len() as f64 * 0.8).then(|| out.join("\n"))
}

fn range(s: &str) -> Option<(usize, usize)> {
    let (n, count) = s.split_once(',').unwrap_or((s, "1"));
    if ![n, count]
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let start: usize = n.parse().ok()?;
    let len: usize = count.parse().ok()?;
    start.checked_add(len)?;
    Some((
        if len == 0 {
            start.checked_add(1)?
        } else {
            start
        },
        len,
    ))
}

fn render_range(start: usize, count: usize) -> String {
    match count {
        0 => format!("{},0", start.saturating_sub(1)),
        1 => start.to_string(),
        _ => format!("{start},{count}"),
    }
}

fn trim_hunk(header: &str, lines: &[&str], out: &mut Vec<String>) -> Option<(usize, usize)> {
    let (ranges, heading) = header.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let (old_at, old_len) = range(old)?;
    let (new_at, new_len) = range(new)?;
    let mut positions = vec![(0usize, 0usize)];
    let mut keep = vec![false; lines.len()];
    let (mut added, mut deleted) = (0, 0);
    for (i, line) in lines.iter().enumerate() {
        let &(before, after) = positions.last()?;
        let next = if line.starts_with(' ') {
            (before + 1, after + 1)
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
            (before, after + 1)
        } else if line.starts_with('-') && !line.starts_with("---") && *line != "-- " {
            deleted += 1;
            (before + 1, after)
        } else if line.is_empty() || *line == r"\ No newline at end of file" {
            (before, after)
        } else {
            return None;
        };
        if line.starts_with(['+', '-']) {
            keep[i.saturating_sub(2)..(i + 3).min(lines.len())].fill(true);
        } else if line.starts_with('\\') {
            // Isolated metadata would form a zero-range hunk. Decline it.
            if i == 0 || !lines[i - 1].starts_with(['+', '-']) {
                return None;
            }
            keep[i] = true;
        }
        positions.push(next);
    }
    if added + deleted == 0 || positions.last()? != &(old_len, new_len) {
        return None;
    }
    let mut start = 0;
    while start < lines.len() {
        if !keep[start] {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < lines.len() && keep[end] {
            end += 1;
        }
        if start == 0 && end == lines.len() {
            out.push(header.to_owned());
        } else {
            let (o, n) = positions[start];
            let old = render_range(old_at.checked_add(o)?, positions[end].0 - o);
            let new = render_range(new_at.checked_add(n)?, positions[end].1 - n);
            out.push(format!("@@ -{old} +{new} @@{heading}"));
        }
        out.extend(lines[start..end].iter().map(|&line| line.to_owned()));
        start = end;
    }
    Some((added, deleted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview_all(text: &str) -> Option<String> {
        preview(text, Arms::parse(""))
    }

    #[test]
    fn release_quiet_log_preserves_marker_free_wire_and_line_gate() {
        let row = "2024-01-01 12:00:01 INFO worker #3: record complete\n";
        assert_eq!(preview_all(&row.repeat(48)), None);
        assert_eq!(
            preview_all(&row.repeat(49)).unwrap(),
            "[50 lines omitted: 49 INFO]"
        );
        assert_eq!(
            preview_all(&row.repeat(250)).unwrap(),
            "[251 lines omitted: 250 INFO]"
        );
        assert_eq!(
            preview_all(&row.replace(" INFO ", " DEBUG ").repeat(251)).unwrap(),
            "[252 lines omitted]"
        );
        assert_eq!(preview_all(&"INFO hi\n".repeat(50)), None);
        for mode in ["build", "json_array, build_output, search"] {
            assert!(preview(&row.repeat(250), Arms::parse(mode)).is_none());
        }
    }

    #[test]
    fn log_alert_context_and_unsupported_variants() {
        let mut rows: Vec<_> = (0..100)
            .map(|i| format!("INFO task {i} complete"))
            .collect();
        rows[50] = "ERROR failed to finish".to_string();
        let selected = preview_all(&rows.join("\n")).unwrap();
        assert_eq!(
            selected,
            format!("{}\n[93 lines omitted: 93 INFO]", rows[47..54].join("\n"))
        );
        rows[10] = "ERROR second".to_owned();
        assert!(preview_all(&rows.join("\n")).is_none());
        rows[10] = "INFO <<ccr:original>>".to_owned();
        assert!(preview_all(&rows.join("\n")).is_none());
        rows[10] = "INFO Authorization: private".to_owned();
        assert!(preview_all(&rows.join("\n")).is_none());
        rows[10] = "2024-01-01T12:13:14.123Z INFO not log-routed".to_owned();
        assert!(preview_all(&rows.join("\n")).is_none());
    }

    #[test]
    fn split_hunk_renumbers_both_sides_and_preserves_changes_and_heading() {
        let lines = [
            " skip", " a", " b", "-old", "+current", "+another", " c", " d", " skip", " skip",
            " e", " f", "-gone", " g", " h", " skip",
        ];
        let mut out = Vec::new();
        assert_eq!(
            trim_hunk("@@ -100,14 +200,14 @@ section", &lines, &mut out),
            Some((2, 2))
        );
        assert_eq!(
            out,
            [
                "@@ -101,5 +201,6 @@ section",
                " a",
                " b",
                "-old",
                "+current",
                "+another",
                " c",
                " d",
                "@@ -108,5 +209,4 @@ section",
                " e",
                " f",
                "-gone",
                " g",
                " h",
            ]
        );
        assert!(trim_hunk("@@ -100,13 +200,14 @@ section", &lines, &mut out).is_none());
        assert!(trim_hunk("@@ -0,1 +1,1 @@", &["-old", "+new", "annotation"], &mut out).is_none());
        assert!(range(&format!("{},1", usize::MAX)).is_none());
    }

    #[test]
    fn diff_requires_a_real_patch_and_never_forges_retrieval() {
        let mut lines = vec![
            "diff --git a/x b/x",
            "--- a/x",
            "+++ b/x",
            "@@ -1,53 +1,53 @@",
        ];
        lines.extend([" context"; 52]);
        lines.extend(["-before", "+after", ""]);
        assert!(diff(&lines).is_none()); // would require a native MD5 reference
        lines[2] = "Binary files a/x and b/x differ";
        assert!(diff(&lines).is_none());
        lines[2] = "+++ b/y";
        assert!(diff(&lines).is_none());
        assert!(!Arms::parse("git_diff").diffs && !Arms::parse("diff").diffs);
    }
}
