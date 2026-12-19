//! Hook runner: fail-open, timeout with process reaping, non-UTF8 lossy.
//! The runner is pure plumbing — the JSON contract lives in the call sites.

use buran::hooks::run_hook;
use std::time::Duration;

fn event() -> serde_json::Value {
    serde_json::json!({"event": "post_tool_use", "result": "original"})
}

#[tokio::test]
async fn echo_hook_returns_its_stdin() {
    let out = run_hook("cat", &event(), Duration::from_secs(5)).await;
    assert_eq!(out.as_deref(), Some(event().to_string().as_str()));
}

#[tokio::test]
async fn nonexistent_command_fails_open() {
    let out = run_hook(
        "definitely-not-a-command-xyz",
        &event(),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(out, None, "spawn failure = fail-open None");
}

#[tokio::test]
async fn garbage_stdout_is_passed_through_verbatim() {
    // Interpretation is the caller's job; the runner only carries bytes.
    let out = run_hook("echo not-json-at-all", &event(), Duration::from_secs(5)).await;
    assert_eq!(out.as_deref(), Some("not-json-at-all"));
}

#[tokio::test]
async fn hung_hook_times_out_and_the_process_is_reaped() {
    let start = std::time::Instant::now();
    let out = run_hook("sleep 30", &event(), Duration::from_millis(300)).await;
    assert_eq!(out, None, "timeout = fail-open None");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "timeout actually bounded the wait"
    );
    // The sleeping process group must be reaped, not left as a zombie:
    // spawn the same hook twice and confirm the second also completes
    // promptly (kill-on-drop + tokio reaper work).
    let t = std::time::Instant::now();
    let _ = run_hook("sleep 30", &event(), Duration::from_millis(300)).await;
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn non_utf8_output_is_lossy_not_a_panic() {
    // printf a raw high byte sequence.
    let out = run_hook("printf '\\xff\\xfe'", &event(), Duration::from_secs(5)).await;
    assert!(out.is_some(), "lossy conversion, not failure");
}

#[tokio::test]
async fn stdin_ignoring_hook_does_not_wedge_the_deadline() {
    // `sleep` never reads stdin: the pipe write must not block past the
    // deadline, and the shared deadline must still bound the whole run.
    let start = std::time::Instant::now();
    let out = run_hook("sleep 30", &event(), Duration::from_millis(300)).await;
    assert_eq!(out, None);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn stdout_holding_grandchild_cannot_hang_the_wait() {
    // The exit-0-with-background-child shape: `sh` exits immediately but
    // a grandchild in the process group holds the stdout pipe. The
    // deadline kill takes the whole group down.
    let start = std::time::Instant::now();
    let out = run_hook("sleep 30 & echo hi", &event(), Duration::from_millis(300)).await;
    // Either the grandchild closed the pipe fast enough (Some("hi")) or
    // the deadline killed the group (None) — never a hang.
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "grandchild must not extend the wait past the deadline"
    );
    assert!(out == Some("hi".into()) || out.is_none());
}
