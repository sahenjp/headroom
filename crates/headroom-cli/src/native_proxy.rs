//! Explicit fixed-origin mode; ordinary provider routing remains separate.
use clap::Parser;
use headroom_proxy::server::fixed_origin::{FixedOrigin, Interceptor};
use std::{net::SocketAddr, time::Duration};

#[derive(Parser)]
#[command(
    name = "headroom-proxy",
    version,
    about = "Loopback reverse proxy for one trusted HTTP(S) origin"
)]
pub struct Options {
    /// Select the stable rollout policy. Other channels fail before the listener binds.
    #[arg(long, env = "HEADROOM_ROLLOUT_CHANNEL", default_value = "stable",
        value_parser = StableRollout::parse, hide_env_values = true)]
    rollout_channel: StableRollout,
    /// Bind a loopback IPv4 or IPv6 socket.
    #[arg(long, env = "HEADROOM_PROXY_LISTEN", default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// Additionally require a loopback peer for metrics (the listener is always local).
    #[arg(long, env = "HEADROOM_PROXY_METRICS_REQUIRE_LOOPBACK", default_value_t = false, action = clap::ArgAction::Set)]
    metrics_require_loopback: bool,
    /// Observe Responses SSE metadata; false passes stream bytes through unobserved.
    #[arg(long, env = "HEADROOM_PROXY_ENABLE_RESPONSES_STREAMING", default_value_t = true, action = clap::ArgAction::Set)]
    enable_responses_streaming: bool,
    /// Force off supported rollout features. Supported here: openai_responses_streaming.
    #[arg(long, env = "HEADROOM_DISABLE_FEATURES", default_value = "")]
    disable_features: String,
    /// Collect local aggregate estimates and serve stats endpoints. Off by default.
    #[arg(long, env = "HEADROOM_PROXY_STATS", default_value_t = false, action = clap::ArgAction::Set)]
    stats: bool,
    /// Optional dedicated v1 ledger path. Do not share it with another process.
    #[arg(long, env = "HEADROOM_PROXY_STATS_PATH", hide_env_values = true)]
    stats_path: Option<std::path::PathBuf>,
    /// Enable explicit Conversations routes and sanitized route events.
    #[arg(long, env = "HEADROOM_PROXY_ENABLE_CONVERSATIONS_PASSTHROUGH", default_value_t = true, action = clap::ArgAction::Set)]
    enable_conversations_passthrough: bool,
    /// Fixed-profile event verbosity; requests and account data are not logged.
    #[arg(long, default_value = "info")]
    log_level: String,
    /// Single pinned upstream, HTTPS or loopback HTTP. No credentials or query string.
    #[arg(long, env = "HEADROOM_PROXY_UPSTREAM", hide_env_values = true)]
    upstream: String,
    /// Request deadline, e.g. 250ms, 30s or 2m.
    #[arg(long, default_value = "600s", value_parser = duration)]
    upstream_timeout: Duration,
    /// Connect deadline.
    #[arg(long, default_value = "10s", value_parser = duration)]
    upstream_connect_timeout: Duration,
    /// Maximum HTTP body and WebSocket frame size. Hard ceiling: 128 MiB.
    #[arg(long, default_value = "100MB", value_parser = body_limit)]
    max_body_bytes: usize,
    /// Intercept LLM JSON POSTs. Off mode still handles admission and cache metadata.
    #[arg(long, env = "HEADROOM_PROXY_COMPRESSION", default_value_t = false)]
    compression: bool,
    /// Off handles metadata. tables-046 adds local, reversible flat tool tables only.
    #[arg(
        long,
        env = "HEADROOM_PROXY_COMPRESSION_MODE",
        value_enum,
        default_value = "off"
    )]
    compression_mode: CompressionMode,
    /// Optional tighter interceptor limit. Oversize selected bodies get HTTP 413.
    #[arg(long, value_parser = body_limit)]
    compression_max_body_bytes: Option<usize>,
    /// Merge beta tokens only for explicitly named, credential-scoped sessions.
    #[arg(
        long,
        env = "HEADROOM_PROXY_BETA_HEADER_STICKY",
        value_enum,
        default_value = "enabled"
    )]
    beta_header_sticky: Sticky,
    /// Maximum graceful shutdown drain time.
    #[arg(long, default_value = "30s", value_parser = duration)]
    graceful_shutdown_timeout: Duration,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CompressionMode {
    Off,
    #[value(name = "tables-046")]
    Tables046,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Sticky {
    Enabled,
    Disabled,
}

fn duration(text: &str) -> Result<Duration, String> {
    let value = humantime::parse_duration(text).map_err(|_| "invalid duration")?;
    if value.is_zero() || value > Duration::from_secs(86400) {
        return Err("duration must be positive and at most 24h".into());
    }
    Ok(value)
}

fn body_limit(text: &str) -> Result<usize, String> {
    let bytes = text
        .parse::<bytesize::ByteSize>()
        .map_err(|_| "invalid body limit")?
        .as_u64();
    if bytes == 0 || bytes > 128 * 1024 * 1024 {
        return Err("body limit must be positive and at most 128 MiB".into());
    }
    Ok(bytes as usize)
}

/// A validated capability for this fixed-origin listener's sole policy.
/// Match v0.46.0 (af9f752) RolloutChannel::from_str for stable values.
/// Never silently downgrade a requested preview or activate a provider.
#[derive(Clone, Copy, Debug)]
struct StableRollout;

impl StableRollout {
    fn parse(raw: &str) -> Result<Self, &'static str> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "stable" | "prod" | "production" => Ok(Self),
            _ => Err("this listener supports only the stable rollout channel"),
        }
    }

    fn responses_enabled(self, flag: bool, disabled: &str) -> anyhow::Result<bool> {
        let mut enabled = flag;
        for name in disabled.split([',', ';']) {
            match name.trim().to_ascii_lowercase().replace('-', "_").as_str() {
                "" => {}
                "openai_responses_streaming" => enabled = false,
                _ => anyhow::bail!("unrecognized or unsupported rollout feature for this profile"),
            }
        }
        Ok(enabled)
    }
}

