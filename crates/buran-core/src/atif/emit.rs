//! Event constructors the server layer emits (ADR 0014 writer side).
//! One turn's persistence: user step, agent step(s) with actions,
//! action output updates, metrics-only steps, compaction steps.

use crate::atif::{Action, AtifRecord, ContentPart, Source, Step, TrajectoryEvent};
<<<<<<< HEAD:crates/buran-core/src/atif/emit.rs
use crate::llm::{ChatMessage, Role, Usage};
use crate::store::rfc3339_now;
=======
use crate::llm::types::{ChatMessage, Role, Usage};
use crate::store::timestamp_now;
>>>>>>> main:crates/buran/src/atif/emit.rs

/// Monotonic event id within this process (per-session id space —
/// event ids only need uniqueness within one trajectory; the counter is
/// namespaced by the session/turn pair in the id itself).
pub fn next_event_id(session: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{session}-ev-{n}")
}

fn wrap(session: &str, event: TrajectoryEvent) -> AtifRecord {
    AtifRecord::Event {
        session_id: Some(session.to_string()),
        trajectory_id: Some(session.to_string()),
        event: Box::new(event),
    }
}

fn text_part(text: &str) -> ContentPart {
    ContentPart {
        ty: Some("text".into()),
        text: Some(text.to_string()),
    }
}

/// One conversation message as one step event (the server's
/// post-turn bulk persistence path: history messages in order).
pub fn message_event(session: &str, message: &ChatMessage) -> AtifRecord {
    let source = match message.role {
        Role::System => Source::System,
        Role::User => Source::User,
        Role::Assistant | Role::Tool => Source::Agent,
    };
    // Tool result: R2 action output update keyed by tool_call_id.
    if let (Some(tool_call_id), Some(text)) = (&message.tool_call_id, &message.content) {
        return wrap(
            session,
            TrajectoryEvent {
                event_id: next_event_id(session),
                timestamp: timestamp_now(),
                response_id: None,
                branch: None,
                trajectory: None,
                step: None,
                action: Some(Action {
                    action_id: tool_call_id.clone(),
                    ty: None,
                    name: None,
                    arguments: None,
                    output: Some(vec![text_part(text)]),
                    errored: None,
                    approval: None,
                    start_time: None,
                    end_time: Some(timestamp_now()),
                    canonical: None,
                }),
            },
        );
    }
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
    wrap(
        session,
        TrajectoryEvent {
            event_id: next_event_id(session),
            timestamp: timestamp_now(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: Some(Box::new(Step {
                step_id: None,
                source,
                start_time: None,
                end_time: None,
                content: message.content.as_deref().map(|t| vec![text_part(t)]),
                actions,
                compaction: None,
                stop_reason: (!message.tool_calls.is_empty()).then_some("tools".to_string()),
                error: None,
                metrics: None,
            })),
            action: None,
        },
    )
}

/// End-of-turn usage as a metrics-only agent step event (R9 shape).
pub fn usage_event(session: &str, usage: &Usage) -> AtifRecord {
    wrap(
        session,
        TrajectoryEvent {
            event_id: next_event_id(session),
            timestamp: timestamp_now(),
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
                    input_tokens: Some(usage.prompt_tokens),
                    output_tokens: Some(usage.completion_tokens),
                    cache_read_tokens: None,
                    cost_usd: None,
                    response_id: None,
                }),
            })),
            action: None,
        },
    )
}

/// Compaction boundary as a system step with `Step.compaction`
/// (replaces the old `CompactionPoint` record).
pub fn compaction_event(
    session: &str,
    trigger: &str,
    summary: &str,
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
) -> AtifRecord {
    wrap(
        session,
        TrajectoryEvent {
            event_id: next_event_id(session),
            timestamp: timestamp_now(),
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
                    trigger: Some(trigger.to_string()),
                    boundary: Some("replace".into()),
                    summary: Some(summary.to_string()),
                    tokens_before,
                    tokens_after,
                }),
                stop_reason: None,
                error: None,
                metrics: None,
            })),
            action: None,
        },
    )
}
