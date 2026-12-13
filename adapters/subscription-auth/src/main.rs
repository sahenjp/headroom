//! Explicit one-shot and bounded, local upstream commands. The proxy never imports or starts this program.
#![forbid(unsafe_code)]

const HELP: &str = "\
Usage: headroom-subscription-auth chatgpt register PROFILE
       headroom-subscription-auth chatgpt models PROFILE
       headroom-subscription-auth chatgpt acceptance [--approved-app --allow-inference] PROFILE MODEL
       headroom-subscription-auth copilot acceptance [--approved-app --allow-inference] APP_CLIENT_ID RUNTIME_TGZ MODEL
       headroom-subscription-auth chatgpt --allow-inference PROFILE MODEL
       headroom-subscription-auth chatgpt proxy --allow-inference PROFILE MODEL ATTEMPTS
       headroom-subscription-auth chatgpt proxy --live-sse --allow-inference PROFILE MODEL ATTEMPTS
       headroom-subscription-auth copilot verify-runtime RUNTIME_TGZ
       headroom-subscription-auth copilot --allow-inference APP_CLIENT_ID RUNTIME_TGZ MODEL
       headroom-subscription-auth copilot proxy --allow-inference APP_CLIENT_ID RUNTIME_TGZ MODEL ATTEMPTS
       headroom-subscription-auth copilot proxy --chat-sse --allow-inference APP_CLIENT_ID RUNTIME_TGZ MODEL ATTEMPTS

Unix only. Use a private terminal and an absolute profile path in a 0700 directory.
Only registration metadata is saved. The Copilot command requires --features copilot-sdk.
Acceptance defaults to offline preflight (nonzero); a live check also needs private terminal consent.
Inference sends a fixed canary, UTF-8 stdin or local proxy requests (1 MiB max) and can consume
your subscription or credits. Proxy accepts 1 to 16 attempts over 15 minutes;
each needs its own ticket from the private terminal. Never share these tickets.
Live SSE is opt-in. Require response.completed for ChatGPT, stop and [DONE] for Copilot.
Headroom does not retry inference.";

#[cfg(unix)]
mod cli;

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|s| s.into_string().unwrap_or_default())
        .collect();
    if args == ["--help"] || args == ["-h"] {
        println!("{HELP}");
        return std::process::ExitCode::SUCCESS;
    }
    #[cfg(unix)]
    match cli::run(&args).await {
        Ok(()) => return std::process::ExitCode::SUCCESS,
        Err(message) => eprintln!("{message}"),
    }
    #[cfg(not(unix))]
    eprintln!("{HELP}");
    std::process::ExitCode::FAILURE
}
