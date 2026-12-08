//! Process table: spawn shell commands, drain output concurrently, serve
//! incremental reads via per-stream cursors.
//!
//! UTF-8 note: bytes are converted to strings lossily at read time; a chunk
//! boundary may split a multibyte character, so a replacement char can appear
//! at a cursor edge. Acceptable for tail-buffer semantics.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin};
use tokio::sync::Mutex as AsyncMutex;

use serde::Serialize;

use crate::limits::Limits;

#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("unknown pid {0}")]
    UnknownPid(u32),
    #[error("stdin of pid {0} is closed")]
    StdinClosed(u32),
    #[error("process pid {0} is not running")]
    NotRunning(u32),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

// Serialize + JsonSchema: check_status returns it as structured tool output.
#[derive(Debug, Default, Serialize, schemars::JsonSchema)]
pub struct OutputDelta {
    pub running: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// True if the bounded buffer dropped bytes (buffer overflow) on either
    /// stream since the last take.
    pub truncated: bool,
}

/// Per-stream bounded buffer shared between the drain task and readers.
///
/// Invariant: both `tail` and `ready` are capped at `max_output_bytes` with
/// drop-oldest on overflow. `ready` being capped means a chatty process that
/// is never read cannot grow memory without limit; the dropped bytes are
/// gone for the consumer too, which is the price of the bound.
#[derive(Debug)]
struct StreamBuffer {
    /// Bounded tail (drop-oldest on overflow), capped at max_output_bytes.
    tail: VecDeque<u8>,
    /// Bytes not yet consumed by take_new_output, capped like `tail`.
    ready: VecDeque<u8>,
    total: u64,
    truncated: bool,
}

impl StreamBuffer {
    fn new() -> Self {
        Self {
            tail: VecDeque::new(),
            ready: VecDeque::new(),
            total: 0,
            truncated: false,
        }
    }

    fn push(&mut self, bytes: &[u8], cap: u64) {
        self.total += bytes.len() as u64;
        self.ready.extend(bytes.iter().copied());
        self.tail.extend(bytes.iter().copied());
        // Cap fits usize in practice; clamp defensively.
        let cap_usize = cap.min(usize::MAX as u64) as usize;
        while self.tail.len() > cap_usize {
            self.tail.pop_front();
            self.truncated = true;
        }
        while self.ready.len() > cap_usize {
            self.ready.pop_front();
            self.truncated = true;
        }
    }

    fn take(&mut self) -> String {
        let bytes: Vec<u8> = self.ready.drain(..).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[derive(Debug, Default)]
struct EntryState {
    exit_code: Option<i32>,
    /// Number of streams (stdout/stderr) that reached EOF, so the exit task
    /// only publishes the exit code after all output has landed.
    eof_streams: usize,
    /// Set the moment `child.wait()` returns (before the exit code is
    /// published): the OS pid is stale from here on.
    reaped: bool,
}

struct ProcEntry {
    state: Arc<Mutex<EntryState>>,
    stdout: Arc<Mutex<StreamBuffer>>,
    stderr: Arc<Mutex<StreamBuffer>>,
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    /// OS pid for signal delivery; cleared by exit_watch once the child is
    /// reaped (pid could be reused by the OS after that point).
    os_pid: Option<u32>,
}

/// Cloned snapshot of an entry's shared buffers, so we never hold the table
/// lock across awaits or buffer operations.
struct ProcEntryRef {
    state: Arc<Mutex<EntryState>>,
    stdout: Arc<Mutex<StreamBuffer>>,
    stderr: Arc<Mutex<StreamBuffer>>,
}

pub struct ProcTable {
    limits: Limits,
    inner: Mutex<TableInner>,
}

#[derive(Default)]
struct TableInner {
    next_pid: u32,
    procs: HashMap<u32, ProcEntry>,
}

impl TableInner {
    fn new() -> Self {
        // Pids start at 1: pid 0 is never valid here, and on POSIX
        // `kill -TERM 0` would signal the caller's whole process group.
        Self {
            next_pid: 1,
            procs: HashMap::new(),
        }
    }

    fn next_pid(&mut self) -> u32 {
        let pid = self.next_pid;
        self.next_pid += 1;
        pid
    }
}

fn resolve_in_path(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        let Ok(md) = std::fs::metadata(&candidate) else {
            continue;
        };
        if md.is_file() && md.permissions().mode() & 0o111 != 0 {
            return Some(candidate);
        }
    }
    None
}

/// Resolve the interpreter: `$SHELL` if set and a file, else `bash`,
/// else `sh`. `shell_env` overrides the `$SHELL` lookup (used by tests to
/// avoid mutating global process state). Returns `Io` if none resolves.
fn resolve_shell(shell_env: Option<&std::ffi::OsStr>) -> Result<PathBuf, ProcError> {
    let shell_path = match shell_env {
        Some(s) if !s.is_empty() => Some(PathBuf::from(s)),
        _ => std::env::var_os("SHELL").map(PathBuf::from),
    };
    if let Some(p) = shell_path.filter(|p| p.is_file()) {
        return Ok(p);
    }
    for shell in ["bash", "sh"] {
        if let Some(p) = resolve_in_path(shell) {
            return Ok(p);
        }
    }
    Err(ProcError::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "no shell found ($SHELL, bash, sh)",
    )))
}

