// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 Headroom Contributors. See ../NOTICE and ../LICENSE-APACHE.
// Adapted from headroomlabs-ai/headroom af9f752, crates/headroom-core/src/auth_mode.rs.
// No logging or authentication. This is a policy hint, NOT proof of identity.

use http::{header, HeaderMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthMode {
    Payg,
    OAuth,
    Subscription,
}

impl AuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Payg => "payg",
            Self::OAuth => "oauth",
            Self::Subscription => "subscription",
        }
    }
}

/// Classify v0.46.0 client hints. Authorization must be checked separately.
/// Deliberately matches the upstream fallback, including unknown bearers.
/// Do not use this alone to decide whether a request is safe to rewrite.
pub fn classify(headers: &HeaderMap) -> AuthMode {
    let field = |name: &header::HeaderName| {
        headers
            .get(name)
            .and_then(|s| s.to_str().ok())
            .unwrap_or("")
    };
    // All client hints end at a slash, even in wrapped/nested User-Agents.
    // Compare ASCII suffixes at those boundaries rather than allocating a
    // lowercase copy of the whole header or rescanning it for every hint.
    const CLIENTS: [&str; 8] = [
        "claude-cli/",
        "claude-code/",
        "codex-cli/",
        "cursor/",
        "claude-vscode/",
        "github-copilot/",
        "anthropic-cli/",
        "antigravity/",
    ];
    let agent = field(&header::USER_AGENT);
    if agent.split_inclusive('/').any(|part| {
        part.ends_with('/')
            && CLIENTS.iter().any(|tag| {
                part.get(part.len().saturating_sub(tag.len())..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(tag))
            })
    }) {
        return AuthMode::Subscription;
    }
    let auth = field(&header::AUTHORIZATION);
    if let Some((_, raw)) = auth
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
    {
        let token = raw.trim_start();
        if token.starts_with("sk-ant-oat")
            || (!token.starts_with("sk-") && token.split('.').nth(2).is_some())
        {
            return AuthMode::OAuth;
        }
    } else if !auth.is_empty() {
        return AuthMode::OAuth;
    }
    AuthMode::Payg
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn classify_only_uses_hints_and_preserves_the_original_headers() {
        let mut h = HeaderMap::new();
        for (auth, expected) in [
            ("Bearer sk-fixture", AuthMode::Payg),
            ("Bearer sk-a.b.c", AuthMode::Payg),
            ("BeArEr  sk-ant-oat-test", AuthMode::OAuth),
            ("Bearer fixture.jwt.value", AuthMode::OAuth),
            ("Custom fixture", AuthMode::OAuth),
            ("Bearer unknown", AuthMode::Payg),
        ] {
            h.insert("authorization", HeaderValue::from_str(auth).unwrap());
            assert_eq!(classify(&h), expected);
            assert_eq!(h["authorization"], auth);
        }
        h.insert("authorization", HeaderValue::from_bytes(b"\xff").unwrap());
        assert_eq!(classify(&h), AuthMode::Payg);
        h.insert(
            "user-agent",
            HeaderValue::from_static("Wrapped Cursor/fixture"),
        );
        assert_eq!(classify(&h).as_str(), "subscription");
    }
}
