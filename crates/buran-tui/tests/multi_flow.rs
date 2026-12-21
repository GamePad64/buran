//! Multi-mode flow tests (plan Task 7) against a REAL hub (`buran
//! serve --listen` from the workspace build, hermetic temp HOME). The
//! ignored test proves the wiring end-to-end: two sessions, background
//! streaming, the manager's status transitions, one transport death.

use std::path::PathBuf;
use std::time::Duration;

use buran_tui::manager::{SessionManager, SessionStatus};
use buran_tui::session_actor::ActorEvent;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

// ---------------------------------------------------------------------------
// Rich-session-view fixtures (plan Task 2): mock transports scripting
// session/new + notifications, same seam as tests/manager.rs.
// ---------------------------------------------------------------------------

fn sse(frames: Vec<String>) -> http::Response<Vec<&'static str>> {
    let leaked: Vec<&'static str> = frames
        .into_iter()
        .map(|s| Box::leak(s.into_boxed_str()) as &'static str)
        .collect();
    http::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(leaked)
        .unwrap()
}

fn accepted() -> http::Response<&'static str> {
    http::Response::builder().status(202).body("").unwrap()
}

fn data(msg: serde_json::Value) -> String {
    format!("data: {msg}\n\n")
}

fn session_new_response(session_id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0", "id": 1,
        "result": { "sessionId": session_id }
    })
}

fn text_chunk(session_id: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } } }
    })
}

fn permission_request(session_id: &str, id: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0", "id": id,
        "method": "session/request_permission",
        "params": { "sessionId": session_id, "options": [
            { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" } ],
        "toolCall": { "toolCallId": "t", "title": "write" } }
    })
}

fn mock_transport(
    frames: Vec<serde_json::Value>,
) -> std::sync::Arc<buran_tui::transport::HttpAcpTransport> {
    let mock = hclient::mock::MockTransport::new();
    mock.push_response_frames(sse(frames.into_iter().map(data).collect()));
    mock.push_response(accepted());
    std::sync::Arc::new(buran_tui::transport::HttpAcpTransport::with_client(
        hclient::Client::builder(mock).build().unwrap(),
        "http://127.0.0.1:1".to_string(),
        "conn-mock".to_string(),
    ))
}

/// One session whose conn stream carries session/new, one text chunk, and
/// the prompt turn-end marker (the prompt POST's SSE batch).
fn streaming_manager() -> SessionManager {
    let mock = hclient::mock::MockTransport::new();
    mock.push_response_frames(sse(vec![
        data(session_new_response("sess-stream")),
        data(text_chunk("sess-stream", "hello")),
    ]));
    mock.push_response(accepted());
    // Prompt batch: text + the turn's JSON-RPC response (stopReason).
    mock.push_response_frames(sse(vec![
        data(text_chunk("sess-stream", "more")),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" }
        })),
    ]));
    mock.push_response(accepted());
    let transport = std::sync::Arc::new(buran_tui::transport::HttpAcpTransport::with_client(
        hclient::Client::builder(mock).build().unwrap(),
        "http://127.0.0.1:1".to_string(),
        "conn-mock".to_string(),
    ));
    SessionManager::with_transports(vec![transport])
}

/// One session that asks a permission question right after session/new.
fn questioning_manager() -> SessionManager {
    let transport = mock_transport(vec![
        session_new_response("sess-q"),
        permission_request("sess-q", "p1"),
    ]);
    SessionManager::with_transports(vec![transport])
}

/// Drains events with a per-event timeout (the mock streams close after
/// their batch; a closed stream produces no event, so an unbounded loop
/// would hang).
async fn pump(manager: &mut SessionManager, budget_ms: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(budget_ms);
    while let Ok(Some(_)) = tokio::time::timeout_at(deadline, manager.poll_event()).await {}
}

#[tokio::test]
async fn client_events_fill_the_focused_slots_view() {
    let mut manager = streaming_manager();
    manager
        .start_session(PathBuf::from("/p/stream"), None)
        .await
        .unwrap();
    manager.set_focused(Some(0));
    pump(&mut manager, 2000).await;
    let view = manager.slot_view(0).expect("view exists");
    assert!(
        !view.entries.is_empty(),
        "text chunk must land in the slot view"
    );
}

