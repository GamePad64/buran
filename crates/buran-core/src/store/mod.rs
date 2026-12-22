//! Session store: one append-only file per session (ADR 0007 storage
//! model; wire format ATIF v2.0 events per ADR 0014). The directory
//! listing IS the catalog — no index file; any future index is a derived
//! cache (ADR 0007 policy).

mod replay;
mod writer;

pub use writer::{StoreCmd, WriterHandle};

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};

use crate::atif::AtifRecord;

pub use crate::session::{SessionHead, TITLE_MAX_CHARS, session_title};

/// Current UTC time as a typed timestamp. Subsecond precision is kept —
/// fields are typed `jiff::Timestamp`, so ordering is exact and serde
/// emits the minimal fraction digits; readers accept any RFC 3339 form.
pub fn timestamp_now() -> jiff::Timestamp {
    jiff::Timestamp::now()
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt transcript {path}: {reason}")]
    Corrupt { path: PathBuf, reason: String },
    #[error("transcript {} is locked by another writer", .path.display())]
    Locked { path: PathBuf },
}

pub struct SessionInfo {
    pub id: String,
    pub meta: SessionHead,
    /// First user message, whitespace-collapsed and ellipsis-capped by
    /// [`session_title`]; `None` while the session has no user message.
    /// `list` scans a bounded head prefix — the title must not cost a
    /// full replay of every transcript in the catalog.
    pub title: Option<String>,
    /// Parent session id for subagent transcripts (ADR 0011); `None` on
    /// normal sessions. Straight from the head metadata.
    pub subagent_of: Option<String>,
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// XDG state home + `buran/sessions` — via `dirs`, so non-Linux
    /// platforms get their native state dir for free.
    pub fn default_root() -> PathBuf {
        dirs::state_dir()
            // A missing XDG state dir is a platform oddity, not a hard
            // failure: fall back to the data dir, then the data-center
            // standard `$HOME/.local/state` shape.
            .or_else(dirs::data_dir)
            .unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_default();
                std::path::Path::new(&home).join(".local/state")
            })
            .join("buran/sessions")
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.atif-e.jsonl"))
    }

    pub fn create(&self, head: SessionHead) -> Result<SessionFile, StoreError> {
        fs::create_dir_all(&self.root)?;
        let id = uuid::Uuid::now_v7().to_string();
        let path = self.path_for(&id);
        // create_new: never clobber an existing transcript, even on a
        // freak id collision.
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        // Fresh file: nothing else can hold the lock yet, but the handle
        // must carry it from birth so every writer path is symmetric.
        let lock = acquire_write_lock(&path)?;
        let meta = AtifRecord::Meta {
            meta: crate::atif::DocumentMeta {
                schema_version: "ATIF-v2.0".into(),
                document_type: crate::atif::DocumentType::Events,
                create_time: Some(head.started_at),
            },
        };
        let patch = AtifRecord::Event {
            session_id: Some(id.clone()),
            trajectory_id: Some(id.clone()),
            event: Box::new(crate::atif::TrajectoryEvent {
                event_id: "head".into(),
                timestamp: head.started_at,
                response_id: None,
                branch: None,
                trajectory: Some(crate::atif::TrajectoryPatch {
                    status: Some("running".into()),
                    error: None,
                    parent_trajectory_id: head.forked_from.clone().or(head.subagent_of.clone()),
                    parent_reason: head.parent_reason().map(str::to_owned),
                    agent: Some(crate::atif::AgentMetadata {
                        name: "buran".into(),
                        version: Some(env!("CARGO_PKG_VERSION").into()),
                        model: Some(crate::atif::ModelMetadata {
                            name: Some(head.model.clone()),
                            provider: Some(head.provider.clone()),
                        }),
                    }),
                    environments: Some(vec![crate::atif::EnvironmentDefinition {
                        name: None,
                        os: None,
                        cwd: Some(head.cwd.to_string_lossy().into_owned()),
                        vcs: None,
                    }]),
                    // Project identity travels in the trajectory patch's
                    // extensions (ADR 0020); absent entirely for legacy
                    // heads with no project id.
                    extensions: head.project_id.map(|pid| {
                        serde_json::Value::Object({
                            let mut ext = serde_json::Map::new();
                            ext.insert(
                                format!("{}/project_id", crate::atif::BURAN_NS),
                                serde_json::Value::String(pid.to_string()),
                            );
                            ext
                        })
                    }),
                }),
                step: None,
                action: None,
            }),
        };
        write_line(&mut file, &meta)?;
        write_line(&mut file, &patch)?;
        Ok(SessionFile {
            id,
            path,
            file,
            lock,
        })
    }

    /// Replays the transcript and returns an append handle positioned
    /// past the last good line. Torn final line: warning + stop (crash
    /// tolerance, ADR 0007); corrupt line elsewhere: fatal.
    pub fn open(&self, id: &str) -> Result<(SessionFile, Vec<AtifRecord>), StoreError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        // Lock FIRST, mutate second: replay and torn-tail truncation only
        // happen once this handle owns the write lock — a Locked contender
        // must never truncate anything.
        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
        let lock = acquire_write_lock(&path)?;
        let records = replay::replay(&path)?;
        // Truncate any torn tail so the next append starts on a clean
        // line boundary (Review Focus #5: torn tail + append must stay
        // valid). Read AND write — append(true) ignores seeks, so it
        // cannot coexist with the seek below — then position the cursor
        // at the append point: `append` is write_all on this cursor.
        let good_len = replay::good_prefix_len(&path)?;
        let current_len = file.metadata()?.len();
        if current_len > good_len {
            tracing::warn!(?path, torn = current_len - good_len, "truncating torn tail");
            file.set_len(good_len)?;
        }
        file.seek(std::io::SeekFrom::Start(good_len))?;
        Ok((
            SessionFile {
                id: id.to_string(),
                path: path.clone(),
                file,
                lock,
            },
            records,
        ))
    }

    pub fn list(&self) -> Result<Vec<SessionInfo>, StoreError> {
        let mut out = Vec::new();
        if !self.root.exists() {
            return Ok(out);
        }
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".atif-e.jsonl").map(str::to_owned) else {
                continue;
            };
            let head = replay::head_meta(&entry.path())?;
            // Bounded scan, not a full replay: the catalog must stay cheap
            // even when transcripts grow. Body damage ends the scan and
            // yields whatever title was found before it (ADR 0007: listing
            // never fails over body damage).
            let title = replay::first_user_title(&entry.path(), TITLE_MAX_CHARS);
            out.push(SessionInfo {
                id: stem,
                subagent_of: head.subagent_of.clone(),
                meta: head,
                title,
            });
        }
        // UUIDv7: lexicographic == chronological.
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    /// The session's head metadata, read without opening (no truncation,
    /// no append handle): the pre-flight read for `--fork`, which must
    /// copy the source's model/provider/cwd into the fork head without
    /// mutating or repairing the source.
    pub fn head(&self, id: &str) -> Result<SessionHead, StoreError> {
        replay::head_meta(&self.path_for(id))
    }

    /// Read-only replay of the whole transcript: no write open, no lock,
    /// no torn-tail repair. For inspection paths that must succeed while
    /// a writer holds the advisory lock (e.g. a `loadSession` rejected
    /// for a cwd mismatch, where the real error must not be masked by a
    /// lock error).
    pub fn replay(&self, id: &str) -> Result<Vec<AtifRecord>, StoreError> {
        replay::replay(&self.path_for(id))
    }

    /// Copies all records except the head; writes a fresh head carrying
    /// `forked_from`. The original file is never opened for writing —
    /// existence is checked on the path and replay runs on a read-only
    /// handle, so a torn tail on the source is NOT truncated as a side
    /// effect (a fork repairs nothing in the transcript it forks from).
    /// Stamps the transcript head's `subagent_of` marker AFTER creation
    /// (ADR 0019: the hub learns its parentage from the registry at
    /// spawn time — the child's own `session/new` wrote the head without
    /// the marker). Line 2's trajectory patch is rewritten in place
    /// under the write lock; the file length is unchanged when the new
    /// marker replaces an absent one of the same JSON shape (same-length
    /// not guaranteed — the write happens only when the marker actually
    /// changes, and a torn-line recovery is NOT attempted: the caller
    /// owns the append handle semantics).
    ///
    /// Fails honestly when the session or its head patch is missing —
    /// never silently skips the marker (the durable parent record is the
    /// whole point).
    ///
    /// Contention: the production caller (the hub's facade spawn) runs
    /// right after the child handshake, when the child's transcript
    /// writer task has just opened the file and holds the flock for its
    /// whole life (releasing only between appends). The plain
    /// `acquire_write_lock` would fail `Locked` near-always; the stamp
    /// therefore takes a BOUNDED blocking retry (see
    /// [`acquire_write_lock_with_retry`] — the file is a cross-process
    /// `flock`, so a separate child process is a real contender). The
    /// caller still treats failure as best-effort (warn + continue).
    pub fn set_subagent_parent(&self, id: &str, parent: &str) -> Result<(), StoreError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        // Lock-free idempotence pre-check (`head` is a reader): the v1
        // child stamps its own head at birth, so the hub's fallback
        // rewrite usually finds the marker already in place and returns
        // WITHOUT ever contending on the child's flock.
        if replay::head_meta(&path)?.subagent_of.as_deref() == Some(parent) {
            return Ok(());
        }
        // Opened (and kept) only to prove the path is writable before
        // the lock; the rewrite below does its own I/O.
        let _file = OpenOptions::new().read(true).write(true).open(&path)?;
        let _lock = acquire_write_lock_with_retry(&path)?;
        let mut head = replay::head_meta(&path)?;
        if head.subagent_of.as_deref() == Some(parent) {
            return Ok(());
        }
        head.subagent_of = Some(parent.to_string());
        // Rebuild line 2 exactly the way `create` wrote it (see create's
        // patch construction): the same TrajectoryPatch shape, with the
        // marker folded into parent_trajectory_id/parent_reason.
        let patch = AtifRecord::Event {
            session_id: Some(id.to_string()),
            trajectory_id: Some(id.to_string()),
            event: Box::new(crate::atif::TrajectoryEvent {
                event_id: "head".into(),
                timestamp: head.started_at,
                response_id: None,
                branch: None,
                trajectory: Some(crate::atif::TrajectoryPatch {
                    status: Some("running".into()),
                    error: None,
                    parent_trajectory_id: head.forked_from.clone().or(head.subagent_of.clone()),
                    parent_reason: head.parent_reason().map(str::to_owned),
                    agent: Some(crate::atif::AgentMetadata {
                        name: "buran".into(),
                        version: Some(env!("CARGO_PKG_VERSION").into()),
                        model: Some(crate::atif::ModelMetadata {
                            name: Some(head.model.clone()),
                            provider: Some(head.provider.clone()),
                        }),
                    }),
                    environments: Some(vec![crate::atif::EnvironmentDefinition {
                        name: None,
                        os: None,
                        cwd: Some(head.cwd.to_string_lossy().into_owned()),
                        vcs: None,
                    }]),
                    extensions: head.project_id.map(|pid| {
                        serde_json::Value::Object({
                            let mut ext = serde_json::Map::new();
                            ext.insert(
                                format!("{}/project_id", crate::atif::BURAN_NS),
                                serde_json::Value::String(pid.to_string()),
                            );
                            ext
                        })
                    }),
                }),
                step: None,
                action: None,
            }),
        };
        let line = serde_json::to_string(&patch).map_err(|e| StoreError::Corrupt {
            path: path.clone(),
            reason: format!("head patch serialize: {e}"),
        })?;
        // The rewritten line lands EXACTLY on line 2's extent: seek to
        // the end of line 1, pad/trim to the old line-2 length is not
        // needed — the head patch's own length changes are handled by
        // rewriting the whole head pair below.
        self.rewrite_head_pair(&path, &line)?;
        Ok(())
    }

    /// Rewrite lines 1–2 (meta + trajectory head patch) in place. The
    /// rest of the file (body) is shifted with `copy` from a read pass;
    /// the write lock serializes against concurrent appends (an
    /// in-flight `SessionFile` append would race the body shift, so the
    /// caller must only use this on a transcript whose append handle is
    /// either not yet handed out or already idle between writes). The
    /// hub's spawn-path stamp is the contended case: the child's writer
    /// holds the flock for the child's whole life, so
    /// `set_subagent_parent` takes it via the bounded retry and the
    /// rewrite lands in the gap between the child's appends (the child's
    /// appends themselves are serialized by the same flock).
    fn rewrite_head_pair(&self, path: &Path, line2: &str) -> Result<(), StoreError> {
        use std::io::{Read as _, Write as _};
        let mut meta_line = String::new();
        let mut body = Vec::new();
        {
            let mut reader = BufReader::new(File::open(path)?);
            // Line 1 (meta) is kept verbatim; line 2 (the OLD head
            // patch) is replaced; everything after is the untouched
            // body.
            reader.read_line(&mut meta_line)?;
            let mut discarded = String::new();
            reader.read_line(&mut discarded)?;
            reader.read_to_end(&mut body)?;
        }
        let mut out = Vec::with_capacity(meta_line.len() + line2.len() + body.len());
        out.extend_from_slice(meta_line.as_bytes());
        out.extend_from_slice(line2.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&body);
        let mut file = OpenOptions::new().write(true).open(path)?;
        file.set_len(0)?;
        file.write_all(&out)?;
        file.flush()?;
        Ok(())
    }

    pub fn fork(&self, id: &str, mut fork_head: SessionHead) -> Result<SessionFile, StoreError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        fork_head.forked_from = Some(id.to_string());
        // Replay BEFORE create: a corrupt mid-file source must fail the
        // fork without leaving an orphan fork file behind (a fresh head
        // alone in the catalog).
        let records = replay::replay(&path)?;
        let mut new_file = self.create(fork_head)?;
        for record in records {
            // The original head lines (meta + trajectory patch) are
            // replaced by the fresh ones; everything else copies.
            if matches!(record, AtifRecord::Meta { .. }) {
                continue;
            }
            if let AtifRecord::Event { event, .. } = &record
                && event.trajectory.is_some()
            {
                continue; // head trajectory patch
            }
            new_file.append(&record)?;
        }
        Ok(new_file)
    }

    pub fn remove(&self, id: &str) -> Result<(), StoreError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        fs::remove_file(path)?;
        Ok(())
    }

    /// Max UUIDv7 filename == most recent session. No file reads.
    pub fn latest(&self) -> Result<Option<String>, StoreError> {
        Ok(self.list()?.pop().map(|s| s.id))
    }
}

