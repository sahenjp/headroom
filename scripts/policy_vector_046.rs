//! Deterministic no-account comparison for two trusted headroom-core builds.
//! Digests or diffs may be computed locally. No header value is printed.
use headroom_core::{
    auth_mode::{classify, AuthMode},
    compression_policy::{cache_write_multiplier_for_ttl, CompressionPolicy},
};
use http::{HeaderMap, HeaderValue};

fn main() {
    let agents = [
        "",
        "plain",
        "x Claude-CLI/9",
        "CLAUDE-Code/3",
        "codex-cli/2",
        "Cursor/4",
        "claude-vscode/2",
        "Github-Copilot/1",
        "anthropic-cli/1",
        "AntiGravity/9",
        "cursor",
        "agent/0 wrapper/github-Copilot/5",
        "other/ANTHROPIC-CLI/",
        "prefixcodex-cli/fixture",
        "/cursor/agent",
        "CURSor ",
        "claude/-code/",
        "claude-code",
        "foo/claude-cli",
        "////",
    ];
    let auth: &[&[u8]] = &[
        b"",
        b"Bearer   sk-ant-oat-1",
        b"Bearer sk-ant-api-test",
        b"Bearer unknown",
        b"Bearer sk-example.opaque.segment",
        b"Bearer a.b.c",
        b"bEaReR   a.b.c.d",
        b"Bearer a.b",
        b"Foo",
        b"SigV4 fixture",
        b"Bearer ",
        b"Bearer\tvalue",
        b"\xff",
    ];
    for (u, ua) in agents.iter().enumerate() {
        for (a, value) in auth.iter().enumerate() {
            for vendor in ["", "x-api-key", "x-goog-api-key"] {
                let mut h = HeaderMap::new();
                if !ua.is_empty() {
                    h.insert("user-agent", HeaderValue::from_str(ua).unwrap());
                }
                if !value.is_empty() {
                    h.insert("authorization", HeaderValue::from_bytes(value).unwrap());
                }
                if !vendor.is_empty() {
                    h.insert(vendor, HeaderValue::from_static("fixture"));
                }
                println!("class {} {} {} {}", u, a, vendor, classify(&h).as_str());
            }
        }
    }
    for ttl in [
        None,
        Some(-1.),
        Some(0.),
        Some(3599.99),
        Some(3600.),
        Some(7200.),
        Some(f32::NAN),
        Some(f32::INFINITY),
    ] {
        println!("ttl {:08x}", cache_write_multiplier_for_ttl(ttl).to_bits());
    }
    for mode in [AuthMode::Payg, AuthMode::OAuth, AuthMode::Subscription] {
        let p = CompressionPolicy::for_mode(mode);
        println!(
            "mode {} {} {} {} {:08x} {} {}",
            mode.as_str(),
            p.live_zone_only,
            p.cache_aligner_enabled,
            p.volatile_token_threshold,
            p.max_lossy_ratio.to_bits(),
            p.toin_read_only,
            p.live_zone_compression_enabled()
        );
        for d in [0, 1, 2000, 50000, u32::MAX] {
            for s in [0, 1, 10_000, 50_000, u32::MAX] {
                for r in [-1., 0., 1., 3., 287.5, f32::NAN] {
                    for alive in [-0.1, 0., 0.3, 1., 2., f32::NAN] {
                        for w in [None, Some(1.25), Some(2.)] {
                            let gain = p.net_mutation_gain_with_write_multiplier(d, s, r, alive, w);
                            let mutate =
                                p.should_mutate_deep_with_write_multiplier(d, s, r, alive, w);
                            let limit = p.break_even_reads_with_write_multiplier(d, s, w);
                            if w.is_none() {
                                assert_eq!(
                                    gain.to_bits(),
                                    p.net_mutation_gain(d, s, r, alive).to_bits()
                                );
                                assert_eq!(mutate, p.should_mutate_deep(d, s, r, alive));
                                assert_eq!(limit.to_bits(), p.break_even_reads(d, s).to_bits());
                            }
                            println!(
                                "gain {:08x} {} {:08x}",
                                gain.to_bits(),
                                mutate,
                                limit.to_bits()
                            );
                        }
                    }
                }
            }
        }
    }
}
