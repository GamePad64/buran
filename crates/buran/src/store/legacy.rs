//! Legacy (pre-0014) transcript shim (ADR 0014 §8): old
//! `TranscriptRecord` files are upgraded IN MEMORY during replay — the
//! file on disk is never rewritten. New writes are always ATIF.

use crate::atif::{Action, AtifRecord, ContentPart, Source, Step, TrajectoryEvent};
use crate::session::TranscriptRecord;

/// The Metadata head becomes a synthetic trajectory-patch Event record so
/// downstream consumers see the same shape as ATIF files.
pub(super) fn to_atif_head(record: &TranscriptRecord) -> AtifRecord {
    let TranscriptRecord::Metadata(meta) = record else {
        unreachable!("caller checks for Metadata");
    };
    AtifRecord::Event {
        session_id: None,
        trajectory_id: None,
        event: Box::new(TrajectoryEvent {
            event_id: "head".into(),
            timestamp: meta.started_at.clone(),
            response_id: None,
            branch: None,
            trajectory: Some(crate::atif::TrajectoryPatch {
                status: Some("running".into()),
                error: None,
                parent_trajectory_id: meta.forked_from.clone().or(meta.subagent_of.clone()),
                parent_reason: meta
                    .forked_from
                    .is_some()
                    .then_some("fork")
                    .or(meta.subagent_of.is_some().then_some("subagent"))
                    .map(str::to_owned),
                agent: Some(crate::atif::AgentMetadata {
                    name: "buran".into(),
                    version: None,
                    model: Some(crate::atif::ModelMetadata {
                        name: Some(meta.model.clone()),
                        provider: Some(meta.provider.clone()),
                    }),
                }),
                environments: Some(vec![crate::atif::EnvironmentDefinition {
                    name: None,
                    os: None,
                    cwd: Some(meta.cwd.to_string_lossy().into_owned()),
                    vcs: None,
                }]),
                extensions: None,
            }),
            step: None,
            action: None,
        }),
    }
}

/// Body records → ATIF events. `Usage` becomes metrics-only agent-step
/// events (R9 shape); `CompactionPoint` becomes a system step with
/// `Step.compaction`. Returns `None` for records with no ATIF mapping
/// (the Metadata head — handled by [`to_atif_head`]).
pub(super) fn to_atif(record: &TranscriptRecord) -> Option<AtifRecord> {
    match record {
        TranscriptRecord::Metadata(_) => None, // head handled separately
        TranscriptRecord::Message(message) => Some(message_event(message)),
        TranscriptRecord::Usage {
            prompt_tokens,
            completion_tokens,
            ..
        } => Some(AtifRecord::Event {
            session_id: None,
            trajectory_id: None,
            event: Box::new(TrajectoryEvent {
                event_id: format!("legacy-usage-{prompt_tokens}-{completion_tokens}"),
                timestamp: String::new(),
                response_id: None,
                branch: None,
                trajectory: None,
                step: Some(Box::new(Step {
                    step_id: None,
                    source: Source::Agent,
                    start_time: None,
                    end_time: None,
                    content: None,
                    actions: None,
                    compaction: None,
                    stop_reason: None,
                    error: None,
                    metrics: Some(crate::atif::StepMetrics {
                        input_tokens: Some(*prompt_tokens),
                        output_tokens: Some(*completion_tokens),
                        cache_read_tokens: None,
                        cost_usd: None,
                        response_id: None,
                    }),
                })),
                action: None,
            }),
        }),
        TranscriptRecord::CompactionPoint {
            at_message,
            summary,
        } => Some(AtifRecord::Event {
            session_id: None,
            trajectory_id: None,
            event: Box::new(TrajectoryEvent {
                event_id: format!("legacy-compaction-{at_message}"),
                timestamp: String::new(),
                response_id: None,
                branch: None,
                trajectory: None,
                step: Some(Box::new(Step {
                    step_id: None,
                    source: Source::System,
                    start_time: None,
                    end_time: None,
                    content: None,
                    actions: None,
                    compaction: Some(crate::atif::CompactionInfo {
                        trigger: Some("manual".into()),
                        boundary: Some("replace".into()),
                        summary: summary.clone(),
                        tokens_before: None,
                        tokens_after: None,
                    }),
                    stop_reason: None,
                    error: None,
                    metrics: None,
                })),
                action: None,
            }),
        }),
    }
}

/// One ChatMessage → one step event. The folded-history reconstruction
/// (server/loadSession) consumes these through the same fold as native
/// ATIF events.
pub(super) fn message_event(message: &crate::llm::types::ChatMessage) -> AtifRecord {
    use crate::llm::types::Role;
    let source = match message.role {
        Role::System => Source::System,
        Role::User => Source::User,
        Role::Assistant | Role::Tool => Source::Agent,
    };
    let content = message.content.as_ref().map(|text| {
        vec![ContentPart {
            ty: Some("text".into()),
            text: Some(text.clone()),
        }]
    });
    let actions = (!message.tool_calls.is_empty()).then(|| {
        message
            .tool_calls
            .iter()
            .map(|call| Action {
                action_id: call.id.clone(),
                ty: Some("tool".into()),
                name: Some(call.function.name.clone()),
                arguments: serde_json::from_str(&call.function.arguments).ok().or(Some(
                    serde_json::Value::String(call.function.arguments.clone()),
                )),
                output: None,
                errored: None,
                approval: None,
                start_time: None,
                end_time: None,
                canonical: None,
            })
            .collect::<Vec<_>>()
    });
    // Tool result messages: role "tool" maps to an action output update
    // when a `tool_call_id` is present.
    if let (Some(tool_call_id), Some(text)) = (&message.tool_call_id, &message.content) {
        return AtifRecord::Event {
            session_id: None,
            trajectory_id: None,
            event: Box::new(TrajectoryEvent {
                event_id: format!("legacy-action-{tool_call_id}"),
                timestamp: String::new(),
                response_id: None,
                branch: None,
                trajectory: None,
                step: None,
                action: Some(Action {
                    action_id: tool_call_id.clone(),
                    ty: None,
                    name: None,
                    arguments: None,
                    output: Some(vec![ContentPart {
                        ty: Some("text".into()),
                        text: Some(text.clone()),
                    }]),
                    errored: None,
                    approval: None,
                    start_time: None,
                    end_time: None,
                    canonical: None,
                }),
            }),
        };
    }
    AtifRecord::Event {
        session_id: None,
        trajectory_id: None,
        event: Box::new(TrajectoryEvent {
            event_id: format!("legacy-{}", legacy_event_seq()),
            timestamp: String::new(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: Some(Box::new(Step {
                step_id: None,
                source,
                start_time: None,
                end_time: None,
                content,
                actions,
                compaction: None,
                stop_reason: (!message.tool_calls.is_empty()).then_some("tools".to_string()),
                error: None,
                metrics: None,
            })),
            action: None,
        }),
    }
}

/// Monotonic counter for legacy synthetic event ids (one process per
/// replay; uniqueness only needs to hold within a file).
fn legacy_event_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}
