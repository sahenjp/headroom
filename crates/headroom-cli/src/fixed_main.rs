//! Standalone entry point for the fixed-origin profile.
use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    headroom_cli::native_proxy::Options::parse().run().await
}
