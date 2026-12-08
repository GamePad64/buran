//! Process table: spawn shell commands, drain output concurrently, serve
//! incremental reads via per-stream cursors.
//!
//! UTF-8 note: bytes are converted to strings lossily at read time; a chunk
//! boundary may split a multibyte character, so a replacement char can appear
//! at a cursor edge. Acceptable for tail-buffer semantics.

// Wiring into the MCP server (Task 3) is the only consumer; until then the
// crate is bin-only and the module is exercised by its own tests.
#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin};
use tokio::sync::Mutex as AsyncMutex;

use crate::limits::Limits;

#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("unknown pid {0}")]
    UnknownPid(u32),
    #[error("stdin of pid {0} is closed")]
    StdinClosed(u32),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Default)]
pub struct OutputDelta {
    pub running: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Per-stream bounded buffer shared between the drain task and readers.
#[derive(Debug)]
struct StreamBuffer {
    /// Bounded tail (drop-oldest on overflow), capped at max_output_bytes.
    tail: VecDeque<u8>,
    /// Bytes not yet consumed by take_new_output.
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
}

struct ProcEntry {
    state: Arc<Mutex<EntryState>>,
    stdout: Arc<Mutex<StreamBuffer>>,
    stderr: Arc<Mutex<StreamBuffer>>,
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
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
/// else `sh`. Returns `Io` if none resolves.
fn resolve_shell() -> Result<PathBuf, ProcError> {
    if let Some(shell) = std::env::var_os("SHELL") {
        let p = PathBuf::from(shell);
        if p.is_file() {
            return Ok(p);
        }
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

async fn exit_watch(mut child: Child, state: Arc<Mutex<EntryState>>) {
    // Wait for the child, then wait for both drain tasks to finish so the
    // published exit code never races the last bytes of output.
    let status = child.wait().await;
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
    let code = status.ok().and_then(|status| {
        status.code().or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map(|s| 128 + s)
            }
            #[cfg(not(unix))]
            {
                None
            }
        })
    });
    state.lock().expect("entry state mutex poisoned").exit_code = code;
}

impl ProcTable {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            inner: Mutex::new(TableInner::default()),
        }
    }

    pub async fn spawn(&self, command: &str, cwd: Option<&Path>) -> Result<u32, ProcError> {
        let shell_path = resolve_shell()?;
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
            let pid = inner.next_pid;
            inner.next_pid += 1;
            pid
        };
        tokio::spawn(exit_watch(child, Arc::clone(&state)));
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
                },
            );
        Ok(pid)
    }

    pub async fn take_new_output(&self, pid: u32) -> Result<OutputDelta, ProcError> {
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
                let stdout = entry.stdout.lock().expect("stdout mutex poisoned").take();
                let stderr = entry.stderr.lock().expect("stderr mutex poisoned").take();
                let running = exit_code.is_none();
                return Ok(OutputDelta {
                    running,
                    exit_code,
                    stdout,
                    stderr,
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    pub async fn write_stdin(&self, pid: u32, data: &str, close: bool) -> Result<(), ProcError> {
        let stdin_arc = {
            let inner = self.inner.lock().expect("proc table mutex poisoned");
            let entry = inner.procs.get(&pid).ok_or(ProcError::UnknownPid(pid))?;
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
        let state = {
            let inner = self.inner.lock().expect("proc table mutex poisoned");
            let entry = inner.procs.get(&pid).ok_or(ProcError::UnknownPid(pid))?;
            if entry
                .state
                .lock()
                .expect("entry state mutex poisoned")
                .exit_code
                .is_some()
            {
                return Ok(false);
            }
            Arc::clone(&entry.state)
        };
        #[cfg(unix)]
        {
            // The child was spawned without process-group semantics; signal by
            // pid via the `kill` binary to avoid unsafe libc wiring here.
            let send = |sig: &str| {
                let _ = std::process::Command::new("kill")
                    .arg(sig)
                    .arg(pid.to_string())
                    .status();
            };
            send("-TERM");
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
            send("-KILL");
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
            Ok(true)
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
    use std::path::PathBuf;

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
        assert_eq!(t.kill(pid).await.unwrap(), false);
    }

    #[tokio::test]
    async fn shell_fallback_without_env() {
        // $SHELL unset must still work via bash/sh fallback
        // (remove_var is unsafe in edition 2024: single-threaded test process,
        // and it is what the brief's test specifies verbatim).
        unsafe { std::env::remove_var("SHELL") };
        let t = ProcTable::new(limits());
        let pid = t.spawn("echo fallback", None).await.unwrap();
        loop {
            let d = t.take_new_output(pid).await.unwrap();
            if !d.running {
                assert!(d.stdout.contains("fallback"));
                break;
            }
        }
    }
}
