//! Active-release verdicts, not a snapshot of Rust's own classifications.
//! Regenerate from headroomlabs-ai/headroom@af9f752 using generate_detector_046.py.

use headroom_core::content::{
    detect_content, detect_content_type, detect_for_compression, scan_json_documents, ContentType,
};
use serde_json::{json, Value};

#[test]
fn pinned_detector_metadata_and_json_document_spans() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/detector_046.json")).unwrap();
    let cases = fixture.as_object().unwrap();
    assert_eq!(cases.len(), 105);
    assert_eq!(
        cases
            .keys()
            .filter(|key| key.starts_with("capture-"))
            .count(),
        21
    );
    for (name, case) in cases {
        let text = case["input"].as_str().unwrap();
        let expected = &case["expected"];
        let got = detect_content(text);
        assert_eq!(
            got.content_type.as_str(),
            expected["content_type"],
            "{name}"
        );
        assert_eq!(detect_content_type(text), got.content_type, "{name}");
        let confidence = expected["confidence"].as_f64().unwrap();
        assert!(
            (got.confidence - confidence).abs() < 1e-12,
            "{name}: {got:?} vs {confidence}"
        );
        assert_eq!(got.metadata, expected["metadata"], "{name}");
        let scan = scan_json_documents(text);
        assert!(scan.complete, "{name}");
        let docs: Vec<_> = scan
            .documents
            .iter()
            .map(|doc| {
                assert!(text.get(doc.range.clone()).is_some());
                json!([doc.range.start, doc.range.end, doc.carries_record_array])
            })
            .collect();
        assert_eq!(Value::Array(docs), case["documents"], "{name}");
    }
}

#[test]
fn a_prose_route_cannot_discard_embedded_or_truncated_records() {
    let records = r#"[{"key":"}"},{"key":"{\""}]"#;
    for raw in [
        format!("Other output before the document. {records} End of the document."),
        format!("非 JSON {{wrapper: {records}}} 終"),
        format!("Result: {{\"data\":{records}}}"),
        r#"{"foo": 1} {"bar": 2}"#.into(),
        r#"{"foo":"x","bar":"ERROR""#.into(),
        r#"[{"key":"incomplete"},"#.into(),
        r#"["abc", "xyz""#.into(),
        r#"[1,2,"#.into(),
        r#"[true, false,"#.into(),
        format!("{}{}", "[".repeat(140), records),
        format!("before {}{} after", "{".repeat(20_000), records),
        "Quick summary\n|name|value|\n|---|---|\n|alpha|2|".into(),
    ] {
        assert_eq!(detect_for_compression(&raw), None, "{raw}");
    }
    for text in [
        "[INFO] all good",
        "[12:45:05] report",
        "[2026-01-01] INFO complete",
    ] {
        assert_eq!(
            detect_for_compression(text),
            Some(ContentType::BuildOutput),
            "{text}"
        );
    }
    assert_eq!(
        detect_for_compression("No records here [just a note]."),
        Some(ContentType::PlainText)
    );
    assert_eq!(
        detect_for_compression(records),
        Some(ContentType::JsonArray)
    );
}

#[test]
fn uncertain_boundaries_decline_even_when_most_input_looks_like_prose() {
    let mut broken = "{".repeat(60);
    broken.push_str(&"x".repeat(8_192));
    broken.push_str(&"}".repeat(60));
    let text = format!("An invalid wrapper: {broken} followed by useful data: [{{}},{{}}].");
    assert!(!scan_json_documents(&text).complete);
    assert_eq!(detect_for_compression(&text), None);
    let deep = format!("{}0{}", "[".repeat(128), "]".repeat(128));
    assert!(!scan_json_documents(&deep).complete);
    assert_eq!(detect_for_compression(&deep), None);
}
