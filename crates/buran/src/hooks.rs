//! Hook runner (ADR 0012): one shell command per harness event, JSON on
//! stdin, stdout back to the caller. Pure plumbing — the logic (rtk,
//! bell, notify-send) lives entirely outside the binary.
//!
//! Fail-open is the contract: a hook that fails to spawn, times out, or
//! is killed returns `None` and the caller passes the original value
//! through. A hook must never break a turn.
//!
//! Async by design: the runner is a single future with ONE deadline
//! shared by all three I/O phases (stdin feed, exit wait, stdout drain),
//! so a hook that ignores stdin or leaks a stdout-holding grandchild
//! cannot hang the caller past it. No poll loops, no detached threads —
//! the earlier sync version parked a worker via `spawn_blocking` and
//! hand-rolled 10–20 ms deadline polling; `tokio::process` + `timeout`
//! does the same job in a fraction of the code.

use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Runs `command` via `sh -c` with `event` JSON on stdin; returns the
/// hook's trimmed stdout, or `None` when the hook failed, timed out, or
/// was killed. Non-UTF8 output converts lossily (never a panic). The
/// timed-out process group is killed AND reaped.
pub async fn run_hook(
    command: &str,
    event: &serde_json::Value,
    timeout: Duration,
) -> Option<String> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        // Own process group: the timeout kill takes grandchildren (a
        // `sh -c 'x &'` leak) down with the shell, not just `sh`.
        // (Unix-only std API; Windows hooks are rare — `kill_on_drop`
        // covers the immediate child there.)
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(%e, %command, "hook spawn failed — fail-open");
            return None;
        }
    };

    let event_line = event.to_string();

    // Feed stdin concurrently with waiting for exit; dropping the handle
    // closes the pipe, so an stdin-ignoring hook still sees EOF instead
    // of wedging the write past the cap (event > pipe buffer ~64 KB).
    let mut stdin = child.stdin.take().expect("hook stdin piped");
    let feed = tokio::spawn(async move {
        let _ = stdin.write_all(event_line.as_bytes()).await;
        let _ = stdin.write_all(b"\n").await;
        let _ = stdin.flush().await;
    });

    // Drain stdout concurrently: `wait_with_output` alone can hang
    // forever if the hook leaked a stdout-holding grandchild (the
    // exit-0-with-background-child shape) — the deadline must govern the
    // whole wait, and `kill(SIGKILL, process group)` ends the drain.
    let deadline_hit = tokio::time::timeout(timeout, async {
        let output = child.wait_with_output().await;
        feed.abort(); // stdin feed is best-effort; never let it wedge us
        output
    })
    .await;

    let output = match deadline_hit {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            tracing::warn!(%e, %command, "hook wait failed — fail-open");
            return None;
        }
        Err(_) => {
            // `timeout` dropped the future, which dropped the child via
            // `kill_on_drop` (SIGKILL to the process group on unix);
            // the tokio reaper finishes the wait, so no zombie remains.
            tracing::warn!(%command, "hook timed out — fail-open");
            return None;
        }
    };

    if !output.status.success() {
        tracing::warn!(%command, "hook exited non-zero — fail-open");
        return None;
    }
    // Trim trailing newline: `echo`/`writeln` shells append it; the JSON
    // contract does not include it.
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
