//! `buran-webui` server shell: embedded statics, REST sessions, WS
//! envelope bridge, and the session-cwd-restricted fs endpoints. The
//! library form exists so tests can drive the router in-process.

pub mod auth;
pub mod fs_server;
pub mod http;

pub use http::{
    AppState, InEnvelope, OutEnvelope, Registry, SessionInfo, pump_hub_updates, router,
    translate_hub_update,
};
