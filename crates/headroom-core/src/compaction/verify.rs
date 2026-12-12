// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors
// Adapted from headroomlabs-ai/headroom v0.46.0 (af9f752), see ../../NOTICE.
// Local changes: module documentation, integration with this crate's encoder
// and tests, a checked run bound and repeat_n; formatter-dependent tests excluded.

//! Strict decoder for csv-schema output.
//!
//! Implements the wire grammar documented in Headroom v0.46.0’s `formatter.rs` and
//! nothing else. [`decode`] is a total function: it returns exactly the
//! array the text encodes, or `None`; it never returns a partial or
//! guessed value and never panics on malformed input. The public Python
//! decoder (`headroom/transforms/compaction_codec.py`) implements the same
//! grammar, and the fixtures under the upstream `tests/parity/fixtures/compaction_codec/`
//! hold both to the same answers.
//!
//! [`decodes_to`] is the gate behind every "lossless" label: the rendered
//! *text* (not the IR it came from) must decode to the input exactly, with
//! [`same_json`] semantics (JSON type, object key order and the lexical
//! form of numbers all included).

use std::collections::{HashMap, HashSet};

use serde::de;
use serde_json::{Map, Number, Value};

/// Substrings that mark removed or offloaded content. A text holding any
/// of them, anywhere, cannot be reversed from the text alone.
pub const REMOVAL_MARKERS: [&str; 4] = [
    "<<ccr:",
    "__dropped:",
    "_ccr_dropped",
    "Retrieve more: hash=",
];

const CCR_PREFIX: &str = "<<ccr:";
/// Largest text the decoder reads.
pub const MAX_TEXT_BYTES: usize = 64 << 20;
/// Most `.`-separated segments in a column name.
pub const MAX_PATH_SEGMENTS: usize = 64;
/// Most renders nested inside one another through `table` cells.
pub const MAX_TABLE_NESTING: usize = 3;
/// Deepest JSON nesting a `json` cell may hold: `serde_json`'s own
/// recursion limit, so a deeper cell is "not JSON" in both decoders.
pub const MAX_JSON_DEPTH: usize = 127;
/// Most decoded output per character of text: every present cell is
/// charged its column path plus its value text (the legend string for a
/// legend cell), in characters, and decoding stops past this multiple of
/// the text's length. A long name or legend value repeated on every row
/// cannot blow the output up.
pub const MAX_EXPANSION: usize = 64;
/// Longest number token. Python refuses to parse longer integers by
/// default (`sys.int_info.str_digits_check_threshold` is 640), so both
/// decoders reject them instead of disagreeing.
pub const MAX_NUMBER_LEN: usize = 640;

/// Resolves the hash of a bare `<<ccr:HASH,KIND,SIZE>>` cell to the string
/// it replaced.
pub type CcrResolver<'r> = &'r dyn Fn(&str) -> Option<String>;

/// The array `text` encodes, or `None`.
pub fn decode(text: &str) -> Option<Vec<Value>> {
    decode_inner(text, None)
}

/// Like [`decode`], but a bare `<<ccr:HASH,...>>` cell in a `string` or
/// `json` column decodes to `resolve(HASH)`. Every other removal marker
/// still rejects the text. Used to check renders whose opaque cells live
/// in a CCR store: such a render is reversible *with the store*, which is
/// not what "lossless" means, so callers label it differently.
pub fn decode_with_ccr(text: &str, resolve: CcrResolver<'_>) -> Option<Vec<Value>> {
    decode_inner(text, Some(resolve))
}

/// True when `rendered` decodes, from the text alone, to exactly `items`.
pub fn decodes_to(rendered: &str, items: &[Value]) -> bool {
    decode(rendered).is_some_and(|d| same_items(&d, items))
}

/// True when `rendered` decodes to exactly `items` once its CCR cells are
/// resolved through `resolve`.
pub fn decodes_to_with_ccr(rendered: &str, items: &[Value], resolve: CcrResolver<'_>) -> bool {
    decode_with_ccr(rendered, resolve).is_some_and(|d| same_items(&d, items))
}

fn same_items(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_json(x, y))
}

