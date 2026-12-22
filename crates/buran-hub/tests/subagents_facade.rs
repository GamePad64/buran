//! Subagents facade tests (ADR 0019): attach handshake caller validation
//! against the registry, the `list` tool's mirror, (Task 2) `spawn` —
//! the child as a live hub session with the depth-≤-2 rule and the
//! `max_children` cap, (Task 3) `send`, and (Task 4) `wait` — the
//! turn-completion marker on the session pump plus Dead-from-transcript.
//!
//! In-process fixture, no sockets: `attach`/`spawn` talk to
//! `RegistryHandle` directly (that IS the validation surface), and the
//! spawned children run a canned fake-agent script (the agent.rs unit
//! tests' pattern — no real `buran` binary needed; the handshake is the
//! only thing a spawn test must prove). The e2e.rs harness (real hub +
//! real children) covers the wire path and is not extractable as
//! `mod common`.

use std::sync::Arc;

use buran_hub::capabilities::Delegator;
use buran_hub::registry::{Registry, SessionEntry, SessionState};
use buran_hub::subagents_mcp::{HubEndpoints, SubagentsFacade};

/// Canned ACP agent: answers `initialize` and `session/new`, parks on
/// reads (a spawned child must stay alive; the process is reaped when the
/// test's registry/mux drop tears the connection down). Same shape as
/// `agent.rs`'s `fake_agent_script`.
const FAKE_AGENT: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"fake-child"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      # Stream a chunk notification BEFORE the response (the same order
      # a real agent produces), then end the turn.
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake-child","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"the word"}}}}\n'
      printf '{"jsonrpc":"2.0","id":"%s","result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

/// A minimal in-process hub: empty registry + unattached mux + default
/// config with the `[subagents]` section turned on (the default `Config`
/// load would leave it disabled — opt-in by design, ADR 0011). The
/// facade's spawn path spawns real children from `agent_bin`, so tests
/// point it at the canned fake-agent script (shell command, as the
/// spawn path shell-splits it).
async fn hub_with(agent_bin: &str) -> HubEndpoints {
    let mut config = buran_core::config::Config::load(None, |_| None).expect("default config");
    config.subagents.enabled = true;
    HubEndpoints {
        registry: Registry::new().handle(),
        mux: buran_hub::session_mux::SessionMux::unattached(),
        config,
        delegator: Arc::new(Delegator::new()),
        bundled_fs_fallback: false,
        agent_bin: agent_bin.to_string(),
        id_source: Arc::new(std::sync::Mutex::new(0)),
        spawn_lock: Arc::new(tokio::sync::Mutex::new(())),
    }
}

async fn hub() -> HubEndpoints {
    // The spawner shell-splits `agent_bin`, so the script rides inside a
    // quoted `bash -c` (the agent.rs unit tests' exact wrapping).
    let quoted = FAKE_AGENT.replace('\'', r#"'\''"#);
    hub_with(&format!("bash -c '{quoted}'")).await
}

/// A fresh throwaway directory (XDG_STATE_HOME override target). Tests
/// must run serially against the process-global env var, so no
/// `#[serial]` here — instead each Dead-transcript test seeds its own
/// dir and re-points the env immediately before the facade call reads
/// the store; within one test the env is set exactly once, and the
/// happy-path spawn test never reads the store at all.
fn tempdir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "buran-subagents-test-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn now_nanos() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos()
}

fn entry(id: &str, state: SessionState) -> SessionEntry {
    SessionEntry {
        id: id.to_string(),
        store_id: None,
        cwd: ".".to_string(),
        agent_bin: "buran serve --acp".to_string(),
        state,
        subagent_of: None,
    }
}

/// An entry marked as a child of `parent` (the depth check's input: a
/// caller whose own entry is itself a subagent must not spawn).
fn child_entry(id: &str, state: SessionState, parent: &str) -> SessionEntry {
    SessionEntry {
        subagent_of: Some(parent.to_string()),
        ..entry(id, state)
    }
}

#[tokio::test]
async fn spawn_creates_live_session_and_returns_id() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub.clone(), "parent".to_string())
        .await
        .unwrap();
    let id = facade
        .spawn("do a thing".to_string(), None, None)
        .await
        .unwrap();
    let e = hub.registry.get(&id).await.expect("spawned entry");
    assert_eq!(e.state, SessionState::Live);
    // The child carries the lineage marker (the runtime authority for
    // the depth rule and the cap's counting).
    assert_eq!(e.subagent_of.as_deref(), Some("parent"));
}