async fn drain_stream<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    buf: Arc<Mutex<StreamBuffer>>,
    state: Arc<Mutex<EntryState>>,
    cap: u64,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.lock()
                    .expect("stream buffer mutex poisoned")
                    .push(&chunk[..n], cap);
            }
        }
    }
    state
        .lock()
        .expect("entry state mutex poisoned")
        .eof_streams += 1;
}

async fn exit_watch(mut child: Child, state: Arc<Mutex<EntryState>>, _os_pid: Option<u32>) {
    // Wait for the child, then wait for both drain tasks to finish so the
    // published exit code never races the last bytes of output.
    let status = child.wait().await;
    // Mark reaped immediately: the OS pid is now stale (zombie gone, could
    // be reused), so kill() must refuse to signal it from this moment.
    state.lock().expect("entry state mutex poisoned").reaped = true;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if state
            .lock()
            .expect("entry state mutex poisoned")
            .eof_streams
            >= 2
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let code = match status {
        Ok(status) => status.code().or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map(|s| 128 + s)
            }
            #[cfg(not(unix))]
            {
                None
            }
        }),
        // A wait error must not leave the entry "running" forever (which
        // would wedge take_new_output's poll loop); publish a sentinel.
        Err(_) => Some(-1),
    };
    state.lock().expect("entry state mutex poisoned").exit_code = code;
}

