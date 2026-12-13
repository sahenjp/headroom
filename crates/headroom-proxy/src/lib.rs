//! headroom-proxy: local LLM optimization proxy.

pub mod bedrock;
pub mod budget;
pub mod compress_request;
pub mod gemini_batch;
mod kompress_native;
pub mod metrics;
pub mod model_router;
pub mod rate_limit;
pub mod responses;
pub mod server;
pub mod session;
pub mod sse;
pub mod streaming;
pub mod upstream;

pub use server::{
    run, serve, serve_listener, serve_listener_with_shutdown, ProxyConfig, ProxyState, SharedState,
};
