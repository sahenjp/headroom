//! Run counts and non-overlapping block references, following Headroom
//! v0.46.0 lossless_compaction.py (Apache-2.0; see NOTICE). This port
//! budgets UTF-8 bytes, streams runs and rejects ambiguous marker input.

use std::collections::{HashMap, VecDeque};

use super::{Lines, MAX_BYTES};

const MAX_BLOCKS_INPUT: usize = 20_000;
const MAX_DISTANCE_CANDIDATES: usize = 8;
const MIN_BLOCK: usize = 3;
const MAX_BLOCK: usize = 64;
const RUN: &str = "... (repeated ";
const BLOCK: &str = "... (repeats ";

/// Raw upstream wire representation. It may grow; use compact_lossless to publish it.
pub(super) fn collapse_runs(input: &str) -> Option<String> {
    let mut out = Lines::new(input, MAX_BYTES);
    let mut lines = input.split_terminator('\n').peekable();
    while let Some(line) = lines.next() {
        // A second-generation fold would change the meaning of existing markers.
        if line.starts_with(RUN) || line.starts_with(BLOCK) {
            return None;
        }
        let mut count = 1;
        while lines.next_if_eq(&line).is_some() {
            count += 1;
        }
        out.push(&[line])?;
        if count > 1 {
            out.push(&[RUN, &count.to_string(), " times)"])?;
        }
    }
    Some(out.finish())
}

fn number(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

pub(super) fn expand_runs(input: &str, max_bytes: usize) -> Option<String> {
    let mut lines = input.split_terminator('\n').peekable();
    let mut out = Lines::new(input, max_bytes);
    while let Some(line) = lines.next() {
        if line.starts_with(RUN) || line.starts_with(BLOCK) {
            return None;
        }
        if let Some(marker) = lines.next_if(|s| s.starts_with(RUN)) {
            let count = number(marker.strip_prefix(RUN)?.strip_suffix(" times)")?)?;
            if count < 2 {
                return None;
            }
            out.repeat(line, count)?;
        } else {
            out.push(&[line])?;
        }
    }
    Some(out.finish())
}

/// Match prior lines in *original* coordinates (after run collapsing).
/// Only the last eight starts with the same first line compete; the nearest
/// wins a tie and the matched block may not overlap its anchor.
pub(super) fn fold_blocks(input: &str) -> Option<String> {
    let lines: Vec<_> = input
        .split_terminator('\n')
        .take(MAX_BLOCKS_INPUT + 1)
        .collect();
    if !(MIN_BLOCK * 2..=MAX_BLOCKS_INPUT).contains(&lines.len()) {
        return None;
    }
    let mut positions: HashMap<&str, VecDeque<usize>> = HashMap::new();
    let mut out = Lines::new(input, MAX_BYTES);
    let mut changed = false;
    let mut i = 0;
    while i < lines.len() {
        let (mut longest, mut distance) = (0, 0);
        if let Some(prev) = positions.get(lines[i]) {
            for &start in prev.iter().rev() {
                let limit = MAX_BLOCK.min(lines.len() - i).min(i - start);
                let length = (0..limit)
                    .take_while(|&k| lines[start + k] == lines[i + k])
                    .count();
                if length > longest {
                    (longest, distance) = (length, i - start);
                }
            }
        }
        let mut step = 1;
        if longest >= MIN_BLOCK {
            let marker = format!("{BLOCK}{longest} lines from {distance} lines back)");
            let chars = lines[i..i + longest]
                .iter()
                .map(|line| line.chars().count() + 1)
                .sum::<usize>();
            if chars > marker.len() + 1 {
                out.push(&[&marker])?;
                step = longest;
                changed = true;
            }
        }
        if step == 1 {
            out.push(&[lines[i]])?;
        }
        for (offset, line) in lines[i..i + step].iter().enumerate() {
            let recent = positions.entry(line).or_default();
            if recent.len() == MAX_DISTANCE_CANDIDATES {
                recent.pop_front();
            }
            recent.push_back(i + offset);
        }
        i += step;
    }
    changed.then(|| out.finish())
}

pub(super) fn expand_config(input: &str, max_bytes: usize) -> Option<String> {
    // A two-line run can *increase* the intermediate. Two empty lines
    // occupy 2 bytes and become a 24-byte marker representation. Keep
    // that stage independently bounded, including on hostile input.
    let mut out = Lines::new(input, max_bytes.saturating_mul(12).min(MAX_BYTES));
    let mut rows: Vec<&str> = Vec::new();
    for line in input.split_terminator('\n') {
        if let Some(marker) = line.strip_prefix(BLOCK) {
            let (len, dist) = marker
                .strip_suffix(" lines back)")?
                .split_once(" lines from ")?;
            let (len, dist) = (number(len)?, number(dist)?);
            let start = rows.len().checked_sub(dist)?;
            if !(MIN_BLOCK..=MAX_BLOCK).contains(&len)
                || len > dist
                || rows.len() + len > MAX_BLOCKS_INPUT
            {
                return None;
            }
            for &row in &rows[start..start + len] {
                out.push(&[row])?;
            }
            rows.extend_from_within(start..start + len);
        } else {
            if rows.len() == MAX_BLOCKS_INPUT {
                return None;
            }
            out.push(&[line])?;
            rows.push(line);
        }
    }
    expand_runs(&out.finish(), max_bytes)
}