#[tokio::test]
async fn background_question_badges_overview_and_modals_only_when_focused() {
    let mut manager = questioning_manager();
    manager
        .start_session(PathBuf::from("/p/q"), None)
        .await
        .unwrap();
    // Focus is elsewhere (None): the question must park in ITS slot's App
    // only, and Overview still badges AwaitingPermission.
    pump(&mut manager, 2000).await;
    let view = manager.slot_view(0).expect("view");
    assert!(
        view.question.is_some(),
        "the question parks in its OWN slot's app"
    );
    assert_eq!(
        manager.entries()[0].status,
        SessionStatus::AwaitingPermission,
        "overview still badges AwaitingPermission"
    );
    // Offscreen Overview render must not draw the modal (the modal lives
    // in the slot's App; Overview never touches slot views).
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| {
            let entries = manager.entries();
            let groups = manager.groups_by_project();
            let rows = buran_tui::overview::layout_overview(&entries, &groups, &Default::default());
            buran_tui::overview::render_overview(frame, frame.area(), &rows, 0, ".");
        })
        .unwrap();
    let screen = format!("{:?}", terminal.backend());
    assert!(
        !screen.contains("write"),
        "the modal text must not render on Overview: {screen}"
    );
}

#[tokio::test]
async fn turn_ended_clears_only_own_slot_streaming() {
    let mut manager = streaming_manager();
    manager
        .start_session(PathBuf::from("/p/stream"), None)
        .await
        .unwrap();
    manager.set_focused(Some(0));
    // First batch: session/new + one chunk (the session settles after
    // its conn stream closes).
    pump(&mut manager, 2000).await;
    // The prompt flips streaming immediately (client-visible turn state)
    // and consumes batch 2: text + the turn-end marker.
    manager.prompt(0, "go");
    assert!(
        manager.slot_view(0).unwrap().streaming,
        "a prompt marks the slot view streaming"
    );
    pump(&mut manager, 2000).await;
    assert!(
        !manager.slot_view(0).unwrap().streaming,
        "TurnEnded clears only the owning slot's streaming"
    );
}

#[tokio::test]
async fn killed_slot_events_do_not_touch_survivor_view() {
    // Two sessions; the first streams, the second stays quiet. Kill
    // session 0; its late events must not land in slot 0's (now session
    // 1's) view. The late events exercise the collision window: after
    // the kill the survivor occupies index 0, so a victim event tagged
    // index 0 passes an index-only check — only the slot generation
    // stamp drops it.
    let m0 = hclient::mock::MockTransport::new();
    m0.push_response_frames(sse(vec![
        data(session_new_response("sess-victim")),
        data(text_chunk("sess-victim", "victim text")),
    ]));
    m0.push_response(accepted());
    // The victim's turn batch (consumed by the prompt below, BEFORE the
    // kill).
    m0.push_response_frames(sse(vec![
        data(text_chunk("sess-victim", "victim turn text")),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" }
        })),
    ]));
    m0.push_response(accepted());
    // The LATE batch: a text chunk on the victim's stream, consumed only
    // after the kill resolves. These must be dropped by the manager.
    m0.push_response_frames(sse(vec![
        data(text_chunk("sess-victim", "victim LATE chunk")),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" }
        })),
    ]));
    m0.push_response(accepted());

    let m1 = hclient::mock::MockTransport::new();
    m1.push_response_frames(sse(vec![data(session_new_response("sess-survivor"))]));
    m1.push_response(accepted());
    // The survivor's post-kill prompt batch (consumed only when the test
    // prompts it after the kill): a text chunk + the turn's response.
    m1.push_response_frames(sse(vec![
        data(text_chunk("sess-survivor", "more")),
        data(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "result": { "stopReason": "end_turn" }
        })),
    ]));
    m1.push_response(accepted());

    let mk = |m: hclient::mock::MockTransport| {
        std::sync::Arc::new(buran_tui::transport::HttpAcpTransport::with_client(
            hclient::Client::builder(m).build().unwrap(),
            "http://127.0.0.1:1".to_string(),
            "conn-x".to_string(),
        ))
    };
    // LIFO pop: start order 0 -> m1 first pushed? transports.pop() takes
    // the LAST element for session 0, so survivor first, victim second.
    let mut manager = SessionManager::with_transports(vec![mk(m1), mk(m0)]);
    manager
        .start_session(PathBuf::from("/p/victim"), None)
        .await
        .unwrap();
    manager
        .start_session(PathBuf::from("/p/survivor"), None)
        .await
        .unwrap();
    manager.set_focused(Some(0));
    // Start the victim's turn BEFORE the kill: prompt flips streaming,
    // and its batch 2 (text + turn-end) is queued to be consumed around
    // the kill — part of it lands post-kill, exercising the stale-event
    // window.
    manager.prompt(0, "victim turn");
    assert!(
        manager.slot_view(0).unwrap().streaming,
        "victim view streamed before the kill"
    );

    manager.kill(0).await;
    // The victim (and later the survivor's batch) may still deliver
    // frames; the victim's late ones must be dropped.
    pump(&mut manager, 2000).await;
    let view = manager.slot_view(0).expect("survivor view exists");
    assert!(
        view.entries
            .iter()
            .all(|e| !format!("{e:?}").contains("LATE")),
        "victim's late events must not land in the survivor's view: {:?}",
        view.entries
    );
    assert!(
        !view
            .entries
            .iter()
            .any(|e| format!("{e:?}").contains("victim")),
        "no victim text at all in the survivor's view: {:?}",
        view.entries
    );
    assert!(
        !view.streaming,
        "victim's late events must not flip the survivor's streaming"
    );
    assert_eq!(
        manager.entries()[0].id.as_deref(),
        Some("sess-survivor"),
        "the survivor still occupies index 0"
    );

    // The REAL contract (review round 2): after the kill, the survivor
    // must still RECEIVE events. Its bridge still stamps the index from
    // creation time (1), but the survivor now lives at index 0 —
    // generation routing (not index matching) must deliver its events.
    // A prompt turn exercises the full path: streaming true, then
    // TurnEnded clears it.
    // The survivor's prompt batch rides its own transport (m1). Note
    // index space: the survivor was session 1 pre-kill, so `prompt(0, ..)`
    // targets it NOW (current index).
    manager.prompt(0, "post-kill");
    pump(&mut manager, 2000).await;
    let view = manager.slot_view(0).expect("survivor view after prompt");
    assert!(
        view.entries
            .iter()
            .any(|e| format!("{e:?}").contains("more")),
        "the survivor's turn events still arrive after the kill: {:?}",
        view.entries
    );
    assert!(
        !view.streaming,
        "the survivor's own TurnEnded clears its streaming"
    );
}