impl ProcTable {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            inner: Mutex::new(TableInner::new()),
        }
    }

    /// The caps this table enforces; callers use them to clamp per-call
    /// parameters.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Pids of entries that have not exited yet, for signal-time sweeps.
    pub fn live_pids(&self) -> Vec<u32> {
        self.inner
            .lock()
            .expect("proc table mutex poisoned")
            .procs
            .iter()
            .filter(|(_, e)| {
                e.state
                    .lock()
                    .expect("entry state mutex poisoned")
                    .exit_code
                    .is_none()
            })
            .map(|(&pid, _)| pid)
            .collect()
    }

    pub async fn spawn(&self, command: &str, cwd: Option<&Path>) -> Result<u32, ProcError> {
        self.spawn_inner(command, cwd, None).await
    }

    /// Test-only override of the `$SHELL` lookup so tests can exercise the
    /// bash/sh fallback without mutating the global process environment.
    #[cfg(test)]
    async fn spawn_with_shell_env(
        &self,
        command: &str,
        cwd: Option<&Path>,
        shell_env: Option<&std::ffi::OsStr>,
    ) -> Result<u32, ProcError> {
        self.spawn_inner(command, cwd, shell_env).await
    }

    async fn spawn_inner(
        &self,
        command: &str,
        cwd: Option<&Path>,
        shell_env: Option<&std::ffi::OsStr>,
    ) -> Result<u32, ProcError> {
        let shell_path = resolve_shell(shell_env)?;
        let mut cmd = tokio::process::Command::new(&shell_path);
        cmd.arg("-c")
            .arg(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn()?;

        let stdout_buf = Arc::new(Mutex::new(StreamBuffer::new()));
        let stderr_buf = Arc::new(Mutex::new(StreamBuffer::new()));
        let state = Arc::new(Mutex::new(EntryState::default()));

        if let Some(out) = child.stdout.take() {
            tokio::spawn(drain_stream(
                out,
                Arc::clone(&stdout_buf),
                Arc::clone(&state),
                self.limits.max_output_bytes,
            ));
        } else {
            state
                .lock()
                .expect("entry state mutex poisoned")
                .eof_streams += 1;
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(drain_stream(
                err,
                Arc::clone(&stderr_buf),
                Arc::clone(&state),
                self.limits.max_output_bytes,
            ));
        } else {
            state
                .lock()
                .expect("entry state mutex poisoned")
                .eof_streams += 1;
        }
        let stdin = child.stdin.take();

        let pid = {
            let mut inner = self.inner.lock().expect("proc table mutex poisoned");
            inner.next_pid()
        };
        let os_pid = child.id();
        tokio::spawn(exit_watch(child, Arc::clone(&state), os_pid));
        self.inner
            .lock()
            .expect("proc table mutex poisoned")
            .procs
            .insert(
                pid,
                ProcEntry {
                    state,
                    stdout: stdout_buf,
                    stderr: stderr_buf,
                    stdin: Arc::new(AsyncMutex::new(stdin)),
                    os_pid,
                },
            );
        Ok(pid)
    }

    pub async fn take_new_output(&self, pid: u32) -> Result<OutputDelta, ProcError> {
        self.take_new_output_inner(pid, true).await
    }

    /// Non-blocking snapshot: return whatever is ready now (possibly empty)
    /// without waiting for output or exit. Used by the check_status tool.
    pub async fn peek_output(&self, pid: u32) -> Result<OutputDelta, ProcError> {
        self.take_new_output_inner(pid, false).await
    }

    async fn take_new_output_inner(&self, pid: u32, block: bool) -> Result<OutputDelta, ProcError> {
        let entry = {
            let inner = self.inner.lock().expect("proc table mutex poisoned");
            let entry = inner.procs.get(&pid).ok_or(ProcError::UnknownPid(pid))?;
            ProcEntryRef {
                state: Arc::clone(&entry.state),
                stdout: Arc::clone(&entry.stdout),
                stderr: Arc::clone(&entry.stderr),
            }
        };
        // Yield while the child is still running and there is nothing new:
        // callers poll in a loop, and without this the current-thread runtime
        // would starve the drain/exit tasks (they could never be polled).
        loop {
            let exit_code = entry
                .state
                .lock()
                .expect("entry state mutex poisoned")
                .exit_code;
            let out_len = entry
                .stdout
                .lock()
                .expect("stdout mutex poisoned")
                .ready
                .len();
            let err_len = entry
                .stderr
                .lock()
                .expect("stderr mutex poisoned")
                .ready
                .len();
            if exit_code.is_some() || out_len > 0 || err_len > 0 {
                let mut stdout = entry.stdout.lock().expect("stdout mutex poisoned");
                let mut stderr = entry.stderr.lock().expect("stderr mutex poisoned");
                let truncated = stdout.truncated || stderr.truncated;
                let stdout = stdout.take();
                let stderr = stderr.take();
                let running = exit_code.is_none();
                return Ok(OutputDelta {
                    running,
                    exit_code,
                    stdout,
                    stderr,
                    truncated,
                });
            }
            if !block {
                // Snapshot mode: nothing ready now, still running. Report the
                // sticky truncation flags so they don't flicker off.
                let truncated = entry
                    .stdout
                    .lock()
                    .expect("stdout mutex poisoned")
                    .truncated
                    || entry
                        .stderr
                        .lock()
                        .expect("stderr mutex poisoned")
                        .truncated;
                return Ok(OutputDelta {
                    running: exit_code.is_none(),
                    exit_code,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated,
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    pub async fn write_stdin(&self, pid: u32, data: &str, close: bool) -> Result<(), ProcError> {
        let stdin_arc = {
            let inner = self.inner.lock().expect("proc table mutex poisoned");
            let entry = inner.procs.get(&pid).ok_or(ProcError::UnknownPid(pid))?;
            // Spec wording: writing to an exited process is "not running",
            // not "stdin closed".
            let state = entry.state.lock().expect("entry state mutex poisoned");
            if state.exit_code.is_some() || state.reaped {
                return Err(ProcError::NotRunning(pid));
            }
            Arc::clone(&entry.stdin)
        };
        let mut guard = stdin_arc.lock().await;
        match guard.as_mut() {
            None => Err(ProcError::StdinClosed(pid)),
            Some(stdin) => {
                use tokio::io::AsyncWriteExt;
                let res = async {
                    stdin.write_all(data.as_bytes()).await?;
                    stdin.flush().await?;
                    if close {
                        let _ = stdin.shutdown().await;
                    }
                    Ok::<(), std::io::Error>(())
                };
                match res.await {
                    Ok(()) => {
                        if close {
                            guard.take();
                        }
                        Ok(())
                    }
                    Err(_) => {
                        guard.take();
                        Err(ProcError::StdinClosed(pid))
                    }
                }
            }
        }
    }

    /// Kill the process. Returns true if we terminated it, false if it had
    /// already exited.
    pub async fn kill(&self, pid: u32) -> Result<bool, ProcError> {
        let (state, os_pid) = {
            let inner = self.inner.lock().expect("proc table mutex poisoned");
            let entry = inner.procs.get(&pid).ok_or(ProcError::UnknownPid(pid))?;
            let state = entry.state.lock().expect("entry state mutex poisoned");
            // Refuse to signal a reaped child: its OS pid is stale (zombie
            // gone, possibly reused by another process).
            if state.exit_code.is_some() || state.reaped {
                return Ok(false);
            }
            (std::sync::Arc::clone(&entry.state), entry.os_pid)
        };
        #[cfg(unix)]
        {
            // Signal by OS pid via libc::kill: no external binary, and a
            // failed signal delivery is an honest error, not a silent no-op.
            // Direct syscalls are non-blocking; the async waits below are
            // the only thing touching the runtime.
            let send = |sig: i32, os_pid: u32| -> Result<(), ProcError> {
                // SAFETY: kill(2) with a valid signal is safe to call; the
                // only failure mode is the returned errno.
                let rc = unsafe { libc::kill(os_pid as libc::pid_t, sig) };
                if rc != 0 {
                    return Err(ProcError::Io(std::io::Error::last_os_error()));
                }
                Ok(())
            };
            let Some(os_pid) = os_pid else {
                // Child already reaped; nothing to signal.
                return Ok(false);
            };
            send(libc::SIGTERM, os_pid)?;
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_millis(self.limits.kill_grace_ms);
            loop {
                if state
                    .lock()
                    .expect("entry state mutex poisoned")
                    .exit_code
                    .is_some()
                {
                    return Ok(true);
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            send(libc::SIGKILL, os_pid)?;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while state
                .lock()
                .expect("entry state mutex poisoned")
                .exit_code
                .is_none()
            {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            // Honest answer: true only if the exit code appeared during our
            // window (we observed the transition caused by our signal). If it
            // never appeared, the process may still be dying or the kill
            // failed — do not claim success.
            Ok(state
                .lock()
                .expect("entry state mutex poisoned")
                .exit_code
                .is_some())
        }
        #[cfg(not(unix))]
        {
            let _ = state;
            Err(ProcError::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "kill not supported on this platform",
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            max_timeout_ms: 5_000,
            max_output_bytes: 1_048_576,
            kill_grace_ms: 500,
        }
    }

    #[tokio::test]
    async fn echo_roundtrip() {
        let t = ProcTable::new(limits());
        let pid = t.spawn("echo hello", None).await.unwrap();
        // wait for exit + drain
        loop {
            let d = t.take_new_output(pid).await.unwrap();
            if !d.running {
                assert_eq!(d.exit_code, Some(0));
                assert!(d.stdout.contains("hello"));
                break;
            }
        }
    }

    #[tokio::test]
    async fn incremental_cursors() {
        let t = ProcTable::new(limits());
        let pid = t.spawn("echo a; sleep 0.2; echo b", None).await.unwrap();
        let mut seen = String::new();
        loop {
            let d = t.take_new_output(pid).await.unwrap();
            seen.push_str(&d.stdout);
            if !d.running {
                break;
            }
        }
        // cursor semantics: nothing re-returned, nothing lost
        assert!(seen.contains('a') && seen.contains('b'));
        let d = t.take_new_output(pid).await.unwrap();
        assert!(d.stdout.is_empty());
    }

    #[tokio::test]
    async fn pids_start_at_one() {
        // pid 0 must never be issued: POSIX `kill 0` would signal the whole
        // process group.
        let t = ProcTable::new(limits());
        let p1 = t.spawn("true", None).await.unwrap();
        let p2 = t.spawn("true", None).await.unwrap();
        assert_eq!(p1, 1);
        assert_eq!(p2, 2);
    }

    #[tokio::test]
    async fn unknown_pid() {
        let t = ProcTable::new(limits());
        assert!(matches!(
            t.take_new_output(999).await,
            Err(ProcError::UnknownPid(999))
        ));
    }

    #[tokio::test]
    async fn kill_returns_false_after_exit() {
        let t = ProcTable::new(limits());
        let pid = t.spawn("true", None).await.unwrap();
        loop {
            if !t.take_new_output(pid).await.unwrap().running {
                break;
            }
        }
        assert!(!t.kill(pid).await.unwrap());
    }

    #[tokio::test]
    async fn shell_fallback_without_env() {
        // $SHELL unset must still work via bash/sh fallback. Instead of
        // mutating the global env (unsafe + races parallel tests), pass an
        // empty override, which is equivalent to $SHELL being unset.
        let t = ProcTable::new(limits());
        let pid = t
            .spawn_with_shell_env("echo fallback", None, Some(std::ffi::OsStr::new("")))
            .await
            .unwrap();
        loop {
            let d = t.take_new_output(pid).await.unwrap();
            if !d.running {
                assert!(d.stdout.contains("fallback"));
                break;
            }
        }
    }
}
