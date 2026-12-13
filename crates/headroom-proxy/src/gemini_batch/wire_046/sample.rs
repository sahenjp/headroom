//! v0.46.0 (af9f752c) SmartCrusher string-array selection, Apache-2.0;
//! see NOTICE. This is the batch fixture profile (bias 1, cap 12), not a
//! general replacement for SmartCrusher. Nothing here admits a request.

use flate2::{write::ZlibEncoder, Compression};
use md5::{Digest, Md5};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;

const MAX_KEEP: usize = 12;
const EVENTS: &[&str] = &[
    "error",
    "exception",
    "failed",
    "failure",
    "critical",
    "fatal",
    "crash",
    "panic",
    "abort",
    "timeout",
    "denied",
    "rejected",
];

// Statistical feature only. Neither an identifier nor a recovery key.
// Cache overlapping lower-case four-character grams within this array.
// Never split UTF-8 or hash the quoted JSON representation.
fn fingerprint<'a>(text: &'a str, grams: &mut HashMap<&'a str, u64>) -> u64 {
    let mut votes = [0_i32; 64];
    let starts = text.char_indices().map(|(i, _)| i).chain([0]);
    let ends = text
        .char_indices()
        .skip(4)
        .map(|(i, _)| i)
        .chain([text.len()]);
    for (start, end) in starts.zip(ends) {
        let gram = &text[start..end];
        let hash = *grams.entry(gram).or_insert_with(|| {
            let bytes = Md5::digest(gram.as_bytes());
            u64::from_be_bytes(bytes[..8].try_into().expect("eight MD5 bytes"))
        });
        for (bit, vote) in votes.iter_mut().enumerate() {
            *vote += if (hash >> bit) & 1 != 0 { 1 } else { -1 };
        }
    }
    votes
        .iter()
        .enumerate()
        .fold(0_u64, |fp, (bit, &vote)| fp | (u64::from(vote > 0) << bit))
}

fn cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff |
        0xac00..=0xd7af | 0xf900..=0xfaff)
}

// Maximum vertical distance above the normalized diagonal of cumulative
// bigram coverage. Keep the earliest maximum, including for a flat curve.
fn knee(lower: &[String]) -> Option<usize> {
    let mut seen = HashSet::new();
    let mut curve = Vec::with_capacity(lower.len());
    for item in lower {
        let words: Vec<_> = item.split_whitespace().collect();
        match words.as_slice() {
            [] => {
                seen.insert((String::new(), String::new()));
            }
            [word] if word.chars().count() >= 2 && word.chars().any(cjk) => {
                let chars: Vec<_> = word.chars().collect();
                for pair in chars.windows(2) {
                    seen.insert((pair[0].to_string(), pair[1].to_string()));
                }
            }
            [word] => {
                seen.insert((word.to_string(), String::new()));
            }
            _ => {
                for pair in words.windows(2) {
                    seen.insert((pair[0].to_string(), pair[1].to_string()));
                }
            }
        }
        curve.push(seen.len());
    }
    let base = *curve.first()?;
    let range = *curve.last()? - base;
    if range == 0 {
        return Some(1);
    }
    let (mut best, mut chosen) = (-1.0, 0);
    for (i, &coverage) in curve.iter().enumerate() {
        let distance =
            (coverage - base) as f64 / range as f64 - i as f64 / (curve.len() - 1) as f64;
        if distance > best {
            best = distance;
            chosen = i + 1;
        }
    }
    (best >= 0.05).then_some(chosen)
}

fn ratio(s: &str) -> Option<f64> {
    if s.is_empty() {
        return Some(1.0);
    }
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    zlib.write_all(s.as_bytes()).ok()?;
    Some(zlib.finish().ok()?.len() as f64 / s.len() as f64)
}

// The v0.46.0 release uses miniz_oxide at level 1. Its compressed
// length can lie on the other side of the 0.15 test from zlib-rs.
// Keep the old decision for admission and compute a separate display
// budget. Never change the workspace flate2 backend to do this.
fn release_ratio(s: &str) -> f64 {
    if s.is_empty() {
        return 1.0;
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(s.as_bytes(), 1);
    compressed.len() as f64 / s.len() as f64
}

fn budgets(values: &[String], lower: &[String]) -> Option<(usize, usize)> {
    let n = values.len();
    let mut groups = Vec::<u64>::new();
    let mut grams = HashMap::new();
    for s in lower {
        let fp = fingerprint(s, &mut grams);
        if !groups.iter().any(|&g| (g ^ fp).count_ones() <= 3) {
            groups.push(fp);
        }
    }
    if groups.len() <= 3 {
        return Some((3, 3));
    }
    let diversity = groups.len() as f64 / n as f64;
    let floor = (n as f64 * (0.3 + 0.7 * diversity)) as usize;
    let k = match knee(lower) {
        Some(k) if diversity > 0.7 => k.max(floor),
        Some(k) => k,
        None => floor,
    }
    .clamp(3, MAX_KEEP);
    let increased = ((k as f64 * 1.2) as usize).min(MAX_KEEP);
    if k < n && k < MAX_KEEP {
        let full = values.join("\n");
        if full.len() >= 200 {
            let prefix = values[..k].join("\n");
            let adjust = |delta: f64| if delta.abs() > 0.15 { increased } else { k };
            return Some((
                adjust(ratio(&full)? - ratio(&prefix)?),
                adjust(release_ratio(&full) - release_ratio(&prefix)),
            ));
        }
    }
    Some((k, k))
}

pub(super) struct Selection<'a> {
    pub prior: Vec<&'a str>,
    pub alternative: Option<Vec<&'a str>>,
}

