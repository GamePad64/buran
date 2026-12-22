//! buran-hub: the session hub. Owns a registry of attached agent sessions,
//! spawns `buran serve` children on demand, and serves the length-delimited
//! JSON dialect (see `buran_hub_client::framing`) over a unix socket.

pub mod agent;
pub mod attach;
pub mod capabilities;
pub mod catalog;
#[cfg(feature = "connectome")]
pub mod connectome_server;
pub mod install;
pub mod known_peers;
pub mod registry;
pub mod serve_cli;
pub mod server;
pub mod session_mux;
pub mod state_file;
pub mod subagents_mcp;
