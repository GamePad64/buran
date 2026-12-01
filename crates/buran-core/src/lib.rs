//! Shared core: config, ATIF transcripts, session store, skills.
//! Used by the agent, the hub, and the clients.

pub mod atif;
pub mod config;
pub mod llm;
pub mod session;
pub mod skills;
pub mod store;
