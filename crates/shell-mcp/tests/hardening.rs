//! Hardening tests: concurrent stream drain (no pipe deadlock), truncation
//! flag semantics, and SIGTERM grace-period handling — a verification net for
//! behavior built in Tasks 2–3.

mod common;

use common::{call, client_with_server, structured, wait_stopped};

#[tokio::test]
async fn concurrent_streams_no_deadlock() {
    // 400 KB on stdout while stderr fires BEFORE stdout EOF: the background
    // `cat /dev/zero | head` keeps stdout open after stderr emits `err`, so a
    // harness reading pipes sequentially (stderr only after stdout EOF) would
    // block on stdout until the 15 s timeout. `wait` holds the shell open
    // until the background job finishes, so the exit code reflects the whole
    // pipeline. With concurrent draining it must finish quickly.
    let (client, server) = client_with_server().await;
    let result = call(
        &client,
        "run_command",
        serde_json::json!({
            "command": "cat /dev/zero | head -c 400000 & sleep 0.3; echo err >&2; wait",
            "timeout_ms": 15000
        }),
    )
    .await;
    assert!(!result.is_error.unwrap_or(false), "tool error: {result:?}");
    let v = structured(&result);
    assert_eq!(
        v["exit_code"], 0,
        "deadlock/timeout would surface here: {v}"
    );
    assert_eq!(v["running"], false);
    // stdout is capped by the 1 MiB global limit but 400 KB fits, so the
    // full payload (lossy over the wire is fine) should mention nothing —
    // the real assertion is stderr carrying `err`.
    assert!(
        v["stderr"].as_str().unwrap_or_default().contains("err"),
        "stderr lost: {v}"
    );
    server.abort();
}

#[tokio::test]
async fn truncation_flag_and_cap() {
    // Note: `run_command_truncates_output` in tools_integration.rs already
    // pins the truncated=true + cap behavior for the sync path; this test is
    // the same contract exercised and left as the canonical per-call-cap
    // check alongside the concurrent-drain case. The cap here is strict:
    // lossy-boundary slack (up to 3 bytes of a partial UTF-8 sequence) only
    // applies to multibyte output, and `yes` emits pure ASCII.
    let (client, server) = client_with_server().await;
    let v = structured(
        &call(
            &client,
            "run_command",
            serde_json::json!({
                "command": "yes | head -c 400000",
                "timeout_ms": 5000,
                "max_output_bytes": 1000
            }),
        )
        .await,
    );
    assert_eq!(v["truncated"], true, "expected truncated: {v}");
    let len = v["stdout"].as_str().unwrap().len();
    assert!(len <= 1000, "stdout exceeds per-call cap: {len}");
    assert_eq!(v["exit_code"], 0);
    server.abort();
}

#[tokio::test]
async fn graceful_sigterm() {
    // `trap 'exit 3' TERM` with a long-running foreground child: bash defers
    // the trap until the child exits in non-interactive mode, so a plain
    // `sleep 30` would not honor TERM within the grace period. Spin in a
    // loop instead — each short sleep lets the shell process signals, so
    // the trap fires and the shell exits 3 before any SIGKILL escalation
    // (grace is 500 ms via the shared scaffold limits). No explicit
    // timeout_ms: relies on the scaffold's 5 s cap so run_command returns
    // (running == true, pid issued) before the loop ever exits on its own —
    // the kill is what must stop it.
    let (client, server) = client_with_server().await;
    let v = structured(
        &call(
            &client,
            "run_command",
            serde_json::json!({
                "command": "trap 'exit 3' TERM; while :; do sleep 0.1; done"
            }),
        )
        .await,
    );
    let pid = v["pid"].as_u64().expect("pid");
    assert_eq!(v["running"], true, "command should still run: {v}");

    let kill = structured(&call(&client, "kill", serde_json::json!({ "pid": pid })).await);
    assert_eq!(kill["killed"], true, "kill result: {kill}");

    let final_v = wait_stopped(&client, pid).await;
    assert_eq!(
        final_v["exit_code"], 3,
        "trap exit code must survive SIGTERM path: {final_v}"
    );
    server.abort();
}