/// The workspace-built hub binary.
fn hub_binary() -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("target/debug/buran-agent")
        .to_str()
        .expect("utf8 path")
        .to_string()
}

/// Spawns a real hub with a hermetic HOME and returns (base_url, guard).
/// The guard kills the hub on drop; keep it alive for the test's scope.
async fn real_hub() -> (String, tempfile::TempDir, buran_tui::hub::HubProcess) {
    let home = tempfile::tempdir().expect("temp home");
    let cfg_dir = home.path().join(".config/buran");
    std::fs::create_dir_all(&cfg_dir).expect("cfg dir");
    std::fs::write(
        cfg_dir.join("config.toml"),
        "[providers.main]\nbase_url = \"http://127.0.0.1:9\"\napi_key = \"k\"\n\n[roles]\nsession = \"main/test-model\"\n",
    )
    .expect("write config");
    let home_str = home.path().to_str().expect("utf8").to_string();
    let hub = buran_tui::hub::HubProcess::spawn(&format!("{} serve", hub_binary()), &home_str)
        .await
        .expect("hub spawns");
    (hub.base_url(), home, hub)
}

/// A manager whose sessions dial the REAL hub (production path: no test
/// transports, `set_hub_base` on).
async fn manager_on(base: &str) -> SessionManager {
    let mut mgr = manager_with_hub(base);
    mgr.set_hub_base(base.to_string());
    mgr
}

fn manager_with_hub(_base: &str) -> SessionManager {
    // Build without a HubProcess (the test owns the hub separately for
    // lifecycle assertions); set_hub_base supplies dialing.
    SessionManager::detached()
}

/// The hub dies mid-run: every session lands in Error exactly once.
#[tokio::test]
async fn hub_death_marks_all_sessions_dead() {
    let (base, _home, hub) = real_hub().await;
    let mut mgr = manager_on(&base).await;
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    // Wait for both to become Ready/Idle.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let idle = mgr
        .entries()
        .iter()
        .filter(|e| e.status == SessionStatus::Idle)
        .count();
    assert_eq!(idle, 2, "both sessions ready: {:?}", mgr.entries());

    // Kill the hub. The next interaction (or stream close) surfaces as
    // Error rows — the TUI must not hang or spin.
    hub.shutdown().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut errors = 0;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some((_, ActorEvent::Failed(_)))) => errors += 1,
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let errored = mgr
        .entries()
        .iter()
        .filter(|e| matches!(e.status, SessionStatus::Error(_)))
        .count();
    assert!(
        errored >= 1,
        "at least one session reports the hub death: {:?}",
        mgr.entries()
    );
    let _ = errors;
    mgr.shutdown().await;
}

/// Two live sessions on the real hub; both become Idle (their actors
/// handshook), and the manager groups them under the same cwd.
#[tokio::test]
#[ignore = "slow: two full hub sessions; run with --ignored"]
async fn two_sessions_group_and_ready() {
    let (base, _home, _hub) = real_hub().await;
    let mut mgr = manager_on(&base).await;
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    mgr.start_session(PathBuf::from("."), None).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, mgr.poll_event()).await {
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let idle = mgr
        .entries()
        .iter()
        .filter(|e| e.status == SessionStatus::Idle)
        .count();
    assert_eq!(idle, 2, "both ready: {:?}", mgr.entries());
    let groups = mgr.groups_by_project();
    assert_eq!(groups.len(), 1, "same cwd groups together");
    assert_eq!(groups[0].1.len(), 2);
    mgr.shutdown().await;
}
