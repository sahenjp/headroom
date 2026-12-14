// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom v0.46.0 (af9f752), crates/headroom-core/
// src/rollout.rs, crates/headroom-proxy/src/{config,health}.rs. A resolved
// native Bedrock enablement is refused before the listener can bind.
//
// This endpoint reports the running listener's immutable policy. It does
// not re-read the environment, reconfigure traffic or activate a provider.
// qualification_eligible is the upstream *policy* field, not a release gate.

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::routing::{get, MethodRouter};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn digest(value: &Value) -> String {
    let canonical = serde_json::to_vec(value).expect("fixed policy contains only JSON primitives");
    format!("sha256:{:x}", Sha256::digest(canonical))
}

/// Fixed-origin v0.46 rollout channels. The only non-stable feature in
/// this registry is the inert canary probe; no channel installs providers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RolloutChannel {
    #[default]
    Stable,
    Beta,
    Canary,
    Dev,
}

impl std::str::FromStr for RolloutChannel {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "stable" | "prod" | "production" => Ok(Self::Stable),
            "beta" | "preview" => Ok(Self::Beta),
            "canary" | "nightly" => Ok(Self::Canary),
            "dev" | "development" => Ok(Self::Dev),
            _ => Err("unknown rollout channel; expected stable, beta, canary or dev"),
        }
    }
}

impl RolloutChannel {
    fn name(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Canary => "canary",
            Self::Dev => "dev",
        }
    }
}

/// Reject unknown names, including in a disable list. A misspelled veto
/// must not silently leave an operator's requested feature enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct RolloutFeatures {
    probe: bool,
    bedrock: bool,
    responses: bool,
}

impl std::str::FromStr for RolloutFeatures {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let mut result = Self::default();
        for name in raw.split([',', ';']) {
            match name.trim().to_ascii_lowercase().replace('-', "_").as_str() {
                "" => {}
                "canary_probe" => result.probe = true,
                "native_bedrock" => result.bedrock = true,
                "openai_responses_streaming" => result.responses = true,
                _ => return Err("unknown rollout feature"),
            }
        }
        Ok(result)
    }
}

/// Immutable, validated decision shared by the listener and status route.
#[derive(Clone, Copy, Debug)]
pub struct Rollout {
    channel: RolloutChannel,
    requested: RolloutFeatures,
    disabled: RolloutFeatures,
    unsafe_override: bool,
}

impl Rollout {
    /// The two legacy controls are not symmetric: the default Responses
    /// flag is an explicit request; an omitted Bedrock flag is neutral.
    pub fn resolve(
        channel: RolloutChannel,
        mut requested: RolloutFeatures,
        mut disabled: RolloutFeatures,
        unsafe_override: bool,
        responses: bool,
        bedrock: Option<bool>,
    ) -> std::io::Result<Self> {
        requested.responses |= responses;
        disabled.responses |= !responses;
        requested.bedrock |= bedrock == Some(true);
        disabled.bedrock |= bedrock == Some(false);
        if requested.bedrock && !disabled.bedrock {
            return Err(super::invalid(
                "native_bedrock cannot run on a fixed-origin listener",
            ));
        }
        Ok(Self {
            channel,
            requested,
            disabled,
            unsafe_override,
        })
    }

    pub(super) fn for_streaming(requested: bool, enabled: bool) -> Self {
        Self {
            channel: RolloutChannel::Stable,
            requested: RolloutFeatures {
                // Library callers may inherit the stable default without
                // explicitly requesting streaming. Preserve that distinction.
                responses: requested,
                ..Default::default()
            },
            disabled: RolloutFeatures {
                responses: !enabled,
                ..Default::default()
            },
            unsafe_override: false,
        }
    }

    pub fn responses_enabled(self) -> bool {
        !self.disabled.responses
    }

    fn snapshot(self) -> Value {
        // This order is part of both provenance digests.
        let mut features = json!([
            {"name":"canary_probe", "available_in":"canary", "default_enabled_in":null},
            {"name":"native_bedrock", "available_in":"stable", "default_enabled_in":null},
            {"name":"openai_responses_streaming", "available_in":"stable", "default_enabled_in":"stable"}
        ]);
        let registry_digest = digest(&features);
        let probe_available = matches!(self.channel, RolloutChannel::Canary | RolloutChannel::Dev);
        for (feature, (requested, disabled, available)) in features
            .as_array_mut()
            .expect("fixed registry is an array")
            .iter_mut()
            .zip([
                (self.requested.probe, self.disabled.probe, probe_available),
                (self.requested.bedrock, self.disabled.bedrock, true),
                (self.requested.responses, self.disabled.responses, true),
            ])
        {
            let (enabled, decision) = if disabled {
                (false, "disabled")
            } else if !requested && feature["default_enabled_in"] == "stable" {
                (true, "default")
            } else if !requested {
                (false, "not_requested")
            } else if available {
                (true, "explicit")
            } else if self.unsafe_override {
                (true, "unsafe_override")
            } else {
                (false, "blocked_by_channel")
            };
            feature["requested"] = json!(requested);
            feature["disabled"] = json!(disabled);
            feature["enabled"] = json!(enabled);
            feature["decision"] = json!(decision);
        }
        let mut policy = json!({
            "schema_version":1,
            "policy_version":"1",
            "channel":self.channel.name(),
            "unsafe_override":self.unsafe_override,
            "registry_digest":registry_digest,
            "features":features,
        });
        policy["snapshot_digest"] = json!(digest(&policy));
        policy["qualification_eligible"] = json!(!self.unsafe_override);
        if self.unsafe_override {
            policy["qualification_ineligible_reason"] = json!("unsafe_rollout_override_active");
        }
        policy
    }