/// Exact JSON equality: same type, same string, same number token
/// (`1`, `1.0` and `1e0` differ; this crate enables `arbitrary_precision`),
/// and objects with the same keys **in the same order**.
/// `serde_json::Value`'s own `==` ignores key order.
pub fn same_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((ka, va), (kb, vb))| ka == kb && same_json(va, vb))
        }
        (Value::Array(x), Value::Array(y)) => same_items(x, y),
        _ => a == b,
    }
}

fn decode_inner(text: &str, ccr: Option<CcrResolver<'_>>) -> Option<Vec<Value>> {
    if text.len() > MAX_TEXT_BYTES {
        return None;
    }
    // A render never starts with `"`; text that does is read as one JSON
    // string wrapping a render (how tool results store one), and every
    // check below applies to the unwrapped text.
    if text.starts_with('"') {
        let inner: String = serde_json::from_str(text).ok()?;
        return decode_render(&inner, ccr);
    }
    decode_render(text, ccr)
}

fn decode_render(text: &str, ccr: Option<CcrResolver<'_>>) -> Option<Vec<Value>> {
    // serde_json reads these keys as numbers or raw values, Python as
    // object keys; the two decoders could not agree on such text.
    if text.contains(super::unique_keys::SERDE_PRIVATE_PREFIX) {
        return None;
    }
    let skip_ccr = ccr.is_some();
    if REMOVAL_MARKERS
        .iter()
        .any(|m| !(skip_ccr && *m == CCR_PREFIX) && text.contains(m))
    {
        return None;
    }
    let mut d = Decoder {
        ccr,
        budget: text.len(),
        spent: 0,
        cap: MAX_EXPANSION.saturating_mul(text.chars().count()),
    };
    let (rows, rest) = d.render(text, 0)?;
    rest.is_empty().then_some(rows)
}

struct Decoder<'r> {
    ccr: Option<CcrResolver<'r>>,
    /// Upper bound on rows: every record takes at least one byte, so a
    /// declared count above the text length can never be satisfied.
    budget: usize,
    /// Output charged so far, and its cap (see [`MAX_EXPANSION`]).
    spent: usize,
    cap: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Int,
    Float,
    Bool,
    Str,
    Json,
    Null,
    Table,
}

struct Column {
    name: String,
    path: Vec<String>,
    /// Characters in the path's segments: what a cell is charged for it.
    path_chars: usize,
    kind: Kind,
    legend: Option<Vec<String>>,
}

/// One raw cell: whether it was quoted, and its (unescaped) text.
struct Cell {
    quoted: bool,
    text: String,
}

