//! Session store: one append-only file per session (ADR 0007 storage
//! model; wire format ATIF v2.0 events per ADR 0014). The directory
//! listing IS the catalog — no index file; any future index is a derived
//! cache (ADR 0007 policy).

mod replay;
mod writer;

pub use writer::{StoreCmd, WriterHandle};

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, Write};
use std::path::PathBuf;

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
        Ok(SessionFile { id, path, file })
    }

    /// Replays the transcript and returns an append handle positioned
    /// past the last good line. Torn final line: warning + stop (crash
    /// tolerance, ADR 0007); corrupt line elsewhere: fatal.
    pub fn open(&self, id: &str) -> Result<(SessionFile, Vec<AtifRecord>), StoreError> {
        let path = self.path_for(id);
        if !path.exists() {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let records = replay::replay(&path)?;
        // Truncate any torn tail so the next append starts on a clean
        // line boundary (Review Focus #5: torn tail + append must stay
        // valid). Read AND write — append(true) ignores seeks, so it
        // cannot coexist with the seek below — then position the cursor
        // at the append point: `append` is write_all on this cursor.
        let good_len = replay::good_prefix_len(&path)?;
        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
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

    /// Copies all records except the head; writes a fresh head carrying
    /// `forked_from`. The original file is never opened for writing —
    /// existence is checked on the path and replay runs on a read-only
    /// handle, so a torn tail on the source is NOT truncated as a side
    /// effect (a fork repairs nothing in the transcript it forks from).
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
}

impl SessionFile {
    pub fn id(&self) -> &str {
        &self.id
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
