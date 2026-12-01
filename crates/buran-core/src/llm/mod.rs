//! Shared LLM wire types (OpenAI-compatible chat structures).

pub mod types;

pub use types::{ChatMessage, ChatRequest, FunctionCall, FunctionType, Role, ToolCallReq, Usage};
