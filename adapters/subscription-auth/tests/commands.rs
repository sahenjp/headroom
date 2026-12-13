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
    assert!(String::from_utf8(help.stdout)
        .unwrap()
        .contains("--allow-inference"));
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
