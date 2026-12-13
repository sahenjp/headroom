// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom v0.46.0 (af9f752), crates/headroom-core/
// src/rollout.rs, crates/headroom-proxy/src/{config,health}.rs. Only the
// stable, no-override fixed-origin profile is represented here.
//
// This endpoint reports the running listener's immutable policy. It does
// not configure traffic, consult the environment, or activate a provider.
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

fn snapshot(requested: bool, enabled: bool) -> Value {
    // The registry describes the pinned policy, NOT the set of engines
    // installed on this host. Keep its field and feature order for hashing.
    let mut features = json!([
        {"name":"canary_probe", "available_in":"canary", "default_enabled_in":null},
        {"name":"native_bedrock", "available_in":"stable", "default_enabled_in":null},
        {"name":"openai_responses_streaming", "available_in":"stable", "default_enabled_in":"stable"}
    ]);
    let registry_digest = digest(&features);
    for feature in features.as_array_mut().expect("fixed registry is an array") {
        let responses = feature["name"] == "openai_responses_streaming";
        // v0.46 treats the on-by-default Responses switch as an explicit
        // request. A feature veto can coexist with this request. The
        // unavailable Bedrock and canary engines are never requested.
        feature["requested"] = json!(responses && requested);
        feature["disabled"] = json!(responses && !enabled);
        feature["enabled"] = json!(responses && enabled);
        feature["decision"] = json!(if !responses {
            "not_requested"
        } else if enabled {
            "explicit"
        } else {
            "disabled"
        });
    }
    let mut policy = json!({
        "schema_version":1,
        "policy_version":"1",
        "channel":"stable",
        "unsafe_override":false,
        "registry_digest":registry_digest,
        "features":features,
    });
    policy["snapshot_digest"] = json!(digest(&policy));
    policy["qualification_eligible"] = json!(true);
    policy
}

pub(super) fn route<S>(requested: bool, enabled: bool) -> MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    let body = Bytes::from(
        serde_json::to_vec(&snapshot(requested, enabled)).expect("fixed rollout is serializable"),
    );
    get(move || {
        let body = body.clone();
        async move { ([(CONTENT_TYPE, "application/json")], body) }
    })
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
            let router = Router::new().route("/rollout/status", route(requested, enabled));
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

    #[tokio::test]
    async fn fixed_rollout_local_route_does_not_forward_other_methods() {
        let router = Router::new()
            .route("/rollout/status", route(true, true))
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
