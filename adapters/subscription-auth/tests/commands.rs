//! CLI-level checks: only help, deliberately invalid invocations and untrusted
//! packages. Never initiate an OAuth flow or start a runtime in tests.
use std::process::Command;

fn command() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_headroom-subscription-auth"));
    cmd.env_clear()
        .env("GH_TOKEN", "fake-ambient")
        .env("OPENAI_API_KEY", "fake-ambient");
    cmd
}

#[test]
fn help_and_refusal_are_non_interactive_and_never_echo_arguments() {
    let help = command().arg("--help").output().unwrap();
    assert!(help.status.success());
    let usage = String::from_utf8(help.stdout).unwrap();
    assert!(usage.contains("chatgpt proxy --live-sse --allow-inference"));
    assert!(!usage.contains("copilot proxy --live-sse"));
    assert!(usage.contains("copilot proxy --chat-sse --allow-inference"));
    for args in [
        ["chatgpt", "ask", "do-not-echo"],
        ["copilot", "ask", "do-not-echo"],
        ["chatgpt", "--allow-inference", "do-not-echo"],
    ] {
        let output = command().args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.contains("Usage:"));
        assert!(!err.contains("do-not-echo") && !err.contains("fake-ambient"));
    }
}

#[cfg(all(unix, feature = "copilot-sdk"))]
#[test]
fn invalid_runtime_fails_before_sign_in() {
    let package = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(package.path(), b"untrusted").unwrap();
    let output = command()
        .args(["copilot", "verify-runtime"])
        .arg(package.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim(),
        "Unsupported or invalid Copilot runtime package."
    );
}

#[test]
fn proxy_requires_explicit_consent_and_a_small_nonzero_attempt_limit() {
    for args in [
        &["chatgpt", "proxy", "/never-open", "model", "1"][..],
        &[
            "chatgpt",
            "proxy",
            "--allow-inference",
            "/never-open",
            "model",
            "0",
        ],
        &[
            "chatgpt",
            "proxy",
            "--allow-inference",
            "/never-open",
            "model",
            "17",
        ],
        &[
            "chatgpt",
            "proxy",
            "--allow-inference",
            "/never-open",
            "sk-do-not-echo",
            "1",
        ],
        &[
            "chatgpt",
            "proxy",
            "--live-sse",
            "/never-open",
            "model",
            "1",
        ],
        &[
            "chatgpt",
            "proxy",
            "--live-sse",
            "--allow-inference",
            "/never-open",
            "model",
            "0",
        ],
        &[
            "copilot",
            "proxy",
            "--live-sse",
            "--allow-inference",
            "app",
            "/never-open",
            "model",
            "2",
        ],
        &[
            "copilot",
            "proxy",
            "--chat-sse",
            "app",
            "/never-open",
            "model",
            "2",
        ],
        &[
            "chatgpt",
            "proxy",
            "--chat-sse",
            "--allow-inference",
            "/never-open",
            "model",
            "2",
        ],
        &["copilot", "proxy", "app", "/never-open", "model", "2"],
        &[
            "copilot",
            "proxy",
            "--allow-inference",
            "app",
            "/never-open",
            "model",
            "999",
        ],
    ] {
        let output = command().args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.contains("Usage:") && err.contains("proxy --allow-inference"));
        for secret in ["never-open", "do-not-echo", "fake-ambient"] {
            assert!(!err.contains(secret));
        }
    }
}
