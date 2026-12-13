//! Native v0.46-compatible streaming library. Provider state machines
//! retain generated text and tool arguments by design: applications must
//! cap stream size and discard the state when done. The proxy itself uses
//! only bounded, per-event framing and usage extraction, not a transcript.
pub mod anthropic;
pub mod framing;
pub mod openai_chat;
pub mod openai_responses;

pub use framing::{FramingError, SseEvent, SseFramer};
