//! ACP server: the agent side of the Agent Client Protocol over stdio.

mod agent_builder;
mod permissions;
mod server;
mod turn;

pub use permissions::request_permission;
#[doc(hidden)]
pub use server::new_session_id_for_test;
pub use server::{
    agent_builder_with_config, agent_builder_with_factory, serve, serve_listen, serve_listen_with,
    serve_with, serve_with_config,
};