    pub(super) fn route<S>(self) -> MethodRouter<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        let body = Bytes::from(
            serde_json::to_vec(&self.snapshot()).expect("fixed rollout is serializable"),
        );
        get(move || {
            let body = body.clone();
            async move { ([(CONTENT_TYPE, "application/json")], body) }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Method, Request, StatusCode};
    use axum::Router;
    use tower::ServiceExt;

    #[tokio::test]
    async fn fixed_rollout_046_snapshots_match_the_pinned_executable() {
        // SHA-256 of the entire GET response body from v0.46.0, with
        // default flags, --enable-responses-streaming false, and
        // --disable-features openai_responses_streaming, respectively.
        for (requested, enabled, hash) in [
            (
                true,
                true,
                "c5d2bbd6cbc49b3e5dbd9d7129b522f920045d0dcf3de49d0b37b940fe3dfb47",
            ),
            (
                false,
                false,
                "0564a7f3e7b5f36e4613db8c7d4177c5f061ef2207eef779fc0e6f5893fd7ad1",
            ),
            (
                true,
                false,
                "ad6c77c988bd2d73074ee8342030448f32f593928385971abb3ebe1cf7634697",
            ),
        ] {
            let router = Router::new().route(
                "/rollout/status",
                Rollout::for_streaming(requested, enabled).route(),
            );
            let response = router
                .oneshot(
                    Request::get("/rollout/status?ignored=1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
            let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(&bytes)), hash);
            let policy: Value = serde_json::from_slice(&bytes).unwrap();
            for i in [0, 1] {
                assert_eq!(policy["features"][i]["enabled"], false);
            }
            assert_eq!(policy["features"][2]["requested"], requested);
            assert_eq!(policy["features"][2]["enabled"], enabled);
        }
    }

    #[test]
    fn library_default_keeps_the_stream_on_without_inventing_a_request() {
        for (requested, enabled, decision) in [
            (false, true, "default"),
            (true, true, "explicit"),
            (false, false, "disabled"),
            (true, false, "disabled"),
        ] {
            let rollout = Rollout::for_streaming(requested, enabled);
            let snapshot = rollout.snapshot();
            let feature = &snapshot["features"][2];
            assert_eq!(feature["requested"], requested);
            assert_eq!(feature["disabled"], !enabled);
            assert_eq!(feature["enabled"], rollout.responses_enabled());
            assert_eq!(rollout.responses_enabled(), enabled);
            assert_eq!(feature["decision"], decision);
            if !requested && enabled {
                // Stable v0.46 registry with no requests or vetoes.
                assert_eq!(
                    snapshot["snapshot_digest"],
                    "sha256:96a0f640534ee4b1e19cc537db711ed27cede4464a9764f91c0fcf5105ea9345"
                );
            }
        }
    }

    #[test]
    fn legacy_veto_and_disabled_set_win_without_losing_requested_intent() {
        let features = "CANARY-Probe;native-bedrock, OpenAI-Responses-Streaming"
            .parse()
            .unwrap();
        for channel in [
            RolloutChannel::Stable,
            RolloutChannel::Beta,
            RolloutChannel::Canary,
            RolloutChannel::Dev,
        ] {
            for override_flag in [false, true] {
                for (requested, veto) in
                    [(Some(true), ""), (None, ""), (Some(true), "canary_probe")]
                {
                    assert!(Rollout::resolve(
                        channel,
                        features,
                        veto.parse().unwrap(),
                        override_flag,
                        true,
                        requested,
                    )
                    .is_err());
                }
                let policy = Rollout::resolve(
                    channel,
                    features,
                    RolloutFeatures::default(),
                    override_flag,
                    false,
                    Some(false),
                )
                .unwrap();
                let snapshot = policy.snapshot();
                assert_eq!(snapshot["qualification_eligible"], !override_flag);
                assert_eq!(
                    snapshot["qualification_ineligible_reason"].is_string(),
                    override_flag
                );
                assert!(!policy.responses_enabled());
                let probe_expected = match (channel, override_flag) {
                    (RolloutChannel::Canary | RolloutChannel::Dev, _) => "explicit",
                    (_, true) => "unsafe_override",
                    (_, false) => "blocked_by_channel",
                };
                assert_eq!(snapshot["features"][0]["decision"], probe_expected);
                for index in [1, 2] {
                    let feature = &snapshot["features"][index];
                    assert_eq!(feature["requested"], true);
                    assert_eq!(feature["enabled"], false);
                    assert_eq!(feature["decision"], "disabled");
                }
                let veto =
                    Rollout::resolve(channel, features, features, override_flag, true, Some(true))
                        .unwrap();
                assert!(!veto.responses_enabled());
                assert!(veto.snapshot()["features"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|f| f["decision"] == "disabled" && f["enabled"] == false));
            }
        }
    }

    #[tokio::test]
    async fn fixed_rollout_local_route_does_not_forward_other_methods() {
        let router = Router::new()
            .route(
                "/rollout/status",
                Rollout::for_streaming(true, true).route(),
            )
            .fallback(|| async { StatusCode::BAD_GATEWAY });
        for (method, status) in [
            (Method::HEAD, StatusCode::OK),
            (Method::POST, StatusCode::METHOD_NOT_ALLOWED),
            (Method::PUT, StatusCode::METHOD_NOT_ALLOWED),
            (Method::DELETE, StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/rollout/status")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert!(to_bytes(response.into_body(), 2048)
                .await
                .unwrap()
                .is_empty());
        }
    }
}
