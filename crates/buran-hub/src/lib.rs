//! buran-hub: the session hub. Owns a registry of attached agent sessions,
//! spawns `buran serve` children on demand, and serves the length-delimited
//! JSON dialect (see `buran_hub_client::framing`) over a unix socket.

pub mod agent;
pub mod attach;
pub mod capabilities;
pub mod install;
pub mod registry;
pub mod server;
pub mod session_mux;
pub mod state_file;
