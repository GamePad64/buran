//! Library half of `buran-tui`: the headless ACP client (`acp_client`)
//! and the pure UI layer (`ui`). Since the binary consolidation (ADR
//! 0022) this crate is a pure lib — the CLI surface and the terminal
//! driver live in the `buran` monolith's `tui` subcommand. Kept as a
//! lib so integration tests can exercise the client against a fake
//! agent and the rendering on ratatui's offscreen backend, both without
//! a terminal.

pub mod acp_client;
pub mod cli;
pub mod diff;
pub mod hub;
pub mod manager;
pub mod markdown;
pub mod multi;
pub mod overview;
pub mod session_actor;
pub mod sessions;
pub mod theme;
pub mod transport;
pub mod ui;
pub mod view;
