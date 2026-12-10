//! ATIF v2.0 types (ADR 0014): the subset of the Agent Trajectory
//! Interchange Format buran writes natively.
//!
//! Scope: the `"events"` document shape (`.atif-e.jsonl`) — the line
//! envelope (`AtifRecord`), the `meta` header, and the event payloads
//! buran emits (`TrajectoryPatch` heads, `Step` and `Action` traffic,
//! `CompactionInfo`, `ApprovalInfo`, metrics). Consolidation
//! (`"trajectories"` documents) lives in the export path and reuses these
//! types. Extension payloads from buran are keyed `dev.buran.v1`
//! (reverse-DNS, per RFC 0004 §Extensions).
//!
//! Reference: harbor RFC 0004 PR #4134, fixture lines pinned in buran's
//! tests come verbatim from Supplemental 0004-B.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Reverse-DNS namespace every buran-specific payload lives under (ADR 0014).
pub const BURAN_NS: &str = "dev.buran.v1";

/// Structured error (RFC: `ErrorInfo`). Serde keeps the wire object
/// `{code?, message?}`; the plain-string form some older files carry is
/// NOT accepted — errors are objects per the RFC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ErrorInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

/// Line 1 of every ATIF v2.0 file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentMeta {
    pub schema_version: String, // "ATIF-v2.0"
    pub document_type: DocumentType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_time: Option<jiff::Timestamp>,
    // Unknown meta fields MUST be ignored (RFC reader rules); serde's
    // default tolerance covers this — add a catch-all only when needed.
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocumentType {
    Events,
    Trajectories,
}

/// One NDJSON line. Only the variants buran writes/reads are modeled;
/// unknown `type` values are skipped by the reader (RFC rule).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AtifRecord {
    Meta {
        meta: DocumentMeta,
    },
    /// `EventRecord`: routing ids on the envelope, payload inside.
    Event {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trajectory_id: Option<String>,
        event: Box<TrajectoryEvent>,
    },
    /// Buran events docs carry no session/trajectory/step body rows, but
    /// the export path (consolidation) emits them; modeled here so the
    /// reader can skip foreign files' rows without a second type.
    #[serde(rename = "session")]
    Session {
        session_id: String,
        session: Value,
    },
    #[serde(rename = "trajectory")]
    Trajectory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        trajectory_id: String,
        trajectory: Value,
    },
    #[serde(rename = "step")]
    Step {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        trajectory_id: String,
        step: Value,
    },
    Extension {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trajectory_id: Option<String>,
        extension: ExtensionPayload,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionPayload {
    pub namespace: String,
    pub data: Value,
}

/// The inner event payload: exactly one of `session` / `trajectory` /
/// `step` / `action` plus the optional standalone-or-step-paired `branch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TrajectoryEvent {
    pub event_id: String,
    pub timestamp: jiff::Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<EventBranch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory: Option<TrajectoryPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<Box<Step>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    // `session` patches (SessionPatch) are not emitted by buran; unknown
    // fields on TrajectoryEvent itself are ignored by serde defaults.
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct EventBranch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Head/enrichment patch for the trajectory (R1 in the consolidation
/// algorithm): agent identity, environment, lineage, lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TrajectoryPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>, // running | completed | failed | cancelled
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_trajectory_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_reason: Option<String>, // fork | subagent | ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environments: Option<Vec<EnvironmentDefinition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentMetadata {
    pub name: String, // "buran"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ModelMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct EnvironmentDefinition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcs: Option<VcsState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct VcsState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
}

/// One logical turn slice. Buran's writer emits text-only content parts
/// (ACP text traffic); `type` is populated (we are a strict writer).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<u64>, // derived; omitted in events
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<jiff::Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<jiff::Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ContentPart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<Action>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<StepMetrics>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    System,
    User,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ContentPart {
    /// `type` is optional in `"events"` (spec: inferred from the populated
    /// key); buran is a strict writer and always sets it, but reader
    /// tolerance for foreign events docs requires a default.
    #[serde(
        rename = "type",
        default = "default_content_type",
        skip_serializing_if = "Option::is_none"
    )]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Omitted `type` on a text part (inferred per spec).
fn default_content_type() -> Option<String> {
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Action {
    pub action_id: String,
    /// Wire `type`: buran writes `"tool"` on declarations.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<ContentPart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errored: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<jiff::Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<jiff::Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical: Option<Value>, // canonical.mcp first (ADR 0014); typed variants later
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ApprovalInfo {
    pub decision: String,  // approved | rejected | timeout
    pub authority: String, // user | agent | policy
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_time: Option<jiff::Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CompactionInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>, // limit | manual | agent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary: Option<String>, // replace
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
}

/// Inclusive-token metrics (RFC invariant: input >= cache_read + cache_write).
/// OpenAI-compatible endpoints already report inclusive input/output, so
/// buran maps them 1:1; `cached_tokens` becomes `cache_read_tokens`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct StepMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>, // RFC: number
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
}