impl Options {
    fn interceptor(&self) -> Option<Interceptor> {
        self.compression.then_some(match self.compression_mode {
            CompressionMode::Off | CompressionMode::Tables046 => Interceptor::Off {
                max_body_bytes: self.compression_max_body_bytes,
                beta_header_sticky: matches!(self.beta_header_sticky, Sticky::Enabled),
            },
        })
    }

    pub async fn run(self) -> anyhow::Result<()> {
        let interceptor = self.interceptor();
        let settings = FixedOrigin {
            listen: self.listen,
            stats: self.stats,
            stats_path: self.stats_path,
            enable_conversations_passthrough: self.enable_conversations_passthrough,
            log_level: self.log_level,
            metrics_require_loopback: self.metrics_require_loopback,
            enable_responses_streaming: self
                .rollout_channel
                .responses_enabled(self.enable_responses_streaming, &self.disable_features)?,
            upstream: self.upstream,
            max_body_bytes: self.max_body_bytes,
            timeout: self.upstream_timeout,
            connect_timeout: self.upstream_connect_timeout,
            shutdown_timeout: self.graceful_shutdown_timeout,
        };
        if matches!(self.compression_mode, CompressionMode::Tables046) {
            let interceptor =
                interceptor.ok_or_else(|| anyhow::anyhow!("tables-046 requires --compression"))?;
            settings
                .run_with_local_tables(shutdown(), self.enable_responses_streaming, interceptor)
                .await?;
        } else {
            settings
                .run_with_interceptor(shutdown(), self.enable_responses_streaming, interceptor)
                .await?;
        }
        Ok(())
    }
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _=term.recv()=>return,
            _=tokio::signal::ctrl_c()=>return,
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_stable_policy_can_resolve_the_responses_gate() {
        for value in [
            "",
            " ",
            "stable",
            " Stable ",
            "PROD",
            "production",
            "PrOdUcTiOn",
        ] {
            let policy = StableRollout::parse(value).unwrap();
            assert!(policy.responses_enabled(true, "").unwrap());
            assert!(!policy.responses_enabled(false, "").unwrap());
            assert!(!policy
                .responses_enabled(true, " ;OPENAI-Responses-Streaming, ")
                .unwrap());
            assert!(policy.responses_enabled(true, "unknown").is_err());
        }
        for value in [
            "beta",
            "preview",
            "canary",
            "nightly",
            "dev",
            "development",
            "stabel",
            "stable,canary",
        ] {
            assert!(StableRollout::parse(value).is_err(), "{value}");
        }
    }

    #[test]
    fn metadata_only_requires_the_master_switch_and_rejects_live_zone() {
        let parse = |extra: &[&str]| {
            Options::try_parse_from(
                ["headroom-proxy", "--upstream", "http://127.0.0.1:8888"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let enabled = parse(&[
            "--compression",
            "--compression-mode",
            "off",
            "--compression-max-body-bytes",
            "1KiB",
            "--beta-header-sticky",
            "disabled",
        ])
        .unwrap()
        .interceptor();
        assert!(matches!(
            enabled,
            Some(Interceptor::Off {
                max_body_bytes: Some(1024),
                beta_header_sticky: false
            })
        ));
        assert!(parse(&["--compression", "--compression-mode", "live_zone"]).is_err());
        let parsed = parse(&["--compression", "--compression-mode", "tables-046"]).unwrap();
        assert!(matches!(
            parsed.compression_mode,
            CompressionMode::Tables046
        ));
        assert!(parsed.interceptor().is_some());
        assert!(parse(&["--compression", "--compression-max-body-bytes", "0B"]).is_err());
    }

    #[test]
    fn sizes_and_deadlines_are_bounded_and_explicit() {
        assert_eq!(body_limit("100MB").unwrap(), 100_000_000);
        assert_eq!(body_limit("8 KiB").unwrap(), 8192);
        assert_eq!(duration("2m").unwrap(), Duration::from_secs(120));
        for value in ["0", "-1", "129MiB", "1GB", "18446744073709551615MB", "é"] {
            assert!(body_limit(value).is_err());
        }
        assert_eq!(duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(duration("1m 30s").unwrap(), Duration::from_secs(90));
        assert_eq!(duration("4sec").unwrap(), Duration::from_secs(4));
        assert_eq!(body_limit("1.5KB").unwrap(), 1500);
        for value in ["90", "0ms", "-1m", "25h", "∞"] {
            assert!(duration(value).is_err());
        }
    }
}
