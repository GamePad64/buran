//! `buran-webui` server shell: embedded statics, REST sessions,
//! JSON-RPC-over-WS bridge, and the session-cwd-restricted fs endpoints.
//! The library form exists so tests can drive the router in-process.

pub mod auth;
pub mod fs_server;
pub mod http;
pub mod run;

pub use http::{
    AppState, HubLink, Registry, SessionInfo, handle_rpc_call, handle_rpc_raw, pump_hub_updates,
    router, translate_hub_update,
};
