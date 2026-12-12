//! Native v0.46 structural encoder. The existing strict decoder is the
//! final authority on whether a candidate is safe to return. No CCR
//! markers or interpretation of JSON-looking strings are attempted here.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;

use super::{csv_quote, infer_columns, lookup_path, needs_csv_quote, render_cell, verify, ColType};
use serde_json::{Map, Value};

type Row = Map<String, Value>;

/// Stable topological merge: each adjacent key must follow its predecessor
/// in every row. Among unrelated keys prefer the one first encountered.
/// A cycle cannot be represented by a single table without reordering keys.
fn columns(rows: &[&Row]) -> Option<Vec<String>> {
    let mut ids = HashMap::new();
    let mut keys = Vec::new();
    let mut edges: Vec<BTreeSet<usize>> = Vec::new();
    let mut pending = Vec::new();
    for row in rows {
        let mut previous: Option<usize> = None;
        for name in row.keys() {
            let id = *ids.entry(name).or_insert_with(|| {
                edges.push(BTreeSet::new());
                pending.push(0usize);
                keys.push(name);
                keys.len() - 1
            });
            if let Some(prev) = previous {
                if edges[prev].insert(id) {
                    pending[id] += 1;
                }
            }
            previous = Some(id);
        }
    }
    // Even a missing cell needs a comma or record terminator.
    if keys.len().checked_mul(rows.len())? > verify::MAX_TEXT_BYTES {
        return None;
    }
    let mut ready: BTreeSet<_> = (0..keys.len()).filter(|&i| pending[i] == 0).collect();
    let mut ordered = Vec::with_capacity(keys.len());
    while let Some(index) = ready.pop_first() {
        ordered.push(keys[index].clone());
        for &next in &edges[index] {
            pending[next] -= 1;
            if pending[next] == 0 {
                ready.insert(next);
            }
        }
    }
    (ordered.len() == keys.len()).then_some(ordered)
}

/// Upstream's defaults: fewer than 60% of keys occur in at least 80%
/// of rows. Prefer the most informative fully-present string category,
/// breaking ties alphabetically and excluding ID-like cardinality.
fn discriminator<'a>(rows: &[&'a Row]) -> Option<&'a str> {
    let mut frequencies = BTreeMap::new();
    for row in rows {
        for name in row.keys() {
            *frequencies.entry(name.as_str()).or_insert(0usize) += 1;
        }
    }
    let core = frequencies
        .values()
        .filter(|&&n| n * 5 >= rows.len() * 4)
        .count();
    if core * 5 >= frequencies.len() * 3 {
        return None;
    }
    let mut best = None;
    let mut score = 1;
    'field: for (name, n) in frequencies {
        if n != rows.len() {
            continue;
        }
        let mut categories = BTreeSet::new();
        for row in rows {
            let Some(value) = row.get(name).and_then(Value::as_str) else {
                continue 'field;
            };
            categories.insert(value);
            if categories.len() > 8 {
                continue 'field;
            }
        }
        let count = categories.len();
        if count > score && count * 10 <= rows.len() * 7 {
            best = Some(name);
            score = count;
        }
    }
    best
}

fn label(text: &str) -> String {
    if needs_csv_quote(text) {
        csv_quote(text)
    } else {
        text.to_owned()
    }
}

/// Sorted bucket keys give deterministic indices. Keep original order
/// within each group and run-length encode the interleaving separately.
fn buckets(rows: &[&Row], field: &str, depth: usize) -> Option<String> {
    let mut groups = BTreeMap::<&str, Vec<&Row>>::new();
    let mut labels = Vec::with_capacity(rows.len());
    for row in rows {
        let key = row.get(field)?.as_str()?;
        groups.entry(key).or_default().push(row);
        labels.push(key);
    }
    let mut output = format!("__buckets:{}\n__order:", label(field));
    let names: Vec<_> = groups.keys().copied().collect();
    for (i, run) in labels.chunk_by(|a, b| a == b).enumerate() {
        if i != 0 {
            output.push(',');
        }
        write!(output, "{}", names.binary_search(&run[0]).ok()?).ok()?;
        if run.len() > 1 {
            write!(output, "*{}", run.len()).ok()?;
        }
    }
    output.push('\n');
    for (key, members) in groups {
        writeln!(output, "__key:{}", label(key)).ok()?;
        // A bucket is one table, including for a singleton category.
        table(&mut output, &members, depth)?;
    }
    Some(output)
}

/// A table column can only hold nested renders, nulls and absent keys.
/// Mixed or conflicting shapes stay ordinary JSON for the entire column.
fn nested_column(rows: &[&Row], name: &str, depth: usize) -> Option<Vec<Option<String>>> {
    let mut renders = Vec::with_capacity(rows.len());
    let mut any = false;
    for row in rows {
        match row.get(name) {
            None | Some(Value::Null) => renders.push(None),
            Some(Value::Array(items)) if items.len() >= 2 => {
                let nested = encode(items, depth + 1)?;
                renders.push(Some(nested));
                any = true;
            }
            _ => return None,
        }
    }
    any.then_some(renders)
}

fn table(out: &mut String, rows: &[&Row], depth: usize) -> Option<()> {
    let mut fields = infer_columns(rows, columns(rows)?);
    let mut nested = BTreeMap::new();
    if depth < verify::MAX_TABLE_NESTING {
        for (index, field) in fields.iter_mut().enumerate() {
            if field.ty == ColType::Json && field.path.len() == 1 {
                if let Some(values) = nested_column(rows, &field.name, depth) {
                    field.ty = ColType::Table;
                    nested.insert(index, values);
                }
            }
        }
    }
    let mark = if nested.is_empty() { "" } else { "+" };
    write!(out, "[{}{mark}]{{", rows.len()).ok()?;
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write!(out, "{}:{}", field.name, field.ty).ok()?;
        if field.nullable {
            out.push('?');
        }
    }
    out.push_str("}\n");
    for (row_id, row) in rows.iter().enumerate() {
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if let Some(render) = nested.get(&i).and_then(|v| v[row_id].as_deref()) {
                out.push_str(&csv_quote(render));
            } else {
                out.push_str(&render_cell(lookup_path(row, &field.path), field));
            }
        }
        out.push('\n');
        if out.len() > verify::MAX_TEXT_BYTES {
            return None;
        }
    }
    Some(())
}

