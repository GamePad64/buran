//! Shared core: config, ATIF transcripts, session store, skills, and the
//! LLM wire types. Used by the agent, the hub, and the clients.

pub mod atif;
pub mod config;
pub mod llm_types;
pub mod project;
pub mod session;
pub mod skills;
pub mod store;

pub use llm_types as llm;
