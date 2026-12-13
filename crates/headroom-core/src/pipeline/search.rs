//! File, directory and whole-clock headings adapted from v0.46.0
//! lossless_compaction.py (Apache-2.0; see NOTICE). Inverses use a
//! bounded UTF-8 writer, including for inputs with a huge repeated path.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use super::{Lines, LosslessCodec, MAX_BYTES};

const MAX_SEARCH_LINES: usize = 131_072;

static DATA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+:").unwrap());
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:",
        r"\d{4}-\d{2}-\d{2}[ T]\d{1,2}:\d{2}|",
        r"\d{4}/\d{2}/\d{2}[ T]\d{1,2}:\d{2}|",
        r"\d{2}/\d{2}/\d{2,4}[ T]\d{1,2}:\d{2}|",
        r"[A-Z][a-z]{2}\s+\d{1,2}\s+\d{1,2}:\d{2}|",
        r"[IWEF]\d{4}\s+\d{1,2}:\d{2}|",
        r"[DIWEFA], \[\d{4}-\d{2}-\d{2}T\d{2}:\d{2}|",
        r"\d{1,2}:\d{2}:\d{2}(?:[.,]\d+)?(?:\s|\]|$))",
    ))
    .unwrap()
});
static ACCESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[^\s:]+ [^\s:]+ \[\d{2}/[A-Z][a-z]{2}/\d{4}:\d{2}:\d{2}").unwrap()
});
static CLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,2}:[0-5]\d:[0-5]\d(?:\D|$)").unwrap());
static OPENER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:\d{4}-\d{2}-\d{2}[ T]|, \d{4} |\| |[\[="])$"#).unwrap());

pub(super) fn contains_clock(text: &str) -> bool {
    static ANY_CLOCK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d{1,2}:[0-5]\d:[0-5]\d(?:\D|$)").unwrap());
    ANY_CLOCK.is_match(text)
}

pub(crate) fn timestamp(line: &str) -> bool {
    let trimmed = line.trim_start();
    let s = trimmed.strip_prefix('[').unwrap_or(trimmed);
    TIMESTAMP.is_match(s)
        || s.split_once(' ').is_some_and(|(host, rest)| {
            !host.is_empty()
                && host.chars().count() <= 255
                && host
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
                && ACCESS.is_match(rest)
        })
}

fn grep(line: &str) -> Option<(&str, &str)> {
    let (path, row) = line.split_once(':')?;
    (!path.is_empty() && DATA.is_match(row) && !timestamp(line)).then_some((path, row))
}

fn clock_heading(line: &str, path: &str) -> Option<usize> {
    let hour = path.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    (hour < path.len() && CLOCK.is_match(&line[hour..]) && OPENER.is_match(&path[..hour]))
        .then_some(hour)
}

fn colon_clock(line: &str) -> bool {
    line.strip_prefix(':').is_some_and(|s| CLOCK.is_match(s))
}

pub(super) fn search_heading(input: &str, clocks: bool) -> Option<String> {
    let lines: Vec<_> = input
        .split_terminator('\n')
        .take(MAX_SEARCH_LINES + 1)
        .collect();
    if lines.len() > MAX_SEARCH_LINES {
        return None;
    }
    let mut splits: Vec<_> = lines.iter().map(|s| grep(s)).collect();
    if clocks {
        // A non-clock row with the same path establishes that this is a
        // file, even if some of its line numbers could be read as minutes.
        let mut files = HashSet::new();
        for (&line, &split) in lines.iter().zip(&splits) {
            if let Some((path, _)) = split {
                if clock_heading(line, path).is_none() {
                    files.insert(path);
                }
            }
        }
        for (&line, split) in lines.iter().zip(&mut splits) {
            if let Some((path, row)) = *split {
                if let Some(hour) = clock_heading(line, path) {
                    if !files.contains(path) {
                        *split = Some(line.split_at(hour));
                    }
                } else if CLOCK.is_match(row) && OPENER.is_match(path) {
                    // This is a grep row, not a clock. Keep its leading colon.
                    *split = Some(line.split_at(path.len()));
                }
            }
        }
    }
    let mut out = Lines::new(input, MAX_BYTES);
    let mut active = None;
    for (i, &line) in lines.iter().enumerate() {
        let Some((heading, row)) = splits[i] else {
            active = None;
            out.push(&[line])?;
            continue;
        };
        let ambiguous_next =
            clocks && lines.get(i + 1).is_some_and(|s| colon_clock(s)) && OPENER.is_match(heading);
        let singleton = active != Some(heading)
            && heading.len() + row.len() == line.len()
            && !matches!(splits.get(i + 1), Some(Some((next, _))) if *next == heading);
        if ambiguous_next || singleton {
            active = None;
            out.push(&[line])?;
            continue;
        }
        if active != Some(heading) {
            out.push(&[heading])?;
            active = Some(heading);
        }
        out.push(&[row])?;
    }
    Some(out.finish())
}

pub(super) fn search_dir_heading(input: &str, backslash: bool) -> Option<String> {
    let mut out = Lines::new(input, MAX_BYTES);
    let mut active = None;
    for line in input.split_terminator('\n') {
        let cut =
            grep(line).and_then(|(path, _)| path.rfind(|c| c == '/' || (backslash && c == '\\')));
        if let Some(cut) = cut {
            let (directory, row) = line.split_at(cut + 1);
            if active != Some(directory) {
                out.push(&[directory])?;
                active = Some(directory);
            }
            out.push(&[row])?;
        } else {
            active = None;
            out.push(&[line])?;
        }
    }
    Some(out.finish())
}

fn dir_data(line: &str) -> bool {
    line.split_once(':')
        .is_some_and(|(base, row)| !base.is_empty() && !base.contains('/') && DATA.is_match(row))
}

pub(super) fn expand_search(input: &str, codec: LosslessCodec, max_bytes: usize) -> Option<String> {
    let mut out = Lines::new(input, max_bytes);
    let mut lines = input.split_terminator('\n').peekable();
    let mut active = None;
    let mut clock = false;
    while let Some(line) = lines.next() {
        match codec {
            LosslessCodec::SearchHeading | LosslessCodec::SearchHeadingLegacy => {
                let data = DATA.is_match(line);
                if let Some(path) = active {
                    if data || (clock && colon_clock(line)) {
                        let glued = clock && (line.starts_with(':') || CLOCK.is_match(line));
                        out.push(&[path, if glued { "" } else { ":" }, line])?;
                        continue;
                    }
                }
                if !data {
                    clock = codec == LosslessCodec::SearchHeading && OPENER.is_match(line);
                    if lines
                        .peek()
                        .is_some_and(|next| DATA.is_match(next) || (clock && colon_clock(next)))
                    {
                        active = Some(line);
                        continue;
                    }
                }
            }
            LosslessCodec::SearchDirHeading { backslash } => {
                if let Some(dir) = active {
                    if dir_data(line) {
                        out.push(&[dir, line])?;
                        continue;
                    }
                }
                if (line.ends_with('/') || (backslash && line.ends_with('\\')))
                    && lines.peek().is_some_and(|next| dir_data(next))
                {
                    active = Some(line);
                    continue;
                }
            }
            _ => return None,
        }
        active = None;
        out.push(&[line])?;
    }
    Some(out.finish())
}
