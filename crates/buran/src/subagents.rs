//! `buran subagents` — the thin CLI over the hub's subagent facade
//! (ADR 0019; supersedes ADR 0011's process model, whose
//! spawn-child/wait-child driver this file used to contain).
//!
//! Two modes:
//!
//! - **status** (default): prints whether the hub is running (state
//!   record + socket connect probe — never `kill(pid, 0)`), whether
//!   `[subagents].enabled` is set, the live child list when the hub is
//!   reachable, and the `.mcp.json` registration snippet when the
//!   section is disabled. Stdout is free here (the stdout ban applies
//!   under `serve` and under `--serve`).
//! - **`--serve`**: the MCP-over-stdio facade process itself — the thing
//!   `.mcp.json` points at. It reads the `BURAN_SESSION_ID` env claim —
//!   exported by the HUB into the agent child's environment at spawn
//!   time (the hub owns the spawn, so the hub is the claim's authority;
//!   the claim is then validated hub-side against the registry over
//!   `_buran/subagentsAttach`) — attaches over the hub socket, then
//!   serves the hub's `SubagentsFacade` rmcp handler on THIS process's
//!   stdio. NOTHING but the MCP protocol may reach stdout in this mode.

use buran_hub_client::locator;
use rmcp::service::ServiceExt;

/// Entry: `buran subagents [--serve]`.
pub fn run(config: buran_core::config::Config, serve: bool) -> anyhow::Result<()> {
    if serve {
        return serve_facade();
    }
    status(&config)
}
/// The status view: hub liveness, config state, live children, and the
/// registration snippet when disabled.
fn status(config: &buran_core::config::Config) -> anyhow::Result<()> {
    let record_path = buran_hub::state_file::record_path();
    let record = std::fs::read(&record_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<buran_hub::state_file::HubRecord>(&bytes).ok());
    let live_socket = record.as_ref().and_then(|r| probe_socket(&r.socket).ok());
    let live_socket_display = live_socket.clone();

    match live_socket_display {
        Some(socket) => println!("hub: running at {socket}"),
        None => println!("hub: not running"),
    }
    if config.subagents.enabled {
        println!(
            "subagents: enabled (max_children = {}, timeout_secs = {})",
            config.subagents.max_children, config.subagents.timeout_secs
        );
    } else {
        println!("subagents: disabled");
        println!("enable in config.toml:");
        println!();
        println!("[subagents]");
        println!("enabled = true");
        println!("max_children = {}", config.subagents.max_children);
        println!("timeout_secs = {}", config.subagents.timeout_secs);
        println!();
    }
    println!("register the facade in .mcp.json:");
    println!();
    println!(
        r#"{{"buran-subagents": {{"command": "buran", "args": ["tool", "subagents", "--serve"]}}}}"#
    );

    if let Some(socket) = live_socket {
        match list_children(std::path::Path::new(&socket)) {
            Ok(children) if children.is_empty() => println!("children: none"),
            Ok(children) => {
                println!("children:");
                for child in children {
                    println!(
                        "  {}\t{}\t{}",
                        child["id"].as_str().unwrap_or("?"),
                        child["state"],
                        child["cwd"].as_str().unwrap_or("?")
                    );
                }
            }
            Err(e) => println!("children: unavailable ({e})"),
        }
    }
    Ok(())
}

/// The socket connect probe (the locator's liveness rule): a socket that
/// accepts counts as alive; no signals are ever sent.
fn probe_socket(socket: &str) -> Result<String, std::io::Error> {
    std::os::unix::net::UnixStream::connect(socket)?;
    Ok(socket.to_string())
}

/// The live child list: `initialize` + `_buran/hubListSessions` over the
/// hub socket (the catalog mirror — the status view runs outside any
/// session, so there is no caller id to claim), filtered to `subagent_of`
/// rows.
fn list_children(socket: &std::path::Path) -> anyhow::Result<Vec<serde_json::Value>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let mut conn = buran_hub_client::transport::SocketConnection::connect_unix(socket)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        conn.send(buran_hub_client::protocol::HubRequest::Initialize {
            protocol_version: 1,
            client_capabilities: serde_json::json!({}),
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        // Attach the claimed session — the status view runs OUTSIDE the
        // agent's env claim, so there is nothing to claim; the attach
        // answer is only read for shape. The child list itself comes
        // from the catalog mirror, which needs no caller identity.
        let sessions = conn
            .send(buran_hub_client::protocol::HubRequest::ListSessions)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let rows = sessions
            .get("sessions")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(rows
            .into_iter()
            .filter(|row| row.get("subagent_of").is_some())
            .collect())
    })
}

/// The `--serve` mode: env claim → hub attach → rmcp facade over stdio.
fn serve_facade() -> anyhow::Result<()> {
    let claimed = std::env::var("BURAN_SESSION_ID").map_err(|_| {
        anyhow::anyhow!(
            "BURAN_SESSION_ID is not set: the subagents facade must run as an MCP server \
             inside a hub-spawned agent session (register `buran subagents --serve` in \
             .mcp.json; the HUB exports BURAN_SESSION_ID=<hub session id> into the \
             spawned agent child's environment at spawn time — a facade registered \
             outside a hub-spawned session must set that env var itself in its \
             .mcp.json `env` block)"
        )
    })?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        // Attach first (a plain framed round-trip on the located socket):
        // the hub validates the claim and answers the depth-aware tool
        // list; failure here is honest and non-zero — never a facade
        // serving the wrong caller.
        let socket = locator::resolve_socket(None)
            .await
            .map_err(|e| anyhow::anyhow!("no hub to attach to: {e}"))?
            .0;
        let mut conn = buran_hub_client::transport::SocketConnection::connect_unix(&socket)
            .await
            .map_err(|e| anyhow::anyhow!("hub socket {} refused: {e}", socket.display()))?;
        conn.send(buran_hub_client::protocol::HubRequest::Initialize {
            protocol_version: 1,
            client_capabilities: serde_json::json!({}),
        })
        .await
        .map_err(|e| anyhow::anyhow!("hub initialize failed: {e}"))?;
        let attach = conn
            .send_raw(
                "_buran/subagentsAttach",
                serde_json::json!({
                    "sessionId": claimed,
                }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("subagents attach failed: {e}"))?;
        let depth2 = attach
            .get("tools")
            .and_then(|t| t.as_array())
            .map(|tools| !tools.iter().any(|t| t.as_str() == Some("spawn")))
            .unwrap_or(true);
        tracing::info!(?depth2, "subagents facade attached; serving MCP over stdio");
        // The facade itself is the hub's in-process handler: the tools
        // run against the hub's registry/mux, the stdio transport is
        // THIS process. From here on, stdout is the MCP channel only.
        let endpoints = buran_hub::subagents_mcp::HubEndpoints::from_env_cwd()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        // STANDALONE: tool calls are refused by the facade (the endpoints
        // here are placeholders — see HubEndpoints::from_env_cwd); the
        // attach round-trip above already validated the caller and depth.
        let facade = buran_hub::subagents_mcp::SubagentsFacade::attach_standalone(
            endpoints, claimed, !depth2,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        let stdio = rmcp::transport::async_rw::AsyncRwTransport::new_server(
            tokio::io::stdin(),
            tokio::io::stdout(),
        );
        let service = facade.serve(stdio).await?;
        service
            .waiting()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    })
}
