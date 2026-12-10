//! Shared buran types: the ATIF v2.0 record model, the OpenAI-compatible
//! wire types, and the session-identity helpers. Pure data — no runtime,
//! no HTTP, no I/O — so any buran crate (store, TUI, future subagent
//! servers) can depend on it without dragging tokio or hclient along.

pub mod atif;
pub mod llm_types;
pub mod session;

pub use llm_types as llm;
