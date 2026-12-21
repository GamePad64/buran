//! The hub serve/attach/install CLI entries as library functions: the
//! `buran` monolith's `hub` subcommand (ADR 0022) and the deprecated
//! `buran-hub` binary wrapper both run these — one handler, no drift.
//! Never stdout under serve: it is the future ACP/stdio channel (the
//! connectome QR is stderr for the same reason).

use std::path::PathBuf;

use anyhow::Result;

/// `buran-hub serve [--socket <path>] [--connectome]` (and the bare
/// `buran-hub` default): init tracing on stderr, then the socket or
/// connectome serve loop.
pub fn serve(socket: Option<PathBuf>, connectome: bool) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let socket = socket.unwrap_or_else(crate::registry::default_socket_path);
    let runtime = tokio::runtime::Runtime::new()?;
    if connectome {
        #[cfg(feature = "connectome")]
        {
            runtime.block_on(crate::server::run_connectome(&socket))
        }
        #[cfg(not(feature = "connectome"))]
        {
            let _ = connectome;
            runtime.block_on(crate::server::run(&socket))
        }
    } else {
        runtime.block_on(crate::server::run(&socket))
    }
}

/// `buran-hub attach [--socket <path>]`: init tracing on stderr, then the
/// stdio↔socket bridge (stdout is the client's JSON-RPC channel there too).
pub fn attach(socket: Option<PathBuf>) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(crate::attach::run(socket))
}
