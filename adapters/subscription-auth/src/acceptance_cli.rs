//! Offline by default. Never register, import a token, read a prompt from
//! stdin, infer consent from environment variables, or expose provider text.
use super::*;
use headroom_subscription_auth::acceptance::{Failure, Probe, PROMPT};
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

const NOT_LIVE: &str =
    "Local preflight passed. No sign-in or inference; entitlement is UNVERIFIED.";
const NO_APPROVAL: &str = "Live acceptance not approved. No sign-in or inference.";
const BAD_MODEL: &str = "Choose one explicitly approved text model, not a key, URL or placeholder.";
const BAD_LOGIN: &str =
    "Sign-in not verified. If access was granted, review the app in provider settings.";

fn approved_tty(provider: &str, model: &str, account: &str) -> Result<File> {
    let mut tty = File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| TERMINAL)?;
    if !tty.is_terminal() {
        return Err(TERMINAL);
    }
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let phrase = format!("APPROVE {}", &nonce[..8]);
    let start = Instant::now();
    writeln!(tty, "{provider}: {account}, model {model}.\nConfirm the app, its minimal permissions and your entitlement are approved.\nOne prompt may consume credits; this is not a price cap.\nPrompt: {PROMPT}\nTo sign in and send once, type {phrase} within two minutes.")
        .map_err(|_| TERMINAL)?;
    let mut reply = String::new();
    BufReader::new((&mut tty).take(64))
        .read_line(&mut reply)
        .map_err(|_| NO_APPROVAL)?;
    if start.elapsed() >= Duration::from_secs(120)
        || reply.strip_suffix('\n').map(|s| s.trim_end_matches('\r')) != Some(phrase.as_str())
    {
        return Err(NO_APPROVAL);
    }
    Ok(tty)
}

fn failed(error: Failure) -> &'static str {
    match error {
        Failure::Cancelled => "Check cancelled. Review plan usage before retrying.",
        Failure::NotCompleted => {
            "No verified completion. Check model access and usage before retrying."
        }
        Failure::UnexpectedReply => "Unexpected canary reply. Check plan usage before retrying.",
        Failure::RevocationUnconfirmed => {
            "Acceptance failed: revocation unconfirmed. Disconnect the app in ChatGPT Settings."
        }
    }
}

pub(super) async fn run(args: &[String]) -> Result<()> {
    let [provider, command, tail @ ..] = args else {
        return Err(super::super::HELP);
    };
    if command != "acceptance"
        || args
            .iter()
            .any(|v| v.is_empty() || v.chars().any(char::is_control))
    {
        return Err(super::super::HELP);
    }
    let (live, fields) = match tail {
        [a, b, rest @ ..] if a == "--approved-app" && b == "--allow-inference" => (true, rest),
        _ => (false, tail),
    };
    if fields.iter().any(|s| s.starts_with('-')) {
        return Err(super::super::HELP);
    }
    let cleanup = match (provider.as_str(), fields) {
        ("chatgpt", [path, model]) => {
            let probe = Probe::new(model).map_err(|_| BAD_MODEL)?;
            let file = Profile::open(Path::new(path))?;
            let host = file.host(false)?;
            let saved: Saved = file.load()?;
            if saved.host != host {
                return Err(PROFILE);
            }
            let label = saved.registration.label();
            let listener = TcpListener::bind("127.0.0.1:0")
                .map_err(|_| "Local callback listener unavailable.")?;
            let login = chatgpt::Login::start(&listener, &host, Some(saved.registration))
                .map_err(|_| PROFILE)?;
            if !live {
                return Err(NOT_LIVE);
            }
            let mut tty = approved_tty(provider, model, &label)?;
            writeln!(
                tty,
                "Using your ChatGPT plan. Manage usage: https://chatgpt.com/settings/usage"
            )
            .map_err(|_| TERMINAL)?;
            let stop = shutdown()?;
            tokio::pin!(stop);
            let session = tokio::select! {
                biased;
                _ = &mut stop => return Err(BAD_LOGIN),
                result = login.continue_in_browser(listener, |url| {
                    writeln!(tty, "Continue in this computer's browser: {url}")
                        .map_err(|_| Error::InvalidConfiguration)
                }) => result.map_err(|_| BAD_LOGIN)?,
            };
            probe.chatgpt(session, stop).await.map_err(failed)?;
            "revocation_confirmed"
        }
        #[cfg(feature = "copilot-sdk")]
        ("copilot", [app, package, model]) => {
            use headroom_subscription_auth::copilot::{Login, Runtime};
            let probe = Probe::new(model).map_err(|_| BAD_MODEL)?;
            Probe::validate_app(app)
                .map_err(|_| "Use your approved GitHub App's public client ID.")?;
            let runtime = Runtime::verify(Path::new(package))
                .map_err(|_| "Unsupported or invalid Copilot runtime package.")?;
            if !live {
                return Err(NOT_LIVE);
            }
            let mut tty = approved_tty(provider, model, "operator-provided GitHub App")?;
            let stop = shutdown()?;
            writeln!(tty, "GitHub access is only dropped locally. Revoke the app in GitHub Settings if needed.")
                .map_err(|_| TERMINAL)?;
            tokio::pin!(stop);
            let session = tokio::select! {
                biased;
                _ = &mut stop => return Err(BAD_LOGIN),
                result = async {
                    let login = Login::start(app).await.map_err(|_| BAD_LOGIN)?;
                    let (url, code) = login.verification();
                    writeln!(tty, "Review the GitHub App at {url} and enter {code} only there.").map_err(|_| TERMINAL)?;
                    login.finish().await.map_err(|_| BAD_LOGIN)
                } => result?,
            };
            probe
                .copilot(session, runtime, stop)
                .await
                .map_err(failed)?;
            "local_only"
        }
        #[cfg(not(feature = "copilot-sdk"))]
        ("copilot", _) => return Err("Build the acceptance binary with --features copilot-sdk."),
        _ => return Err(super::super::HELP),
    };
    let receipt = json!({"provider":provider, "one_canary":"passed", "cleanup":cleanup});
    writeln!(io::stdout().lock(), "{receipt}").map_err(|_| "Cannot write acceptance receipt.")
}
