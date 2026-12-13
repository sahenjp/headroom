// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom af9f752, crates/headroom-core/src/compression_policy.rs.
// Pure v0.46.0 model in plain input-token units. These are not live tariffs.

use crate::auth_mode::AuthMode;

pub const CACHE_WRITE_MULTIPLIER: f32 = 1.25;
pub const CACHE_WRITE_MULTIPLIER_1H: f32 = 2.0;
pub const CACHE_READ_MULTIPLIER: f32 = 0.1;

pub fn cache_write_multiplier_for_ttl(ttl_seconds: Option<f32>) -> f32 {
    if ttl_seconds.is_some_and(|ttl| ttl.is_finite() && ttl >= 3600.0) {
        CACHE_WRITE_MULTIPLIER_1H
    } else {
        CACHE_WRITE_MULTIPLIER
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressionPolicy {
    pub live_zone_only: bool,
    pub cache_aligner_enabled: bool,
    pub volatile_token_threshold: u32,
    pub max_lossy_ratio: f32,
    pub toin_read_only: bool,
}

impl CompressionPolicy {
    pub fn for_mode(mode: AuthMode) -> Self {
        let sub = mode == AuthMode::Subscription;
        Self {
            live_zone_only: sub,
            cache_aligner_enabled: !sub,
            volatile_token_threshold: if sub { 32 } else { 128 },
            max_lossy_ratio: if sub { 0.25 } else { 0.45 },
            toin_read_only: sub,
        }
    }

    /// v0.46 applies different prefix rules, not a mode-wide live-zone veto.
    pub fn live_zone_compression_enabled(&self) -> bool {
        true
    }

    pub fn net_mutation_gain(
        &self,
        delta_t: u32,
        suffix_tokens: u32,
        expected_reads: f32,
        p_alive: f32,
    ) -> f32 {
        self.net_mutation_gain_with_write_multiplier(
            delta_t,
            suffix_tokens,
            expected_reads,
            p_alive,
            None,
        )
    }

    /// Warm edits invalidate both the suffix and the removed tokens' cache.
    /// Preserve the release's f32 evaluation order and NaN conventions.
    pub fn net_mutation_gain_with_write_multiplier(
        &self,
        delta_t: u32,
        suffix_tokens: u32,
        expected_reads: f32,
        p_alive: f32,
        write_multiplier: Option<f32>,
    ) -> f32 {
        let saved = delta_t as f32;
        let reads = expected_reads.max(0.0);
        let alive = if p_alive.is_nan() {
            1.0
        } else {
            p_alive.clamp(0.0, 1.0)
        };
        let w = write_multiplier.unwrap_or(CACHE_WRITE_MULTIPLIER);
        let r = CACHE_READ_MULTIPLIER;
        saved * (w + r * (reads - 1.0)) - alive * (w - r) * (suffix_tokens as f32 + saved)
    }

    pub fn should_mutate_deep(
        &self,
        delta_t: u32,
        suffix_tokens: u32,
        expected_reads: f32,
        p_alive: f32,
    ) -> bool {
        self.net_mutation_gain(delta_t, suffix_tokens, expected_reads, p_alive) > 0.0
    }

    pub fn should_mutate_deep_with_write_multiplier(
        &self,
        delta_t: u32,
        suffix_tokens: u32,
        expected_reads: f32,
        p_alive: f32,
        write_multiplier: Option<f32>,
    ) -> bool {
        self.net_mutation_gain_with_write_multiplier(
            delta_t,
            suffix_tokens,
            expected_reads,
            p_alive,
            write_multiplier,
        ) > 0.0
    }

    pub fn break_even_reads(&self, delta_t: u32, suffix_tokens: u32) -> f32 {
        self.break_even_reads_with_write_multiplier(delta_t, suffix_tokens, None)
    }

    pub fn break_even_reads_with_write_multiplier(
        &self,
        delta_t: u32,
        suffix_tokens: u32,
        write_multiplier: Option<f32>,
    ) -> f32 {
        if delta_t == 0 {
            return 0.0;
        }
        let w = write_multiplier.unwrap_or(CACHE_WRITE_MULTIPLIER);
        let r = CACHE_READ_MULTIPLIER;
        ((w - r) / r) * (suffix_tokens as f32 / delta_t as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn warm_prefix_and_ttl_change_the_decision() {
        let p = CompressionPolicy::for_mode(AuthMode::Payg);
        assert_eq!(p, CompressionPolicy::for_mode(AuthMode::OAuth));
        assert!(p.should_mutate_deep(50_000, 10_000, 3.0, 1.0));
        assert!(!p.should_mutate_deep_with_write_multiplier(
            50_000,
            10_000,
            3.0,
            1.0,
            Some(cache_write_multiplier_for_ttl(Some(3600.0)))
        ));
        assert!(!p.should_mutate_deep(2000, 50_000, f32::NAN, f32::NAN));
        assert_eq!(p.break_even_reads(2000, 50_000), 287.5);
        assert_eq!(p.break_even_reads(0, 50_000), 0.0);
        for ttl in [Some(f32::INFINITY), Some(f32::NAN), Some(3599.99), None] {
            assert_eq!(cache_write_multiplier_for_ttl(ttl), 1.25);
        }
        let s = CompressionPolicy::for_mode(AuthMode::Subscription);
        assert!(s.live_zone_only && !s.cache_aligner_enabled && s.toin_read_only);
        assert!(s.live_zone_compression_enabled());
    }
}