impl Decoder<'_> {
    fn render<'a>(&mut self, text: &'a str, nesting: usize) -> Option<(Vec<Value>, &'a str)> {
        match text.strip_prefix("__buckets:") {
            Some(after) => self.buckets(after, nesting),
            None => self.table(text, nesting),
        }
    }

    /// `__buckets:` cell LF `__order:` runs LF (`__key:` cell LF table){B}
    fn buckets<'a>(&mut self, text: &'a str, nesting: usize) -> Option<(Vec<Value>, &'a str)> {
        let (_discriminator, rest) = cell(text)?;
        let rest = rest.strip_prefix('\n')?.strip_prefix("__order:")?;
        let (line, mut rest) = rest.split_once('\n')?;
        let order = parse_runs(line, self.budget)?;
        let n_buckets = order.iter().max()? + 1;
        // Every bucket holds at least one row, so a larger index is
        // invalid; checked before `counts` is sized by it.
        if n_buckets > order.len() {
            return None;
        }
        let mut counts = vec![0usize; n_buckets];
        for &b in &order {
            counts[b] += 1;
        }
        if counts.contains(&0) {
            return None;
        }
        let mut tables = Vec::with_capacity(n_buckets);
        for count in counts {
            rest = rest.strip_prefix("__key:")?;
            let (_key, after) = cell(rest)?;
            let (rows, after) = self.table(after.strip_prefix('\n')?, nesting)?;
            if rows.len() != count {
                return None;
            }
            tables.push(rows.into_iter());
            rest = after;
        }
        let rows = order
            .iter()
            .map(|&b| tables[b].next())
            .collect::<Option<Vec<_>>>()?;
        Some((rows, rest))
    }

    /// header LF legend{K} record{N}
    fn table<'a>(&mut self, text: &'a str, nesting: usize) -> Option<(Vec<Value>, &'a str)> {
        let (header, mut rest) = text.split_once('\n')?;
        let (mut cols, n_rows, n_legends) = parse_header(header)?;
        if n_rows > self.budget {
            return None;
        }
        // Legend targets: string columns by name, each usable once.
        let mut open: HashMap<String, usize> = HashMap::new();
        if n_legends > 0 {
            open.extend(
                cols.iter()
                    .enumerate()
                    .filter(|(_, c)| c.kind == Kind::Str)
                    .map(|(i, c)| (c.name.clone(), i)),
            );
        }
        for _ in 0..n_legends {
            let (line, after) = rest.split_once('\n')?;
            let (i, legend) = parse_legend(&open, line)?;
            open.remove(cols[i].name.as_str());
            cols[i].legend = Some(legend);
            rest = after;
        }
        // Each record takes at least one byte of what is left.
        let mut rows = Vec::with_capacity(n_rows.min(rest.len()));
        for _ in 0..n_rows {
            let (record, after) = self.record(rest, &cols, nesting)?;
            rows.push(record);
            rest = after;
        }
        Some((rows, rest))
    }

    fn record<'a>(
        &mut self,
        mut text: &'a str,
        cols: &[Column],
        nesting: usize,
    ) -> Option<(Value, &'a str)> {
        let mut rec = Map::new();
        if cols.is_empty() {
            return Some((Value::Object(rec), text.strip_prefix('\n')?));
        }
        for (i, col) in cols.iter().enumerate() {
            let (raw, after) = cell(text)?;
            if let Some(v) = self.value(raw, col, nesting)? {
                assign(&mut rec, &col.path, v)?;
            }
            let sep = if i + 1 == cols.len() { '\n' } else { ',' };
            text = after.strip_prefix(sep)?;
        }
        Some((Value::Object(rec), text))
    }

    /// `Some(None)` = key absent; `None` = reject the whole text.
    fn value(&mut self, cell: Cell, col: &Column, nesting: usize) -> Option<Option<Value>> {
        if !cell.quoted && cell.text.is_empty() {
            return Some(None);
        }
        if let Some(legend) = &col.legend {
            if !cell.quoted && cell.text != "null" {
                let s = legend.get(parse_decimal(&cell.text)?)?;
                self.charge(col.path_chars + s.chars().count())?;
                return Some(Some(Value::String(s.clone())));
            }
        }
        self.charge(col.path_chars + cell.text.chars().count())?;
        if !cell.quoted && cell.text == "null" {
            return Some(Some(Value::Null));
        }
        if col.legend.is_some() {
            return Some(Some(Value::String(cell.text)));
        }
        if !cell.quoted && cell.text.starts_with(CCR_PREFIX) {
            if !matches!(col.kind, Kind::Str | Kind::Json) {
                return None;
            }
            let resolve = self.ccr?;
            return Some(Some(Value::String(resolve(ccr_hash(&cell.text)?)?)));
        }
        let v = match (col.kind, cell.quoted) {
            (Kind::Str, _) => Value::String(cell.text),
            (Kind::Int | Kind::Float, false) => number(&cell.text)?,
            (Kind::Bool, false) => match cell.text.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return None,
            },
            (Kind::Json, _) => match strict_json(&cell.text)? {
                Some(v) => {
                    // A legacy renderer put generated nested tables in
                    // `json` cells as `{"_compaction": ...}` objects, so an
                    // object of that shape cannot be told apart from data.
                    if v.as_object().is_some_and(|o| o.contains_key("_compaction")) {
                        return None;
                    }
                    v
                }
                None => Value::String(cell.text),
            },
            (Kind::Table, true) => {
                if nesting >= MAX_TABLE_NESTING {
                    return None;
                }
                let (rows, rest) = self.render(&cell.text, nesting + 1)?;
                if !rest.is_empty() {
                    return None;
                }
                Value::Array(rows)
            }
            _ => return None,
        };
        Some(Some(v))
    }
}

impl Decoder<'_> {
    /// Charge `n` characters of output; `None` once past the cap.
    fn charge(&mut self, n: usize) -> Option<()> {
        self.spent = self.spent.saturating_add(n);
        (self.spent <= self.cap).then_some(())
    }
}