#[tokio::test]
async fn spawn_from_child_rejected_depth() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    hub.registry
        .upsert(child_entry("child", SessionState::Live, "parent"))
        .await;
    let facade = SubagentsFacade::attach(hub, "child".to_string())
        .await
        .unwrap();
    let err = match facade.spawn("x".to_string(), None, None).await {
        Ok(id) => panic!("spawn from a child must fail, got {id}"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("depth"), "got: {err}");
}

#[tokio::test]
async fn spawn_enforces_max_children() {
    let mut hub = hub().await;
    hub.config.subagents.max_children = 1;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub.clone(), "parent".to_string())
        .await
        .unwrap();
    facade
        .spawn("a".to_string(), None, None)
        .await
        .expect("first spawn under the cap");
    // The first child is Live and counts; second spawn hits the cap.
    let err = match facade.spawn("b".to_string(), None, None).await {
        Ok(id) => panic!("spawn over max_children must fail, got {id}"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("max_children"), "got: {err}");
}

#[tokio::test]
async fn spawn_rejects_model_override_in_v1() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let err = match facade
        .spawn("x".to_string(), None, Some("mock/big".to_string()))
        .await
    {
        Ok(id) => panic!("model override must be rejected honestly, got {id}"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("model override not supported"),
        "got: {err}"
    );
}

/// Regression (review round 2, Important): the cap lock must be
/// HUB-GLOBAL (on the shared `HubEndpoints`), not per-facade — two
/// callers attach DISTINCT facades over the SAME endpoints, so with
/// `max_children = 1` exactly one more spawn can succeed. True
/// concurrent racing is not deterministically expressible with real
/// child spawns, so the strongest fixture-expressible form is
/// exercised: two facades, sequential spawns, second must hit the cap —
/// which fails if either facade carried its own lock AND fails to fail
/// if the count itself were per-facade. The lock sharing is additionally
/// asserted structurally (both facades' endpoints clone one Arc).
#[tokio::test]
async fn cap_lock_is_shared_across_facades() {
    let mut hub = hub().await;
    hub.config.subagents.max_children = 1;
    hub.registry
        .upsert(entry("caller-a", SessionState::Live))
        .await;
    hub.registry
        .upsert(entry("caller-b", SessionState::Live))
        .await;
    let facade_a = SubagentsFacade::attach(hub.clone(), "caller-a".to_string())
        .await
        .unwrap();
    let facade_b = SubagentsFacade::attach(hub.clone(), "caller-b".to_string())
        .await
        .unwrap();
    // Structural: the two facades share one endpoints bundle (one lock).
    assert!(
        Arc::ptr_eq(
            &facade_a.endpoints.spawn_lock,
            &facade_b.endpoints.spawn_lock
        ),
        "spawn_lock must be one Arc shared by every facade over these endpoints"
    );
    facade_a
        .spawn("a".to_string(), None, None)
        .await
        .expect("first caller's spawn under the cap");
    let err = match facade_b.spawn("b".to_string(), None, None).await {
        Ok(id) => panic!("second caller's spawn must hit the cap, got {id}"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("max_children"), "got: {err}");
}

#[tokio::test]
async fn send_to_self_rejected() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let err = match facade.send("parent".to_string(), "hi".to_string()).await {
        Ok(()) => panic!("send to own session must fail (deadlock guard)"),
        Err(e) => e,
    };
    assert!(err.contains("own session"), "got: {err}");
}

#[tokio::test]
async fn send_unknown_session_is_clear_error() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let err = match facade.send("ghost".to_string(), "hi".to_string()).await {
        Ok(()) => panic!("send to an unknown session must fail"),
        Err(e) => e,
    };
    assert!(err.contains("unknown session"), "got: {err}");
}

#[tokio::test]
async fn send_rejects_not_live_session() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    hub.registry
        .upsert(entry(
            "dead-s",
            SessionState::Dead {
                reason: "exited".to_string(),
            },
        ))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let err = match facade.send("dead-s".to_string(), "hi".to_string()).await {
        Ok(()) => panic!("send to a Dead session must fail"),
        Err(e) => e,
    };
    assert!(err.contains("not live"), "got: {err}");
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

// ---- Task 4: `wait` ----

/// Append one user step and one agent step carrying `text` (the shape
/// `atif::emit::message_event` writes for a `ChatMessage`, folded back
/// by `fold_history` on the reader side) into a fresh transcript under
/// `dir`, returning the store id.
fn seed_transcript(dir: &std::path::Path, text: &str) -> String {
    let store = buran_core::store::Store::new(dir);
    let mut file = store
        .create(buran_core::session::SessionHead {
            model: "mock-model".into(),
            provider: "mock".into(),
            started_at: buran_core::store::timestamp_now(),
            cwd: std::env::current_dir().unwrap_or_default(),
            forked_from: None,
            subagent_of: None,
            project_id: None,
        })
        .expect("create transcript");
    let id = file.id().to_string();
    file.append(&buran_core::atif::emit::message_event(
        &id,
        &buran_core::llm::ChatMessage::user("go"),
    ))
    .expect("append user step");
    file.append(&buran_core::atif::emit::message_event(
        &id,
        &buran_core::llm::ChatMessage::assistant(text),
    ))
    .expect("append agent step");
    id
}

