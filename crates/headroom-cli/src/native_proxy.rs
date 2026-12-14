//! Explicit fixed-origin mode; ordinary provider routing remains separate.
use clap::Parser;
use headroom_proxy::server::fixed_origin::{
    FixedOrigin, FixedProfile, Interceptor, Rollout, RolloutChannel, RolloutFeatures, VertexCaller,
};
use std::{net::SocketAddr, time::Duration};

#[derive(Parser)]
#[command(
    name = "headroom-proxy",
    version,
    about = "Loopback reverse proxy for one trusted HTTP(S) origin"
)]
pub struct Options {
    /// Select the rollout channel: stable, beta, canary or dev.
    #[arg(
        long,
        env = "HEADROOM_ROLLOUT_CHANNEL",
        default_value = "stable",
        hide_env_values = true
    )]
    rollout_channel: RolloutChannel,
    /// Request rollout features. Native Bedrock cannot be activated on this listener.
    #[arg(
        long,
        env = "HEADROOM_FEATURES",
        default_value = "",
        hide_env_values = true
    )]
    features: RolloutFeatures,
    /// Permit the registry-only canary probe below its channel. Disqualifies this policy.
    #[arg(long, env = "HEADROOM_UNSAFE_ALLOW_UNSTABLE_FEATURES", default_value_t = false, action = clap::ArgAction::Set)]
    unsafe_allow_unstable_features: bool,
    /// False vetoes native Bedrock; an effective enablement fails before binding.
    #[arg(long, env = "HEADROOM_PROXY_ENABLE_BEDROCK_NATIVE", action = clap::ArgAction::Set)]
    enable_bedrock_native: Option<bool>,
    /// Require binary EventStream framing and both CRCs on Bedrock streaming POSTs.
    /// Omit for the original relay. Explicit false is rejected. No native signing.
    #[arg(
        long,
        env = "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC",
        hide_env_values = true,
        action = clap::ArgAction::Set
    )]
    bedrock_validate_eventstream_crc: Option<bool>,
    /// Bind a loopback IPv4 or IPv6 socket.
    #[arg(long, env = "HEADROOM_PROXY_LISTEN", default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// Listener token; overrides HEADROOM_PROXY_TOKEN. Prefer the environment:
    /// a command-line value is visible in process lists and shell history.
    #[arg(long, value_name = "TOKEN", allow_hyphen_values = true)]
    proxy_token: Option<std::ffi::OsString>,
    /// Disabled: allow only diagnostic hints to a literal HTTP loopback peer.
    /// Requires a listener token (16+ visible ASCII bytes).
    #[arg(
        long,
        env = "HEADROOM_PROXY_STRIP_INTERNAL_HEADERS",
        value_enum,
        default_value = "enabled"
    )]
    strip_internal_headers: Toggle,
    /// Additionally require a loopback peer for metrics (the listener is always local).
    #[arg(long, env = "HEADROOM_PROXY_METRICS_REQUIRE_LOOPBACK", default_value_t = false, action = clap::ArgAction::Set)]
    metrics_require_loopback: bool,
    /// Observe Responses SSE metadata; false passes stream bytes through unobserved.
    #[arg(long, env = "HEADROOM_PROXY_ENABLE_RESPONSES_STREAMING", default_value_t = true, action = clap::ArgAction::Set)]
    enable_responses_streaming: bool,
    /// Veto requested features, including those requested by legacy flags.
    #[arg(long, env = "HEADROOM_DISABLE_FEATURES", default_value = "")]
    disable_features: RolloutFeatures,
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
    /// Rewrite HTTP Host to the upstream authority (default).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    rewrite_host: bool,
    /// Preserve a validated local Host for ordinary HTTP to a literal loopback peer only.
    #[arg(long)]
    no_rewrite_host: bool,
    /// Single pinned upstream, HTTPS or loopback HTTP. No credentials or query string.
    #[arg(long, env = "HEADROOM_PROXY_UPSTREAM", hide_env_values = true)]
    upstream: String,
    /// Native ADC is unsupported; true fails closed. Use explicit caller authorization instead.
    #[arg(long, env = "HEADROOM_PROXY_ENABLE_VERTEX_NATIVE", default_value_t = false, action = clap::ArgAction::Set)]
    enable_vertex_native: bool,
    /// Dedicated Vertex Claude listener: one project, exact regional origin, caller Bearer.
    #[arg(long)]
    vertex_caller_project: Option<String>,
    /// Location for the dedicated Vertex listener, e.g. us-central1.
    /// Overrides HEADROOM_PROXY_VERTEX_REGION for an explicit caller project.
    #[arg(long, requires = "vertex_caller_project")]
    vertex_region: Option<String>,
    /// Require a literal HTTP loopback endpoint and fixture-only.* synthetic tokens.
    #[arg(long, requires = "vertex_caller_project")]
    vertex_loopback_fixture: bool,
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
    /// Off: metadata. tables-046: reversible tables. tool-text-046: local archived logs/diffs.
    #[arg(
        long,
        env = "HEADROOM_PROXY_COMPRESSION_MODE",
        value_enum,
        default_value = "off"
    )]
    compression_mode: CompressionMode,
    /// Derive the Anthropic frozen message prefix in active local profiles.
    /// Disabled is for benchmarks only; it never overrides protected inputs.
    #[arg(
        long,
        env = "HEADROOM_PROXY_CACHE_CONTROL_AUTO_FROZEN",
        value_enum,
        default_value = "enabled",
        hide_env_values = true
    )]
    cache_control_auto_frozen: Toggle,
    /// For tool-text-046 only. New absolute directory under a private (0700)
    /// directory. Originals persist in plaintext until you remove them.
    #[arg(long, value_name = "NEW_DIR")]
    tool_text_archive: Option<std::path::PathBuf>,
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
    beta_header_sticky: Toggle,
    /// Select per-client compression policy. Never disables authorization or cache-key guards.
    #[arg(
        long,
        env = "HEADROOM_PROXY_AUTH_MODE_POLICY_ENFORCEMENT",
        value_enum,
        default_value = "enabled"
    )]
    auth_mode_policy_enforcement: Toggle,
    /// Maximum graceful shutdown drain time.
    #[arg(long, default_value = "30s", value_parser = duration)]
    graceful_shutdown_timeout: Duration,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CompressionMode {
    Off,
    #[value(name = "tables-046")]
    Tables046,
    #[value(name = "tool-text-046")]
    ToolText046,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Toggle {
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

impl Options {
    fn interceptor(&self) -> Option<Interceptor> {
        self.compression.then_some(match self.compression_mode {
            CompressionMode::Off | CompressionMode::Tables046 | CompressionMode::ToolText046 => {
                Interceptor::Off {
                    max_body_bytes: self.compression_max_body_bytes,
                    beta_header_sticky: matches!(self.beta_header_sticky, Toggle::Enabled),
                }
            }
        })
    }

    fn rollout(&self) -> std::io::Result<Rollout> {
        Rollout::resolve(
            self.rollout_channel,
            self.features,
            self.disable_features,
            self.unsafe_allow_unstable_features,
            self.enable_responses_streaming,
            self.enable_bedrock_native,
        )
    }

    // Reading the region must never opt an ordinary listener into Vertex.
    // An explicit CLI value wins even if the ambient value is invalid.
    fn resolve_vertex_region(
        &mut self,
        from_env: impl FnOnce() -> Option<std::ffi::OsString>,
    ) -> anyhow::Result<()> {
        if self.vertex_caller_project.is_some() && self.vertex_region.is_none() {
            let region = from_env()
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Vertex requires --vertex-region or HEADROOM_PROXY_VERTEX_REGION"
                    )
                })?;
            self.vertex_region = Some(region);
        }
        Ok(())
    }

    pub async fn run(mut self) -> anyhow::Result<()> {
        if self.enable_vertex_native {
            anyhow::bail!("Vertex ADC is unsupported; use --vertex-caller-project and --vertex-region for caller authorization");
        }
        self.resolve_vertex_region(|| std::env::var_os("HEADROOM_PROXY_VERTEX_REGION"))?;
        let rollout = self.rollout()?;
        if self.unsafe_allow_unstable_features {
            eprintln!(
                "warning: unsafe rollout override active; policy is not qualification eligible"
            );
        }
        let interceptor = self.interceptor();
        let settings = FixedOrigin {
            listen: self.listen,
            stats: self.stats,
            stats_path: self.stats_path,
            enable_conversations_passthrough: self.enable_conversations_passthrough,
            log_level: self.log_level,
            metrics_require_loopback: self.metrics_require_loopback,
            enable_responses_streaming: rollout.responses_enabled(),
            upstream: self.upstream,
            max_body_bytes: self.max_body_bytes,
            timeout: self.upstream_timeout,
            connect_timeout: self.upstream_connect_timeout,
            shutdown_timeout: self.graceful_shutdown_timeout,
        };
        let mut profile = FixedProfile::new(rollout, interceptor)
            .with_cache_control_auto_frozen(matches!(
                self.cache_control_auto_frozen,
                Toggle::Enabled
            ))
            .with_auth_mode_policy(matches!(self.auth_mode_policy_enforcement, Toggle::Enabled));
        match self.bedrock_validate_eventstream_crc {
            Some(true) => profile = profile.with_bedrock_crc_validation(),
            Some(false) => anyhow::bail!("Bedrock CRC validation must be true when specified"),
            None => {}
        }
        if let Some(raw) = self.proxy_token.take() {
            let token = raw
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid listener token"))?;
            profile = profile.with_proxy_token(token)?;
        }
        if matches!(self.strip_internal_headers, Toggle::Disabled) {
            profile = profile.with_local_diagnostics();
        }
        if self.no_rewrite_host || !self.rewrite_host {
            profile = profile.preserve_local_host();
        }
        if let (Some(project), Some(region)) = (self.vertex_caller_project, self.vertex_region) {
            anyhow::ensure!(
                (!self.compression && matches!(self.compression_mode, CompressionMode::Off))
                    || (self.vertex_loopback_fixture
                        && self.compression
                        && matches!(self.compression_mode, CompressionMode::Tables046)),
                "Vertex requires compression off except for explicit tables-046 loopback fixtures"
            );
            profile = profile.with_vertex_caller(VertexCaller {
                project,
                region,
                loopback_fixture: self.vertex_loopback_fixture,
                max_body_bytes: self.compression_max_body_bytes,
            });
        }
        match (self.compression_mode, self.tool_text_archive) {
            (CompressionMode::ToolText046, Some(path)) => {
                anyhow::ensure!(
                    interceptor.is_some(),
                    "tool-text-046 requires --compression"
                );
                profile = profile.with_archived_tools(path);
            }
            (CompressionMode::ToolText046, None) => {
                anyhow::bail!("tool-text-046 requires --tool-text-archive NEW_DIR");
            }
            (_, Some(_)) => anyhow::bail!("--tool-text-archive is only valid with tool-text-046"),
            (CompressionMode::Tables046, None) => {
                anyhow::ensure!(interceptor.is_some(), "tables-046 requires --compression");
                profile = profile.with_local_tables();
            }
            (CompressionMode::Off, None) => {}
        }
        settings.run_with_profile(shutdown(), profile).await?;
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
    fn channel_aliases_and_rollout_vetoes_are_validated_before_binding() {
        for (values, channel) in [
            (
                &["", " ", "stable", " Stable ", "PROD", "PrOdUcTiOn"][..],
                RolloutChannel::Stable,
            ),
            (&["beta", " preview "], RolloutChannel::Beta),
            (&["canary", "NIGHTLY"], RolloutChannel::Canary),
            (&["dev", "DeVeLoPmEnT"], RolloutChannel::Dev),
        ] {
            for value in values {
                assert_eq!(value.parse::<RolloutChannel>().unwrap(), channel);
            }
        }
        let parse = |extra: &[&str]| {
            Options::try_parse_from(
                ["headroom-proxy", "--upstream", "http://127.0.0.1:8888"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        for (name, value) in [
            ("--rollout-channel", "stabel"),
            ("--rollout-channel", "stable,canary"),
            ("--features", "unknown"),
            ("--disable-features", "canary_probe;bad"),
        ] {
            assert!(parse(&[name, value]).is_err());
        }
        assert!(parse(&["--features", "native-bedrock"])
            .unwrap()
            .rollout()
            .is_err());
        assert!(parse(&["--enable-bedrock-native", "true"])
            .unwrap()
            .rollout()
            .is_err());
        let policy = parse(&[
            "--features",
            " ;OPENAI-Responses-Streaming;native_bedrock,",
            "--disable-features",
            "openai_responses_streaming",
            "--enable-bedrock-native",
            "false",
        ])
        .unwrap()
        .rollout()
        .unwrap();
        assert!(!policy.responses_enabled());
    }

    #[tokio::test]
    async fn bedrock_crc_is_explicit_and_cannot_disable_verification() {
        let parse = |value: &str| {
            Options::try_parse_from([
                "headroom-proxy",
                "--upstream",
                "http://127.0.0.1:8888",
                "--bedrock-validate-eventstream-crc",
                value,
            ])
        };
        assert_eq!(
            parse("true").unwrap().bedrock_validate_eventstream_crc,
            Some(true)
        );
        assert!(parse("ignored").is_err());
        let error = tokio::time::timeout(Duration::from_secs(2), parse("false").unwrap().run())
            .await
            .expect("explicit false must fail before serving")
            .unwrap_err();
        assert!(error.to_string().contains("CRC validation must be true"));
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
    fn vertex_region_is_scoped_to_an_explicit_project_and_cli_wins() {
        let parse = |extra: &[&str]| {
            Options::try_parse_from(
                ["headroom-proxy", "--upstream", "http://127.0.0.1:8888"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        let mut ordinary = parse(&[]).unwrap();
        ordinary
            .resolve_vertex_region(|| panic!("ambient read"))
            .unwrap();
        assert!(ordinary.vertex_region.is_none());
        assert!(parse(&["--vertex-region", "us-central1"]).is_err());

        let mut caller = parse(&["--vertex-caller-project", "demo-project"]).unwrap();
        assert!(caller.resolve_vertex_region(|| None).is_err());
        assert!(caller.resolve_vertex_region(|| Some("".into())).is_err());
        assert!(caller.vertex_region.is_none());
        caller
            .resolve_vertex_region(|| Some("us-central1".into()))
            .unwrap();
        assert_eq!(caller.vertex_region.as_deref(), Some("us-central1"));

        let mut explicit = parse(&[
            "--vertex-caller-project",
            "demo-project",
            "--vertex-region",
            "europe-west2",
        ])
        .unwrap();
        explicit
            .resolve_vertex_region(|| panic!("ambient value must not override CLI"))
            .unwrap();
        assert_eq!(explicit.vertex_region.as_deref(), Some("europe-west2"));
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