/// `[N]{decl,...}` optionally followed by ` __dict:K`.
fn parse_header(line: &str) -> Option<(Vec<Column>, usize, usize)> {
    if line.contains('\r') {
        return None;
    }
    let (count, rest) = line.strip_prefix('[')?.split_once("]{")?;
    let (count, marked) = match count.strip_suffix('+') {
        Some(count) => (count, true),
        None => (count, false),
    };
    let n_rows = parse_decimal(count)?;
    let (body, n_legends) = match rest.strip_suffix('}') {
        Some(body) => (body, 0),
        None => {
            let (body, k) = rest.rsplit_once("} __dict:")?;
            let k = parse_decimal(k)?;
            (k > 0).then_some((body, k))?
        }
    };
    if body.is_empty() {
        return (n_legends == 0 && !marked).then_some((Vec::new(), n_rows, 0));
    }
    let cols = body
        .split(',')
        .map(|decl| {
            let (name, tag) = decl.rsplit_once(':')?;
            let kind = match tag.strip_suffix('?').unwrap_or(tag) {
                "int" => Kind::Int,
                "float" => Kind::Float,
                "bool" => Kind::Bool,
                "string" => Kind::Str,
                "json" => Kind::Json,
                "null" => Kind::Null,
                "table" => Kind::Table,
                _ => return None,
            };
            let path: Vec<String> = name.split('.').map(str::to_string).collect();
            (path.len() <= MAX_PATH_SEGMENTS).then_some(Column {
                name: name.to_string(),
                path_chars: path.iter().map(|s| s.chars().count()).sum(),
                path,
                kind,
                legend: None,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let mut names = HashSet::with_capacity(cols.len());
    if !cols.iter().all(|c| names.insert(c.name.as_str())) {
        return None; // a repeated column name
    }
    // `+` marks exactly the headers that declare a `table` column.
    if marked != cols.iter().any(|c| c.kind == Kind::Table) {
        return None;
    }
    Some((cols, n_rows, n_legends))
}

/// `@name=["v0","v1",...]`, split at the first `=`: `name` must be a
/// column in `open` (string columns without a legend yet) and the rest a
/// JSON array of strings. A column whose name holds `=` has no legend.
fn parse_legend(open: &HashMap<String, usize>, line: &str) -> Option<(usize, Vec<String>)> {
    if line.contains('\r') {
        return None; // JSON would take a trailing CR as whitespace
    }
    let (name, payload) = line.strip_prefix('@')?.split_once('=')?;
    let &i = open.get(name)?;
    let Some(Value::Array(items)) = strict_json(payload)? else {
        return None;
    };
    let strings = items
        .into_iter()
        .map(|v| match v {
            Value::String(s) => Some(s),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((i, strings))
}

/// One CSV cell from the start of `text`; returns it and the text after.
/// A bare cell runs to the next `,` or LF and may not hold `"` or CR; a
/// quoted cell keeps CR and LF verbatim and must be closed.
fn cell(text: &str) -> Option<(Cell, &str)> {
    if let Some(body) = text.strip_prefix('"') {
        let mut value = String::new();
        let mut rest = body;
        loop {
            let q = rest.find('"')?;
            value.push_str(&rest[..q]);
            rest = &rest[q + 1..];
            match rest.strip_prefix('"') {
                Some(after) => {
                    value.push('"');
                    rest = after;
                }
                None => {
                    return Some((
                        Cell {
                            quoted: true,
                            text: value,
                        },
                        rest,
                    ))
                }
            }
        }
    }
    // A CCR marker holds commas; it runs to its closing `>>`, on the same
    // line. (Only `decode_with_ccr` gets this far with one.)
    let end = if text.starts_with(CCR_PREFIX) {
        ccr_marker_end(text)?
    } else {
        text.find([',', '\n']).unwrap_or(text.len())
    };
    let raw = &text[..end];
    if raw.contains(['"', '\r']) {
        return None;
    }
    Some((
        Cell {
            quoted: false,
            text: raw.to_string(),
        },
        &text[end..],
    ))
}

/// Index just past the first `>>` in `text`, or `None` when an LF (or
/// the end) comes first. Scans only the marker itself, so a line of many
/// markers stays linear.
fn ccr_marker_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    loop {
        i += text[i..].find(['>', '\n'])?;
        if bytes[i] == b'\n' {
            return None;
        }
        if bytes.get(i + 1) == Some(&b'>') {
            return Some(i + 2);
        }
        i += 1;
    }
}

/// `index ["*" count] ("," index ["*" count])*`, expanded to one bucket
/// index per row; at most `budget` rows.
fn parse_runs(line: &str, budget: usize) -> Option<Vec<usize>> {
    let mut order = Vec::new();
    for run in line.split(',') {
        let (index, count) = match run.split_once('*') {
            Some((i, c)) => (parse_decimal(i)?, parse_decimal(c)?),
            None => (parse_decimal(run)?, 1),
        };
        if count == 0 || count > budget.saturating_sub(order.len()) {
            return None;
        }
        order.extend(std::iter::repeat_n(index, count));
    }
    Some(order)
}

/// `0` or a digit string without a leading zero.
fn parse_decimal(s: &str) -> Option<usize> {
    let canonical = s == "0" || (s.starts_with(|c: char| ('1'..='9').contains(&c)));
    (canonical && s.len() <= 18 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// The hash in a cell that is exactly `<<ccr:HASH,KIND,SIZE>>`.
fn ccr_hash(cell: &str) -> Option<&str> {
    let inner = cell.strip_prefix(CCR_PREFIX)?.strip_suffix(">>")?;
    let mut parts = inner.split(',');
    let hash = parts.next()?;
    let ok = !hash.is_empty()
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && parts.next().is_some()
        && parts.next().is_some()
        && parts.next().is_none();
    ok.then_some(hash)
}

/// A bare JSON number token (RFC 8259 grammar, at most
/// [`MAX_NUMBER_LEN`] bytes), kept lexically.
fn number(s: &str) -> Option<Value> {
    if s.len() > MAX_NUMBER_LEN || !is_json_number(s) {
        return None;
    }
    serde_json::from_str::<Number>(s).ok().map(Value::Number)
}

fn is_json_number(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = usize::from(b.first() == Some(&b'-'));
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            digits(&mut i);
        }
        _ => return false,
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

/// Parse `s` as strict JSON (RFC 8259: no `NaN`, no lone surrogates,
/// nesting at most [`MAX_JSON_DEPTH`]). `Some(None)` = not JSON;
/// `None` = JSON holding a number token longer than [`MAX_NUMBER_LEN`] as
/// serde_json writes it (`1e5` becomes `1e+5`; Python measures the same)
/// or a `$serde_json::private::` object key, which rejects the whole text.
fn strict_json(s: &str) -> Option<Option<Value>> {
    // Python reads such a key as a key, serde_json as a number or raw
    // value: the decoders could not agree, so the whole text is rejected.
    if super::unique_keys::has_serde_private_key(s) {
        return None;
    }
    let Ok(v) = serde_json::from_str::<Value>(s) else {
        return Some(None);
    };
    // Read from the text, not `v`: a repeated key's earlier value is gone
    // from `v`, but Python sees its number tokens too.
    numbers_fit(s).then_some(Some(v))
}

/// True when every number token in valid JSON `s`, including those of
/// members a repeated key overwrites, is at most [`MAX_NUMBER_LEN`] bytes
/// as serde_json holds it.
fn numbers_fit(s: &str) -> bool {
    let mut de = serde_json::Deserializer::from_str(s);
    de::DeserializeSeed::deserialize(NumbersFit, &mut de).is_ok()
}

/// With `arbitrary_precision`, serde_json hands each number to a visitor
/// as a one-entry map under this key, its value the number's text.
/// [`strict_json`] has already rejected text holding the key itself.
const SERDE_NUMBER_KEY: &str = "$serde_json::private::Number";

#[derive(Clone, Copy)]
struct NumbersFit;

impl<'de> de::DeserializeSeed<'de> for NumbersFit {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> de::Visitor<'de> for NumbersFit {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(NumbersFit)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key == SERDE_NUMBER_KEY {
                let number: String = map.next_value()?;
                if number.len() > MAX_NUMBER_LEN {
                    return Err(de::Error::custom("number token too long"));
                }
            } else {
                map.next_value_seed(NumbersFit)?;
            }
        }
        Ok(())
    }
}

/// Set `v` at `path`, creating parent objects. Writing over an existing
/// key, or through a value that is not an object, rejects the text.
fn assign(rec: &mut Map<String, Value>, path: &[String], v: Value) -> Option<()> {
    let (last, parents) = path.split_last()?;
    let mut cur = rec;
    for key in parents {
        cur = cur
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()?;
    }
    if cur.contains_key(last) {
        return None;
    }
    cur.insert(last.clone(), v);
    Some(())
}
