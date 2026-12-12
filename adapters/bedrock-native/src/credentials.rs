//! Only the explicitly selected STS role uses refreshable credentials.
//! Never construct the AWS default chain: it may probe the host or metadata.
use super::{static_value, Credentials, Duration, ErrMsg, SystemTime};
use aws_config::{sts::AssumeRoleProvider, BehaviorVersion, Region, SdkConfig};
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sdk_sts::config::{retry::RetryConfig, timeout::TimeoutConfig};
use aws_smithy_async::{rt::sleep::TokioSleep, time::SystemTimeSource};
use aws_smithy_http_client::{tls, Builder};
use aws_smithy_runtime_api::client::identity::Identity;
use tokio::sync::Mutex;

pub struct Source {
    provider: SharedCredentialsProvider,
    cache: Mutex<Option<Credentials>>,
}

fn check_role(arn: &str, region: &str) -> Result<(), ErrMsg> {
    let partition = if region.starts_with("cn-") {
        "aws-cn"
    } else if region.starts_with("us-gov-") {
        "aws-us-gov"
    } else {
        "aws"
    };
    let valid = arn
        .strip_prefix(&format!("arn:{partition}:iam::"))
        .and_then(|v| v.split_once(":role/"))
        .is_some_and(|(account, name)| {
            account.len() == 12
                && account.bytes().all(|c| c.is_ascii_digit())
                && !name.is_empty()
                && name.len() <= 512
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+=,.@-/".contains(&b))
                && !name.split('/').any(|s| matches!(s, "" | "." | ".."))
        });
    if !valid {
        return Err("invalid IAM role ARN for the configured region");
    }
    Ok(())
}

fn sts_config(region: &str) -> SdkConfig {
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    let http = Builder::new()
        .tls_provider(tls::Provider::Rustls(
            tls::rustls_provider::CryptoMode::Ring,
        ))
        .build_https();
    SdkConfig::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(region.to_owned()))
        .endpoint_url(format!("https://sts.{region}.{suffix}/"))
        .http_client(http)
        .retry_config(RetryConfig::disabled())
        .time_source(SystemTimeSource::new())
        .sleep_impl(TokioSleep::new())
        .timeout_config(
            TimeoutConfig::builder()
                .operation_timeout(Duration::from_secs(15))
                .build(),
        )
        .build()
}

impl Source {
    fn new(provider: impl ProvideCredentials + 'static) -> Self {
        Self {
            provider: SharedCredentialsProvider::new(provider),
            cache: Mutex::new(None),
        }
    }

    async fn assume(base: Credentials, role: &str, config: SdkConfig) -> Self {
        Self::new(
            AssumeRoleProvider::builder(role)
                .configure(&config)
                .session_name("headroom-bedrock")
                .build_from_provider(base)
                .await,
        )
    }

    pub async fn configure(
        base: Credentials,
        region: &str,
        role: Option<String>,
    ) -> Result<Self, ErrMsg> {
        match role {
            None => Ok(Self::new(base)),
            Some(role) => {
                check_role(&role, region)?;
                Ok(Self::assume(base, &role, sts_config(region)).await)
            }
        }
    }

    pub async fn identity(&self) -> Result<Identity, ErrMsg> {
        // The lock covers the fetch: a burst at expiration must not fan out
        // into multiple STS calls. Errors never replace the cache.
        let mut cached = self.cache.lock().await;
        if let Some(current) = cached.as_ref() {
            if current.expiry().is_none_or(|t| {
                t.duration_since(SystemTime::now())
                    .is_ok_and(|ttl| ttl > Duration::from_secs(60))
            }) {
                return Ok(current.clone().into());
            }
        }
        let next = self
            .provider
            .provide_credentials()
            .await
            .map_err(|_| "credential refresh failed")?;
        if next.expiry().is_some_and(|t| t <= SystemTime::now())
            || !next
                .access_key_id()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric())
            || !static_value(next.access_key_id())
            || !static_value(next.secret_access_key())
            || next.session_token().is_some_and(|s| !static_value(s))
        {
            return Err("invalid or expired credentials");
        }
        *cached = Some(next.clone());
        Ok(next.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_credential_types::credential_fn::provide_credentials_fn;
    use aws_credential_types::provider::error::CredentialsError;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    const ARN: &str = "arn:aws:iam::000000000000:role/test";

    #[tokio::test]
    async fn refresh_window_errors_and_singleflight() {
        let calls = Arc::new(AtomicUsize::new(0));
        let hits = calls.clone();
        let source = Source::new(provide_credentials_fn(move || {
            let n = hits.fetch_add(1, Ordering::SeqCst);
            async move {
                tokio::task::yield_now().await;
                if n == 1 {
                    return Err(CredentialsError::provider_error("synthetic failure"));
                }
                let ttl = if n == 0 { 30 } else { 7200 };
                Ok(Credentials::new(
                    format!("MOCK{n}"),
                    "synthetic",
                    None,
                    Some(SystemTime::now() + Duration::from_secs(ttl)),
                    "fake",
                ))
            }
        }));
        assert!(source.identity().await.is_ok());
        assert!(source.identity().await.is_err());
        let (a, b) = tokio::join!(source.identity(), source.identity());
        for id in [a, b] {
            assert_eq!(
                id.unwrap().data::<Credentials>().unwrap().access_key_id(),
                "MOCK2"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn real_sts_sdk_uses_only_explicit_source_at_local_fake() {
        use axum::{http::HeaderMap, routing::post, Router};
        assert!(check_role(ARN, "us-east-1").is_ok());
        assert!(check_role(ARN, "cn-north-1").is_err());
        assert!(check_role("https://invalid.invalid/", "us-east-1").is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app=Router::new().route("/",post(|h:HeaderMap, body:String| async move {
            assert!(h["authorization"].to_str().unwrap().contains("Credential=SYNTHETIC/"));
            assert!(body.contains("Action=AssumeRole"));
            assert!(body.contains("headroom-bedrock"));
            r#"<AssumeRoleResponse xmlns="https://sts.amazonaws.com/doc/2011-06-15/"><AssumeRoleResult><Credentials><AccessKeyId>ROTATED</AccessKeyId><SecretAccessKey>synthetic</SecretAccessKey><SessionToken>mock-session</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>"#
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = sts_config("us-east-1")
            .into_builder()
            .endpoint_url(base)
            .http_client(Builder::new().build_http())
            .build();
        let source = Source::assume(
            Credentials::new("SYNTHETIC", "fake", None, None, "mock"),
            ARN,
            config,
        )
        .await;
        let id = source.identity().await.unwrap();
        let cred = id.data::<Credentials>().unwrap();
        assert_eq!(cred.access_key_id(), "ROTATED");
        assert_eq!(cred.session_token(), Some("mock-session"));
        task.abort();
    }
}