/// One serialized ATIF record as one line. Shared by `create` (head
/// lines) and `SessionFile::append` (turn traffic).
fn write_line(file: &mut File, record: &AtifRecord) -> Result<(), StoreError> {
    let line = serde_json::to_string(record).map_err(|e| StoreError::Corrupt {
        path: PathBuf::new(),
        reason: format!("serialize: {e}"),
    })?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

pub struct SessionFile {
    id: String,
    path: PathBuf,
    file: File,
    /// Advisory write lock (`flock`/`OFD`) held for the handle's entire
    /// lifetime. Never read directly — its purpose is the OS-level guard:
    /// dropping the `SessionFile` (or its `spawn_writer` owner) releases
    /// the lock. Readers take no lock.
    #[allow(dead_code)]
    lock: fd_lock::RwLock<File>,
}

/// Takes the advisory write lock on `path`'s transcript. Non-blocking: a
/// contended transcript surfaces as [`StoreError::Locked`] instead of
/// hanging the caller.
///
/// The guard is intentionally forgotten rather than stored: `fd_lock`'s
/// write guard borrows the `RwLock`, so it cannot live inside the returned
/// struct. An `flock` persists until *every* fd of the owning open file
/// description closes — skipping the guard's `unlock` keeps the lock held
/// for as long as the returned `RwLock` (which owns the locked fd) stays
/// alive; dropping it closes the fd and releases the lock.
fn acquire_write_lock(path: &std::path::Path) -> Result<fd_lock::RwLock<File>, StoreError> {
    // Read+write so the lock works on every platform fd-lock supports
    // (Windows' LockFileEx wants a writable handle).
    let mut lock = fd_lock::RwLock::new(OpenOptions::new().read(true).write(true).open(path)?);
    try_write_lock(&mut lock, path)?;
    Ok(lock)
}

/// The contention window `set_subagent_parent` accepts: five
/// `try_write` attempts, 500 ms apart (~2.5 s ceiling). The contender is
/// the child's own transcript writer — the spawn handshake returns as
/// soon as `session/new` answers, while the child's writer task opens
/// the file and takes the flock microseconds later, holds it for the
/// child's whole life, and releases only between appends. The retry
/// bridges that startup skew; it is bounded so a genuinely deadlocked
/// holder surfaces as `Locked` instead of hanging the spawn. The lock is
/// a cross-process `flock` (fd-lock), so a separate child process is a
/// real contender — an in-process mutex would not even see it.
const STAMP_RETRY_ATTEMPTS: u32 = 5;
const STAMP_RETRY_DELAY_MS: u64 = 500;

/// Bounded-blocking variant of [`acquire_write_lock`]: retries the
/// non-blocking `try_write` a few times over a few seconds. Exists for
/// the subagent-parent stamp, whose normal production ordering puts it
/// in direct contention with the freshly spawned child's writer.
fn acquire_write_lock_with_retry(
    path: &std::path::Path,
) -> Result<fd_lock::RwLock<File>, StoreError> {
    let mut lock = fd_lock::RwLock::new(OpenOptions::new().read(true).write(true).open(path)?);
    for attempt in 0..STAMP_RETRY_ATTEMPTS {
        // Forget the guard inside the map: the borrowed temporary must
        // die before `lock` moves into the return value.
        match lock.try_write().map(std::mem::forget) {
            Ok(()) => return Ok(lock),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if attempt + 1 < STAMP_RETRY_ATTEMPTS {
                    std::thread::sleep(std::time::Duration::from_millis(STAMP_RETRY_DELAY_MS));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(StoreError::Locked {
        path: path.to_path_buf(),
    })
}

/// Non-blocking write-lock attempt; `WouldBlock` maps to
/// [`StoreError::Locked`]. The guard is forgotten rather than stored —
/// `fd_lock`'s write guard borrows the `RwLock`, so it cannot live inside
/// the owning struct. An `flock` persists until *every* fd of the owning
/// open file description closes, so forgetting the guard keeps the lock
/// held for as long as the `RwLock` (which owns the locked fd) stays
/// alive; dropping it closes the fd and releases the lock.
fn try_write_lock(
    lock: &mut fd_lock::RwLock<File>,
    path: &std::path::Path,
) -> Result<(), StoreError> {
    match lock.try_write() {
        Ok(guard) => {
            std::mem::forget(guard);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(StoreError::Locked {
            path: path.to_path_buf(),
        }),
        Err(e) => Err(e.into()),
    }
}

impl SessionFile {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// One record, one line, written immediately (no BufWriter — records
    /// are rare; crash tolerance and simplicity beat micro-buffering).
    /// Writes at the cursor `create`/`open` left positioned past the last
    /// good line; `write_all` advances it, so successive appends are
    /// strictly sequential.
    pub fn append(&mut self, record: &AtifRecord) -> Result<(), StoreError> {
        let line = serde_json::to_string(record).map_err(|e| StoreError::Corrupt {
            path: self.path.clone(),
            reason: format!("serialize: {e}"),
        })?;
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        Ok(())
    }
}