/// Like `FAKE_AGENT`, but the prompt arm DELAYS before answering and
/// emits a SECOND chunk after the response: the first chunk proves the
/// subscription raced the turn correctly, the tail chunk (sent during
/// the completion task's 300 ms straggler hold, before the watch
/// generation bump) proves `wait`'s post-marker drain recovers chunks
/// that were still buffered when the marker fired.
const FAKE_AGENT_TAIL: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":"\([^"]*\)".*/\1/')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"protocolVersion":1,"agentCapabilities":{},"authMethods":[]}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":"%s","result":{"sessionId":"fake-child"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      # Delay BEFORE responding: `wait` must be subscribed by then.
      sleep 0.4
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake-child","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"the word"}}}}\n'
      printf '{"jsonrpc":"2.0","id":"%s","result":{"stopReason":"end_turn"}}\n' "$id"
      # Tail chunk inside the 300 ms completion hold: buffered when the
      # marker fires, recovered by the drain.
      sleep 0.15
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake-child","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":" plus tail"}}}}\n'
      ;;
  esac
done
"#;

#[tokio::test]
async fn wait_drains_tail_chunk_buffered_at_marker() {
    let quoted = FAKE_AGENT_TAIL.replace('\'', r#"'\''"#);
    let hub = hub_with(&format!("bash -c '{quoted}'")).await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let id = facade
        .spawn("say the word".to_string(), None, None)
        .await
        .unwrap();
    let text = facade.wait(id, Some(10)).await.expect("wait succeeds");
    assert_eq!(text, "the word plus tail");
}

#[tokio::test]
async fn wait_returns_final_text_after_turn() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let id = facade
        .spawn("say the word".to_string(), None, None)
        .await
        .unwrap();
    let text = facade.wait(id, Some(10)).await.expect("wait succeeds");
    assert_eq!(text, "the word");
}

#[tokio::test]
async fn wait_on_dead_child_reads_transcript() {
    let hub = hub().await;
    // `Store::default_root()` resolves XDG_STATE_HOME per env; point it
    // at a fresh dir and seed the transcript there.
    let state_dir = tempdir();
    // SAFETY: nextest runs each test in its own process, so no other
    // test's threads observe this write (the standard caveat does not
    // apply); in-process env is the same resolution the real child
    // agents inherit (`Store::default_root()`).
    unsafe { std::env::set_var("XDG_STATE_HOME", &state_dir) };
    let store_dir = state_dir.join("buran/sessions");
    let store_id = seed_transcript(&store_dir, "done long ago");
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    hub.registry
        .upsert(child_entry(
            "dead-child",
            SessionState::Dead {
                reason: "exited".into(),
            },
            "parent",
        ))
        .await;
    // Stamp the store id so `wait` knows which transcript to read (the
    // spawn path does the same stamping from the handshake link).
    let mut e = hub.registry.get("dead-child").await.unwrap();
    e.store_id = Some(store_id);
    hub.registry.upsert(e).await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let text = facade
        .wait("dead-child".to_string(), None)
        .await
        .expect("dead transcript resolves");
    assert_eq!(text, "done long ago");
}

#[tokio::test]
async fn wait_on_ancestor_rejected() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    hub.registry
        .upsert(child_entry("child", SessionState::Live, "parent"))
        .await;
    let facade = SubagentsFacade::attach(hub, "child".to_string())
        .await
        .unwrap();
    let err = match facade.wait("parent".to_string(), None).await {
        Ok(t) => panic!("waiting on an ancestor must fail, got {t}"),
        Err(e) => e,
    };
    assert!(
        err.contains("ancestor") || err.contains("own session"),
        "got: {err}"
    );
}

#[tokio::test]
async fn wait_dead_without_transcript_errors_honestly() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    hub.registry
        .upsert(child_entry(
            "gone",
            SessionState::Dead {
                reason: "spawn failed".into(),
            },
            "parent",
        ))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let err = match facade.wait("gone".to_string(), None).await {
        Ok(t) => panic!("a Dead child with no transcript must fail, got {t}"),
        Err(e) => e,
    };
    assert!(err.contains("no transcript"), "got: {err}");
}

