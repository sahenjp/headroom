//! Explicit one-shot commands. The proxy never imports or starts this program.
#![forbid(unsafe_code)]

const HELP: &str = "\
Usage: headroom-subscription-auth chatgpt register PROFILE
       headroom-subscription-auth chatgpt models PROFILE
       headroom-subscription-auth chatgpt --allow-inference PROFILE MODEL
       headroom-subscription-auth copilot verify-runtime RUNTIME_TGZ
       headroom-subscription-auth copilot --allow-inference APP_CLIENT_ID RUNTIME_TGZ MODEL

Unix only. Use a private terminal and an absolute profile path in a 0700 directory.
Only registration metadata is saved. The Copilot command requires --features copilot-sdk.
Inference sends UTF-8 stdin (1 MiB max) to the selected provider and can consume
your subscription or credits. Headroom does not retry inference.";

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
