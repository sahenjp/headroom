//! Test-only runner for the pinned upstream library, never the port.
//! Build it in a disposable copy of headroomlabs-ai/headroom@af9f752:
//! copy into crates/headroom-proxy/src/bin/vertex_oracle_046.rs, then
//! cargo build --offline --locked -p headroom-proxy --bin vertex_oracle_046.
//! Two loopback ports and optionally the literal live_zone. The upstream library's
//! StaticTokenSource is installed before the router sees its first request.
use headroom_proxy::{
    build_app, inbound_auth::ProxyToken, vertex::StaticTokenSource, AppState, Config,
};
use std::{net::SocketAddr, sync::Arc};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().unwrap().parse().unwrap();
    let target: u16 = args.next().unwrap().parse().unwrap();
    let mode = args.next();
    assert!(matches!(mode.as_deref(), None | Some("live_zone")));
    assert!(port != 0 && target != 0 && port != target && args.next().is_none());
    let upstream = format!("http://127.0.0.1:{target}").parse().unwrap();
    let mut config = Config::for_test(upstream);
    config.enable_bedrock_native = false;
    config.max_body_bytes = 8192;
    config.compression_max_body_bytes = 4096;
    if mode.is_some() {
        config.compression = true;
        config.compression_mode = headroom_proxy::config::CompressionMode::LiveZone;
        config.max_body_bytes = 256 * 1024;
        config.compression_max_body_bytes = 192 * 1024;
    }
    config.proxy_token = ProxyToken::new("listener-example");
    let source = Arc::new(StaticTokenSource::new("fixture-only.vertex-046"));
    let state = AppState::with_token_source(config, source).unwrap();
    let app = build_app(state).into_make_service_with_connect_info::<SocketAddr>();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    axum::serve(listener, app).await.unwrap();
}
