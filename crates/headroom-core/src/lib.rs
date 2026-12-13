//! headroom-core: pure compression transforms and pipeline (no IO).
//!
//! Rust port of the headroom-ai Python package's compression core.

pub mod auth_mode;
pub mod cache_control;
pub mod ccr;
pub mod compaction;
pub mod compression_policy;
pub mod content;
pub mod pipeline;
pub mod sdk;
pub mod tag_protector;
pub mod tokens;
pub mod transforms;

pub use cache_control::compute_frozen_count;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