/// Depth-2 honesty (Task 5): a facade attached with `advertise_spawn =
/// false` (the depth-2 child's attach) hides `spawn` from the tool list,
/// while the full attach lists it. Tool names come from the
/// `#[tool_handler]` router's `list_all`.
#[tokio::test]
async fn depth2_facade_hides_spawn_from_the_tool_list() {
    let hub = hub().await;
    hub.registry
        .upsert(child_entry("child", SessionState::Live, "parent"))
        .await;
    let full = SubagentsFacade::attach(hub.clone(), "child".to_string())
        .await
        .unwrap();
    let full_names: Vec<String> = full
        .tool_list_names()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(full_names.contains(&"spawn".to_string()), "{full_names:?}");

    let withheld = SubagentsFacade::attach_depth_aware(hub, "child".to_string(), false)
        .await
        .unwrap();
    let withheld_names: Vec<String> = withheld
        .tool_list_names()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(
        !withheld_names.contains(&"spawn".to_string()),
        "spawn must be withheld: {withheld_names:?}"
    );
    assert!(withheld_names.contains(&"list".to_string()));
    assert!(withheld_names.contains(&"send".to_string()));
    assert!(withheld_names.contains(&"wait".to_string()));
}

/// Standalone refusal (review round 1, Critical): a facade attached via
/// `attach_standalone` (the `buran subagents --serve` shape) validates
/// the caller but refuses EVERY tool call — its endpoints are
/// placeholders, so a wrong-but-silent answer is the dishonest outcome
/// this guard exists to prevent.
#[tokio::test]
async fn standalone_facade_refuses_tool_calls_honestly() {
    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach_standalone(hub, "parent".to_string(), true)
        .await
        .unwrap();
    // rmcp's Peer is not constructible outside the crate; get one via
    // serve_directly over an in-process duplex (the RunningService
    // derefs to the Peer), then issue a client-side tools/call against
    // the standalone facade — the FULL wire path, not a hand-built
    // context.
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (server_r, server_w) = tokio::io::split(server_io);
    let _running = rmcp::service::serve_directly(facade, (server_r, server_w), None);
    let (client_r, client_w) = tokio::io::split(client_io);

    let client = rmcp::serve_client((), (client_r, client_w)).await.unwrap();
    // The refusal must come through as an ERROR TOOL RESULT (the model
    // reads it), not a protocol error.
    let result = client
        .peer()
        .call_tool(rmcp::model::CallToolRequestParams::new("list"))
        .await
        .expect("the refusal is a tool result, not a transport failure");
    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("socket bridge"),
        "the refusal must name the pending bridge: {text}"
    );
}

/// Transcript marking (review round 1, Important; final-fix C1): a
/// facade spawn's FALLBACK stamp marks the child's transcript head with
/// `subagent_of = <hub parent id>` — the durable parent record that
/// survives hub restarts and shows in `buran sessions`. The primary
/// mark is the child's own birth-time write (it receives
/// `--subagent-of` at spawn; the production ordering is pinned in
/// `buran-core/tests/store_lock.rs`); this fixture's fake agent never
/// opens a transcript, so what this test actually exercises is the
/// hub-side fallback rewrite on an unmarked, uncontended head — exactly
/// the old-binary/foreign-agent_bin case the fallback exists for.
#[tokio::test]
async fn spawn_stamps_subagent_of_into_the_transcript_head() {
    // `Store::default_root()` resolves XDG_STATE_HOME; point it at a
    // fresh dir so the stamped head is read back from exactly the file
    // the hub wrote. SAFETY: nextest runs each test in its own process
    // (the file's existing precedent).
    let state_dir = tempdir();
    unsafe { std::env::set_var("XDG_STATE_HOME", &state_dir) };
    // The fake agent never writes a real transcript, so seed one under
    // the id its `session/new` answer yields ("fake-child") — the head
    // the hub's stamp must rewrite. BEFORE the spawn: the stamp runs
    // inside spawn, right after the child handshake.
    let store_root = state_dir.join("buran/sessions");
    let seeded = seed_transcript(&store_root, "seed");
    std::fs::rename(
        store_root.join(format!("{seeded}.atif-e.jsonl")),
        store_root.join("fake-child.atif-e.jsonl"),
    )
    .expect("rename seeded transcript to the fake agent's id");

    let hub = hub().await;
    hub.registry
        .upsert(entry("parent", SessionState::Live))
        .await;
    let facade = SubagentsFacade::attach(hub, "parent".to_string())
        .await
        .unwrap();
    let _child = facade
        .spawn("say the word".to_string(), None, None)
        .await
        .unwrap();

    let store = buran_core::store::Store::new(buran_core::store::Store::default_root());
    let head = store
        .head("fake-child")
        .expect("the child's transcript exists");
    assert_eq!(
        head.subagent_of.as_deref(),
        Some("parent"),
        "the head marker records the hub parent id"
    );
}