pub(super) fn plan(values: &[String]) -> Option<Selection<'_>> {
    if !(9..=4096).contains(&values.len()) {
        return None;
    }
    let lower: Vec<_> = values.iter().map(|s| s.to_lowercase()).collect();
    let (admission, release) = budgets(values, &lower)?;
    let prior = select_at(values, &lower, admission)?;
    let alternative = if admission == release {
        None
    } else {
        select_at(values, &lower, release).filter(|items| items != &prior)
    };
    Some(Selection { prior, alternative })
}

// Error words and length outliers are mandatory, even when they exceed
// the sampling budget. Only the stride-fill is deduplicated.
fn select_at<'a>(values: &'a [String], lower: &[String], k: usize) -> Option<Vec<&'a str>> {
    let n = values.len();
    let first = ((k as f64 * 0.30).round_ties_even() as usize).max(1);
    let last = ((k as f64 * 0.15).round_ties_even() as usize).max(1);
    let mut keep: BTreeSet<_> = (0..first).chain(n - last..n).collect();
    let lengths: Vec<_> = values.iter().map(|s| s.chars().count() as f64).collect();
    let mean = lengths.iter().sum::<f64>() / n as f64;
    let variance = lengths.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    let threshold = 2.0 * variance.sqrt();
    let mut cap = k;
    for (i, item) in lower.iter().enumerate() {
        let error = EVENTS.iter().any(|&word| item.contains(word));
        let anomaly = (lengths[i] - mean).abs() > threshold;
        if error || anomaly {
            keep.insert(i);
            cap += usize::from(error) + usize::from(anomaly);
        }
    }
    if keep.len() < k {
        let stride = ((n - 1) / (k - keep.len() + 1)).max(1);
        let mut seen: HashSet<_> = keep.iter().map(|&i| values[i].as_str()).collect();
        for i in (0..n).step_by(stride) {
            if keep.len() >= cap {
                break;
            }
            if seen.insert(values[i].as_str()) {
                keep.insert(i);
            }
        }
    }
    (keep.len() < n).then(|| keep.into_iter().map(|i| values[i].as_str()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The original regression cases must still agree on both budgets.
    fn select(values: &[String]) -> Option<Vec<&str>> {
        let sample = plan(values)?;
        assert!(sample.alternative.is_none());
        Some(sample.prior)
    }

    #[test]
    fn pinned_level_one_crossings_and_adjacent_controls() {
        let rows: Vec<_> = (0..32)
            .map(|i| {
                format!(
                    "Every row {} repeats the same template and has a metric.",
                    i % 7
                )
            })
            .collect();
        let prefix = rows[..7].join("\n");
        assert_eq!(ratio(&prefix), Some(87.0 / 391.0));
        assert_eq!(release_ratio(&prefix), 83.0 / 391.0);
        let expected: &[(usize, &[usize])] = &[
            (26, &[0, 1, 5, 10, 13, 18]),
            (27, &[0, 1, 3, 6, 11, 12]),
            (28, &[0, 1, 5, 10, 11, 13]),
            (29, &[0, 1, 5, 10, 13, 18, 21]),
            (30, &[0, 1, 5, 10, 13, 18, 22]),
            (31, &[0, 1, 6, 12, 18, 24, 30]),
            (32, &[0, 1, 5, 6, 11, 16, 17]),
        ];
        for &(n, indices) in expected {
            let sample = plan(&rows[..n]).unwrap();
            assert_eq!(sample.alternative.is_some(), (27..=31).contains(&n));
            let want: Vec<_> = indices.iter().map(|&i| rows[i].as_str()).collect();
            assert_eq!(sample.alternative.unwrap_or(sample.prior), want, "n={n}");
        }
    }

    #[test]
    fn grams_use_character_boundaries_and_strict_majority() {
        let mut cache = HashMap::new();
        for (text, expected) in [
            ("", 0xd41d8cd98f00b204_u64),
            ("a", 0x0cc175b9c0f1b6a8),
            ("東京都の倉庫", 0x34bbaa88fe960298),
            ("abcde", 0xe02c714440236482),
        ] {
            assert_eq!(fingerprint(text, &mut cache), expected);
        }
    }

    #[test]
    fn pinned_string_stride_and_mandatory_events() {
        let mut rows: Vec<_> = (0..85).map(|i| format!(
            "Stock entry {i:04}. Delivered at site {:08}. Warehouse {i:04} recorded expected quantities during inventory.", i*1243
        )).collect();
        let view = |values: &[String]| -> Vec<usize> {
            select(values)
                .unwrap()
                .iter()
                .map(|s| values.iter().position(|v| v == *s).unwrap())
                .collect()
        };
        assert_eq!(view(&rows), [0, 1, 2, 3, 12, 24, 36, 48, 60, 72, 83, 84]);
        for (i, keyword) in [(17, "Timeout"), (25, "Fatal"), (51, "crASH")] {
            rows[i].insert_str(0, keyword);
        }
        assert_eq!(view(&rows), [0, 1, 2, 3, 17, 21, 25, 42, 51, 63, 83, 84]);
        for row in &mut rows {
            row.insert_str(0, "REJECTED ");
        }
        assert!(select(&rows).is_none());
    }

    #[test]
    fn small_arrays_and_duplicate_boundaries() {
        let repeated = vec!["unchanged".to_string(); 85];
        assert!(select(&repeated[..8]).is_none());
        assert_eq!(select(&repeated).unwrap(), ["unchanged", "unchanged"]);
    }
}
