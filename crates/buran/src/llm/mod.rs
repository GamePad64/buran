//! LLM access: OpenAI-compatible chat completions over hclient SSE, plus
//! the agent loop that drives tools and permissions.

pub mod client;
pub mod diff_watch;
pub mod loop_;

pub use buran_core::llm as types;
pub use buran_core::llm_types::RequestParams;
pub use client::{ChatEvent, ChatStream, LlmClient, LlmError, ensure_crypto_provider};
