//! Subagents facade skeleton tests (ADR 0019, Task 1): attach handshake
//! caller validation against the registry, and the `list` tool's mirror.
//!
//! In-process fixture, no sockets and no agent children: `attach` talks to
//! `RegistryHandle` directly (that IS the validation surface); the e2e.rs
//! harness (real hub + real children) covers the wire path and is not
//! extractable as `mod common`.

use buran_hub::registry::{Registry, SessionEntry, SessionState};
use buran_hub::subagents_mcp::{HubEndpoints, SubagentsFacade};

/// A minimal in-process hub: empty registry + unattached mux + default
/// config with the `[subagents]` section turned on (the default `Config`
/// load would leave it disabled — opt-in by design, ADR 0011).
async fn hub() -> HubEndpoints {
    let mut config = buran_core::config::Config::load(None, |_| None).expect("default config");
    config.subagents.enabled = true;
    HubEndpoints {
        registry: Registry::new().handle(),
        mux: buran_hub::session_mux::SessionMux::unattached(),
        config,
    }
}

fn entry(id: &str, state: SessionState) -> SessionEntry {
    SessionEntry {
        id: id.to_string(),
        store_id: None,
        cwd: ".".to_string(),
        agent_bin: "buran serve --acp".to_string(),
        state,
    }
}

#[tokio::test]
async fn attach_rejects_unknown_session() {
    let hub = hub().await;
    let err = match SubagentsFacade::attach(hub, "no-such-id".to_string()).await {
        Err(e) => e,
        Ok(_) => panic!("attach with an unknown session must fail"),
    };
    assert!(err.to_string().contains("unknown session"), "{err}");
}

#[tokio::test]
async fn attach_rejects_dead_session() {
    let hub = hub().await;
    hub.registry
        .upsert(entry(
            "s1",
            SessionState::Dead {
                reason: "agent process exited".to_string(),
            },
        ))
        .await;
    let err = match SubagentsFacade::attach(hub, "s1".to_string()).await {
        Err(e) => e,
        Ok(_) => panic!("attach on a Dead session must fail"),
    };
    assert!(err.to_string().contains("not live"), "{err}");
}

#[tokio::test]
async fn attach_rejects_disabled_config() {
    let mut hub = hub().await;
    hub.config.subagents.enabled = false;
    hub.registry.upsert(entry("s1", SessionState::Live)).await;
    let err = match SubagentsFacade::attach(hub, "s1".to_string()).await {
        Err(e) => e,
        Ok(_) => panic!("attach with subagents disabled must fail"),
    };
    assert!(err.to_string().contains("disabled"), "{err}");
}

#[tokio::test]
async fn list_mirrors_registry() {
    let hub = hub().await;
    hub.registry.upsert(entry("s1", SessionState::Live)).await;
    hub.registry.upsert(entry("s2", SessionState::Live)).await;
    let facade = SubagentsFacade::attach(hub, "s1".to_string())
        .await
        .unwrap();
    let mut ids: Vec<String> = facade.list().await.into_iter().map(|e| e.id).collect();
    ids.sort();
    assert_eq!(ids, vec!["s1".to_string(), "s2".to_string()]);
}
