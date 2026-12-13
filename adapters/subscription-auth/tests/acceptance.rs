//! Production executable, offline paths only. No sign-in or real runtime.
#![cfg(unix)]
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

use serde_json::json;

fn refused(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_headroom-subscription-auth"))
        .env_clear()
        .env("OPENAI_API_KEY", "private-ambient")
        .env("GH_TOKEN", "private-ambient")
        .env("HEADROOM_ALLOW_INFERENCE", "1")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let err = String::from_utf8(output.stderr).unwrap();
    for forbidden in [
        "private-ambient",
        "private-argument",
        "fixture.json",
        "oaiapp_fixture",
        "/continue/",
        "hr-local-",
        "APPROVE ",
    ] {
        assert!(!err.contains(forbidden));
    }
    err
}

fn save(path: &Path, value: serde_json::Value) {
    fs::write(path, value.to_string()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn acceptance_local_profile_check_cannot_pass_as_live_entitlement() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let host = "urn:uuid:8f31bba3-7bb6-431d-948a-daa2356d9a17";
    let host_file = root.path().join(".headroom-host-id");
    let file = root.path().join("fixture.json");
    let path = file.to_str().unwrap();
    let offline = ["chatgpt", "acceptance", path, "fixture"];
    assert!(refused(&offline).contains("private profile"));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    save(&host_file, json!(host));
    save(
        &file,
        json!({"host":host,"registration":{"client":"oaiapp_fixture","subject_binding":"a".repeat(43)}}),
    );
    let before = fs::read(&file).unwrap();
    let err = refused(&offline);
    assert!(err.contains("Local preflight passed.") && err.contains("UNVERIFIED"));
    for flag in ["--allow-inference", "--approved-app", "--register"] {
        assert!(refused(&["chatgpt", "acceptance", flag, path, "fixture"]).contains("Usage:"));
    }
    for model in [
        "MODEL_SLUG",
        "auto",
        "sk-private-argument",
        "https://private-argument",
    ] {
        assert!(refused(&["chatgpt", "acceptance", path, model]).contains("approved text model"));
    }
    assert_eq!(fs::read(&file).unwrap(), before);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    save(
        &host_file,
        json!("urn:uuid:8f31bba3-7bb6-431d-948a-daa2356d9a18"),
    );
    assert!(refused(&offline).contains("private profile"));
    save(&host_file, json!(host));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(refused(&offline).contains("private profile"));
}

#[test]
fn acceptance_requires_existing_config_and_explicit_separate_review() {
    let args = [
        "copilot",
        "acceptance",
        "unit-test-app",
        "/private-argument",
        "fixture",
    ];
    #[cfg(not(feature = "copilot-sdk"))]
    assert!(refused(&args).contains("--features copilot-sdk"));
    #[cfg(feature = "copilot-sdk")]
    {
        assert!(refused(&args).contains("invalid Copilot runtime"));
        for app in [
            "APP_CLIENT_ID",
            "ghu_private-argument",
            "ghp_private-argument",
            "github_pat_private-argument",
        ] {
            assert!(
                refused(&["copilot", "acceptance", app, "/private-argument", "fixture"])
                    .contains("public client ID")
            );
        }
        assert!(refused(&[
            "copilot",
            "acceptance",
            "--allow-inference",
            "unit-test-app",
            "/private-argument",
            "fixture"
        ])
        .contains("Usage:"));
        assert!(refused(&[
            "copilot",
            "acceptance",
            "--approved-app",
            "--allow-inference",
            "unit-test-app",
            "/private-argument",
            "fixture"
        ])
        .contains("invalid Copilot runtime"));
    }
    for args in [
        &["chatgpt", "acceptance"][..],
        &[
            "chatgpt",
            "acceptance",
            "--approved-app",
            "--allow-inference",
            "/private-argument",
            "fixture",
            "private-argument",
        ],
        &[
            "chatgpt",
            "acceptance",
            "--allow-inference",
            "--approved-app",
            "/private-argument",
            "fixture",
        ],
    ] {
        assert!(refused(args).contains("Usage:"));
    }
}