pub(super) fn encode(items: &[Value], depth: usize) -> Option<String> {
    let rows: Vec<_> = items.iter().map(Value::as_object).collect::<Option<_>>()?;
    if let Some(name) = discriminator(&rows) {
        // Conflicting key order in a nested array means retain it as JSON.
        if depth > 0 {
            columns(&rows)?;
        }
        return buckets(&rows, name, depth);
    }
    let mut out = String::new();
    table(&mut out, &rows, depth)?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{encode_compacted, factor_values, is_compacted, parse_header};
    use serde_json::json;

    fn checked(input: Value) -> String {
        let rows = input.as_array().unwrap();
        let wire = encode_compacted(rows).expect("reversible rows");
        assert!(is_compacted(&wire));
        assert!(verify::decodes_to(&wire, rows));
        wire
    }

    #[test]
    fn nullable_table_distinguishes_missing_null_and_typed_cells() {
        let wire = checked(json!([
            {"id": 1, "rec": [{"v": true}, {"v": 1}, {"v": 1.0}]},
            {"id": 2, "rec": null},
            {"id": 3}
        ]));
        assert_eq!(
            wire,
            "[3+]{id:int,rec:table?}\n1,\"[3]{v:json}\ntrue\n1\n1.0\n\"\n2,null\n3,\n"
        );
        let (fields, count, _) = parse_header(wire.lines().next().unwrap()).unwrap();
        assert_eq!(count, 3);
        assert_eq!(fields[1].ty, ColType::Table);
        assert!(fields[1].nullable);
    }

    #[test]
    fn bucket_members_stay_ordered_including_singleton_and_multiline_content() {
        let rows = json!([
            {"kind":"z","value":0},
            {"kind":"a","note":"first\n__key:literal\nlast"},
            {"kind":"z","value":2},
            {"kind":"z","value":3},
            {"kind":"rare","extra":false}
        ]);
        let wire = checked(rows.clone());
        assert_eq!(
            wire,
            concat!(
                "__buckets:kind\n__order:2,0,2*2,1\n",
                "__key:a\n[1]{kind:string,note:string}\na,\"first\n__key:literal\nlast\"\n",
                "__key:rare\n[1]{kind:string,extra:bool}\nrare,false\n",
                "__key:z\n[3]{kind:string,value:int}\nz,0\nz,2\nz,3\n"
            )
        );
        assert_eq!(factor_values(&wire), wire);
        let nested = checked(json!([{"r":rows}, {"r":rows}]));
        assert!(nested.starts_with("[2+]{r:table}\n\"__buckets:kind\n__order:2,0,2*2,1\n"));
    }

    #[test]
    fn sparse_key_order_is_merged_and_conflicting_nested_rows_stay_json() {
        let wire = checked(json!([
            {"first":1,"last":true},
            {"first":2,"meta":{"x":"y"},"last":false}
        ]));
        assert_eq!(
            wire,
            "[2]{first:int,meta.x:string?,last:bool}\n1,,true\n2,y,false\n"
        );
        for other in [
            json!([{"b":1,"a":2},{"a":1,"b":2}]),
            json!([{"id":1}]),
            json!("[2]{id:int}\n1\n2\n"),
            json!([1, 2]),
        ] {
            let mixed = checked(json!([{"r":[{"id":1},{"id":2}]},{"r":other}]));
            assert!(mixed.starts_with("[2]{r:json}\n"));
        }
    }

    #[test]
    fn deep_tables_stop_before_the_decoder_limit() {
        let mut rows = json!([{"leaf":1},{"leaf":2}]);
        for _ in 0..=verify::MAX_TABLE_NESTING {
            rows = json!([{"child":rows},{"child":rows}]);
        }
        let wire = checked(rows);
        assert!(wire.starts_with("[2+]{child:table}"));
        assert!(wire.contains("[2]{child:json}"));
    }

    #[test]
    fn dictionary_encodes_only_strings_next_to_nested_tables() {
        let rows: Vec<_> = (0..12)
            .map(|i| {
                json!({
                    "path": "src/a/very/long/path/to/the/file.rs",
                    "rows": [{"id": i}, {"id": i + 1}]
                })
            })
            .collect();
        let original = encode_compacted(&rows).unwrap();
        for text in [original.clone(), serde_json::to_string(&original).unwrap()] {
            let dict = factor_values(&text);
            assert!(dict.len() < text.len());
            assert!(dict.contains("[12+]{path:string,rows:table} __dict:1"));
            assert!(!dict.contains("@rows="));
            assert!(verify::decodes_to(&dict, &rows));
            assert_eq!(factor_values(&dict), dict);
        }
    }

    #[test]
    fn refuses_ambiguous_wire_or_top_level_singleton() {
        assert!(encode_compacted(&[json!({"x":1})]).is_none());
        let marked = json!([{"r":[{"x":"<<ccr:abc>>"},{"x":"ok"}]}, {"r":null}]);
        assert!(encode_compacted(marked.as_array().unwrap()).is_none());
        assert!(!is_compacted("[+]{r:table}\n"));
        assert!(!is_compacted("[1++]{r:table}\n"));
    }
}
