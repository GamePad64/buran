//! The ACP server lifecycle: `serve` on stdio, the HTTP/WebSocket
//! listener (ADR 0010), and the entry points tests and the CLI call.
//!
//! The handlers themselves live in [`super::agent_builder`] (builder and
//! session wiring) and [`super::turn`] (prompt-turn execution).

use agent_client_protocol::Stdio;

use crate::llm::LlmClient;
use crate::llm::LlmError;
use buran_core::config::{Config, ProviderConfig};

pub use super::agent_builder::{agent_builder_with_config, agent_builder_with_factory};

/// Production entry: real serve on stdio. Logs go to stderr AND a daily
/// rolling file under the XDG state dir — stdout is the ACP JSON-RPC
/// channel and must stay clean. The file side survives the process: a
/// session that crashed mid-turn leaves a readable trace for the doctor.
pub fn serve() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::from_default_env();
    let file_log = tracing_appender::rolling::daily(
        buran_core::store::Store::default_root()
            .parent()
            .unwrap_or(&std::env::temp_dir()),
        "buran.log",
    );
    // Stderr copy: the rolling writer only owns the file. The guard is
    // leaked — it must live for the whole process; dropping it would
    // truncate buffered lines.
    let (file_writer, _guard) = tracing_appender::non_blocking(file_log);
    std::mem::forget(_guard);
    // Two layered fmt subscribers — stderr + rolling file — under one
    // registry: a second global `.init()` would silently no-op.
    use tracing_subscriber::prelude::*;
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(tracing_subscriber::fmt::layer().with_writer(file_writer))
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async { serve_with(LlmClient::new).await })
}

/// Injectable serve (tests drive the builder directly; this is the
/// stdio-connected form).
pub async fn serve_with(
    llm_factory: impl Fn(&ProviderConfig) -> Result<LlmClient, LlmError> + Send + Sync + 'static,
) -> anyhow::Result<()> {
    let builder = agent_builder_with_factory(llm_factory).await?;
    builder
        .connect_to(Stdio::new())
        .await
        .map_err(|error| anyhow::anyhow!("ACP connection failed: {error}"))
}

/// Serve with an EXPLICIT config: the subagent path, which pre-filters
/// the MCP registry (`filter_for_subagent`) before this call.
pub async fn serve_with_config(config: buran_core::config::Config) -> anyhow::Result<()> {
    let builder = agent_builder_with_config(config, LlmClient::new).await?;
    builder
        .connect_to(Stdio::new())
        .await
        .map_err(|error| anyhow::anyhow!("ACP connection failed: {error}"))
}

/// `serve --listen <addr>` (ADR 0010): ACP over HTTP/1.1 + WebSocket on
/// `/acp` via the official `agent-client-protocol-http` server stack. No
/// flag = stdio (the FIXED contract); the listener is additive. Each
/// connection gets a fresh builder → its own MCP children; the crate's
/// connection registry is the whole multi-session surface (no
/// orchestrator of our own). Returns the bound address so `:0` callers
/// (tests) learn where it landed; serving runs until the runtime drops.
///
/// The HTTP/2 feature is deliberately off (owner decision, 2026-11-14):
/// one feature line + the `h2` crate brings it when wanted.
pub async fn serve_listen(
    addr: std::net::SocketAddr,
    llm_factory: impl Fn(&ProviderConfig) -> Result<LlmClient, LlmError> + Send + Sync + 'static,
) -> anyhow::Result<std::net::SocketAddr> {
    let config = Config::load(std::env::current_dir().ok().as_deref(), |var| {
        std::env::var(var).ok()
    })?;
    serve_listen_with(addr, config, llm_factory).await
}

/// `serve_listen` with an explicit config (tests inject skills dirs,
/// policies, mock providers). Each connection builds the agent from this
/// one config snapshot: config is read once at listen time, like the
/// stdio path reads it once at startup.
pub async fn serve_listen_with(
    addr: std::net::SocketAddr,
    config: Config,
    llm_factory: impl Fn(&ProviderConfig) -> Result<LlmClient, LlmError> + Send + Sync + 'static,
) -> anyhow::Result<std::net::SocketAddr> {
    // Before any TLS config can be built on this path (the real-HTTP
    // clients this listener serves may build hclient TLS stacks), a rustls
    // provider must be installed — see `ensure_crypto_provider` for why a
    // two-backend workspace panics without it.
    crate::llm::ensure_crypto_provider();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|error| anyhow::anyhow!("bind {addr}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| anyhow::anyhow!("bound addr: {error}"))?;

    // AcpHttpServer calls the factory once per connection; each call
    // re-spawns MCP servers from the shared config, mirroring the
    // per-process isolation of the stdio path. The crate wants a *sync*
    // factory returning the builder, but builder construction awaits MCP
    // server startup — inside axum's worker threads that future is driven
    // with block_in_place + Handle::block_on (legal on the multi-thread
    // runtime serve already requires; panics nowhere else). The block_on
    // here stays sync-on-purpose: the surrounding closure is a sync
    // factory signature, not an async fn.
    let factory = std::sync::Arc::new(llm_factory);
    let router = agent_client_protocol_http::AcpHttpServer::new(move || {
        let factory = factory.clone();
        let config = config.clone();
        let handle = tokio::runtime::Handle::current();
        tokio::task::block_in_place(move || {
            handle
                .block_on(agent_builder_with_config(config, move |p| factory(p)))
                .expect("agent builder construction on connection")
        })
    })
    .into_router();

    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            tracing::error!("ACP HTTP listener failed: {error}");
        }
    });
    Ok(bound)
}

// Re-exports preserved: `super::mod` and the test suite reach these
// through `server::`, as before the split.
#[doc(hidden)]
pub use super::agent_builder::new_session_id_for_test;
