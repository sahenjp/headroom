//! Run the packaged stdin command, not a duplicate selection implementation.
use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

fn call(args: &[&str], bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_headroom-text-046"))
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn six_pinned_release_captures_match_the_executable() {
    for fixture in [
        include_str!("fixtures/plain_prose_197195471bb9.json"),
        include_str!("fixtures/plain_prose_no_query_197195471bb9.json"),
        include_str!("fixtures/redundant_2eaa453c4719.json"),
        include_str!("fixtures/salient_heavy_57cb8ef778b5.json"),
        include_str!("fixtures/short_passthrough_d30100c6f67f.json"),
        include_str!("fixtures/unicode_d46b3fb761b1.json"),
    ] {
        let case: Value = serde_json::from_str(fixture).unwrap();
        let input = serde_json::to_vec(&case["input"]).unwrap();
        let out = call(&["--preview"], &input);
        assert!(out.status.success(), "{}", case["label"]);
        assert!(out.stderr.is_empty());
        let actual: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(actual, case["output"], "{}", case["label"]);
    }
}

#[test]
fn preview_is_explicit_and_invalid_requests_do_not_echo_input() {
    for arg in [
        &[][..],
        &["--not-supported"],
        &["--preview", "private-text"],
    ] {
        let out = call(arg, b"");
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-text"));
    }
    for bad in [
        br#"{"content":"private-text","content":"again"}"#.to_vec(),
        br#"{"content":"private-text","private-text":42}"#.to_vec(),
        br#"{"content":"private-text","target_ratio":1e400}"#.to_vec(),
        br#"{"content":"private-text","target_ratio":"0.5"}"#.to_vec(),
        br#"{"content":"private-text"}{}"#.to_vec(),
        br#"["private-text"]"#.to_vec(),
        br#"{"content":"private-text <<ccr:123456789abc>>"}"#.to_vec(),
        json!({"content":"private-text","context":"x".repeat(1025)})
            .to_string()
            .into_bytes(),
        json!({"content":"x".repeat(131073)})
            .to_string()
            .into_bytes(),
        vec![b' '; 1024 * 1024 + 1],
        vec![0xff],
    ] {
        let out = call(&["--preview"], &bad);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-text"));
    }
}

#[test]
fn absent_options_use_upstream_defaults_and_finite_ratios_are_clamped() {
    let text = (0..12)
        .map(|i| format!("Entry {i} records path item {i}.\n"))
        .collect::<String>();
    let run = |input: Value| {
        let out = call(&["--preview"], input.to_string().as_bytes());
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let explicit = |ratio: f64| run(json!({"content":text, "context":"", "target_ratio":ratio}));
    assert_eq!(run(json!({"content":text})), explicit(0.5));
    assert_eq!(explicit(-10.0), explicit(0.05));
    assert_eq!(explicit(4.0), explicit(1.0));
}

#[test]
fn stdio_reuses_a_single_process_without_carrying_state_between_frames() {
    let mut requests = Vec::new();
    let mut expected = Vec::new();
    for data in [
        include_str!("fixtures/plain_prose_197195471bb9.json"),
        include_str!("fixtures/unicode_d46b3fb761b1.json"),
        include_str!("fixtures/plain_prose_no_query_197195471bb9.json"),
    ] {
        let fixture: Value = serde_json::from_str(data).unwrap();
        serde_json::to_writer(&mut requests, &fixture["input"]).unwrap();
        requests.push(b'\n');
        expected.push(json!({"sequence":expected.len()+1,
                              "compressed":fixture["output"]["compressed"]}));
    }
    let result = call(&["--stdio"], &requests);
    assert!(result.status.success());
    assert!(result.stderr.is_empty());
    let replies: Vec<Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies, expected);
}

#[test]
fn stdio_closes_on_ambiguous_or_incomplete_input() {
    for data in [
        b"{\"content\":\"private-text\"}".to_vec(),
        b"{\"content\":\"a\",\"content\":\"private-text\"}\n".to_vec(),
        b"{\"content\":\"private-text\",\"sequence\":2}\n".to_vec(),
        b"invalid\n{\"content\":\"private-text\"}\n".to_vec(),
        vec![b' '; 1024 * 1024 + 1],
    ] {
        let result = call(&["--stdio"], &data);
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&result.stderr).contains("private-text"));
    }
}
