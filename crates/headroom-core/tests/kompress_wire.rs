use headroom_core::ccr::{ccr_hash, extract_ccr_hash};
use headroom_core::tokens::EstimatingTokenCounter;
use headroom_core::transforms::kompress_wire::{decode_reply, KompressRequest, MAX_REPLY_BYTES};
use headroom_store::ccr::CompressionStore;
use serde_json::{json, Value};
use std::borrow::Cow;

fn reply(text: &str) -> Option<(u16, Vec<u8>)> {
    Some((
        200,
        serde_json::to_vec(&json!({"compressed": text})).unwrap(),
    ))
}

#[test]
fn explicit_exchange_and_local_ccr_only() {
    let original = "summary from local tool\n".repeat(120);
    let store = CompressionStore::open_memory().unwrap();
    let request = KompressRequest {
        content: &original,
        target_ratio: Some(0.5),
    };
    let out = request.compress_with(
        None,
        |path, body| {
            assert_eq!(path, "/compress");
            assert_eq!(serde_json::from_slice::<Value>(body).unwrap(), json!({"content":original,"target_ratio":0.5}));
            Some((200, br#"{"compressed":"summary local","compressed_tokens":2,"original_tokens":99999,"cache_key":"bad","model_used":"mock"}"#.to_vec()))
        },
        |text| EstimatingTokenCounter::new().count_text(text),
        |key, source, compressed| {
            store.store_original_with_hash(key, source, Some(compressed), None).ok()?;
            Some(store.retrieve(key)?.original_content)
        },
    );
    assert!(out.starts_with("summary local\n[480 words compressed to 2 (from 121 source lines)."));
    let key = extract_ccr_hash(&out).unwrap();
    assert_eq!(key, ccr_hash(&original));
    assert_eq!(store.retrieve(&key).unwrap().original_content, original);
}

#[test]
fn pre_protection_bytes_stay_local() {
    let original = "public <private>local only</private>\n".repeat(90);
    let protected = "public {{HEADROOM_TAG_0}}\n".repeat(90);
    let request = KompressRequest {
        content: &protected,
        target_ratio: None,
    };
    let marked = request.compress_with(
        Some(&original),
        |_, bytes| {
            let sent: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(sent, json!({"content":protected,"target_ratio":null}));
            reply("public")
        },
        str::len,
        |key, source, _| {
            assert_eq!(key, ccr_hash(&original));
            assert_eq!(source, original);
            Some(source.to_owned())
        },
    );
    assert_eq!(extract_ccr_hash(&marked), Some(ccr_hash(&original)));
}

#[test]
fn absent_or_ambiguous_fields_fail_closed_for_compression() {
    for raw in [
        r#"{}"#,
        r#"{"compressed":false}"#,
        r#"{"compressed":"a","compressed":"b"}"#,
        r#"{"compressed":"x","model_used":{}}"#,
        r#"{"compressed":"x","compressed_tokens":null}"#,
        r#"{"compressed":"x","original_tokens":"bad"}"#,
        r#"{"compressed":"x","compression_ratio":"NaN"}"#,
        r#"{"compressed":"x","compression_ratio":null}"#,
        r#"{"compressed":"x"} extra"#,
    ] {
        assert_eq!(decode_reply(200, raw.as_bytes()), None, "{raw}");
    }
    assert_eq!(decode_reply(200, &[0xff]), None);
    assert_eq!(decode_reply(200, &vec![b' '; MAX_REPLY_BYTES + 1]), None);
    assert_eq!(decode_reply(300, br#"{"compressed":"x"}"#), None);
    assert_eq!(
        decode_reply(
            201,
            br#"{"compressed":"x","original_tokens":"101","compression_ratio":"0.5"}"#
        )
        .as_deref(),
        Some("x")
    );
}

#[test]
fn short_invalid_and_marked_sources_do_not_reach_the_exchange() {
    for (source, target_ratio) in [
        ("word ".repeat(63), None),
        ("word ".repeat(65), Some(f64::NAN)),
        ("word ".repeat(64), Some(1.1)),
        ("word ".repeat(64) + "<<ccr:0123456789ab>>", None),
    ] {
        let request = KompressRequest {
            content: &source,
            target_ratio,
        };
        let out = request.compress_with(
            None,
            |_, _| panic!("exchange"),
            str::len,
            |_, _, _| panic!("store"),
        );
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out, source);
    }
}

#[test]
fn failed_exchange_inflation_and_invalid_word_selection_do_not_write() {
    let original = "alpha beta ".repeat(100);
    let request = KompressRequest {
        content: &original,
        target_ratio: None,
    };
    for result in [
        None,
        Some((503, br#"{"compressed":"alpha"}"#.to_vec())),
        reply(""),
        reply("not from source"),
        reply("alpha <<ccr:0123456789ab>>"),
        reply(&original),
        reply(&"alpha beta ".repeat(98)),
    ] {
        assert_eq!(
            request.compress_with(None, |_, _| result, str::len, |_, _, _| panic!("store")),
            original
        );
    }
    assert_eq!(
        request.compress_with(
            None,
            |_, _| reply("alpha"),
            |_| 42,
            |_, _, _| panic!("no token savings")
        ),
        original
    );
}

#[test]
fn stale_or_unavailable_storage_cannot_publish_markers() {
    let original = "alpha beta ".repeat(100);
    for recovered in [None, Some("different".to_owned())] {
        let request = KompressRequest {
            content: &original,
            target_ratio: None,
        };
        let out = request.compress_with(None, |_, _| reply("alpha"), str::len, |_, _, _| recovered);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out, original);
    }
}
