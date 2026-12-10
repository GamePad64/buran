//! fold tests: ATIF events → conversation state (ADR 0014 resume path).

use super::fold::fold_history;
use super::{Action, AtifRecord, ContentPart, Source, Step, TrajectoryEvent};
use crate::llm::types::Role;

fn user_step(text: &str) -> AtifRecord {
    event(Step {
        step_id: None,
        source: Source::User,
        start_time: None,
        end_time: None,
        content: Some(vec![ContentPart {
            ty: Some("text".into()),
            text: Some(text.into()),
        }]),
        actions: None,
        compaction: None,
        stop_reason: None,
        error: None,
        metrics: None,
    })
}

fn agent_text_step(text: &str) -> AtifRecord {
    event(Step {
        step_id: None,
        source: Source::Agent,
        start_time: None,
        end_time: None,
        content: Some(vec![ContentPart {
            ty: Some("text".into()),
            text: Some(text.into()),
        }]),
        actions: None,
        compaction: None,
        stop_reason: None,
        error: None,
        metrics: None,
    })
}

fn agent_tool_step(call_id: &str, tool: &str, args: &str) -> AtifRecord {
    event(Step {
        step_id: None,
        source: Source::Agent,
        start_time: None,
        end_time: None,
        content: None,
        actions: Some(vec![Action {
            action_id: call_id.into(),
            ty: Some("tool".into()),
            name: Some(tool.into()),
            arguments: Some(serde_json::from_str(args).unwrap()),
            output: None,
            errored: None,
            approval: None,
            start_time: None,
            end_time: None,
            canonical: None,
        }]),
        compaction: None,
        stop_reason: Some("tools".into()),
        error: None,
        metrics: None,
    })
}

fn action_output(call_id: &str, text: &str) -> AtifRecord {
    AtifRecord::Event {
        session_id: None,
        trajectory_id: None,
        event: Box::new(TrajectoryEvent {
            event_id: format!("out-{call_id}"),
            timestamp: "2026-11-29T00:00:00Z".parse().unwrap(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: None,
            action: Some(Action {
                action_id: call_id.into(),
                ty: None,
                name: None,
                arguments: None,
                output: Some(vec![ContentPart {
                    ty: Some("text".into()),
                    text: Some(text.into()),
                }]),
                errored: Some(false),
                approval: None,
                start_time: None,
                end_time: None,
                canonical: None,
            }),
        }),
    }
}

fn compaction_step(summary: &str) -> AtifRecord {
    event(Step {
        step_id: None,
        source: Source::System,
        start_time: None,
        end_time: None,
        content: None,
        actions: None,
        compaction: Some(crate::atif::CompactionInfo {
            trigger: Some("manual".into()),
            boundary: Some("replace".into()),
            summary: Some(summary.into()),
            tokens_before: None,
            tokens_after: None,
        }),
        stop_reason: None,
        error: None,
        metrics: None,
    })
}

fn event(step: Step) -> AtifRecord {
    AtifRecord::Event {
        session_id: Some("s".into()),
        trajectory_id: Some("s".into()),
        event: Box::new(TrajectoryEvent {
            event_id: "e".into(),
            timestamp: "2026-11-29T00:00:00Z".parse().unwrap(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: Some(Box::new(step)),
            action: None,
        }),
    }
}

#[test]
fn user_and_agent_text_fold_into_history() {
    let (history, points, _) = fold_history(&[user_step("hi"), agent_text_step("hello!")]);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, Role::User);
    assert_eq!(history[0].content.as_deref(), Some("hi"));
    assert_eq!(history[1].role, Role::Assistant);
    assert!(points.is_empty());
}

#[test]
fn tool_call_and_output_fold_into_assistant_plus_tool_message() {
    let (history, _, _) = fold_history(&[
        user_step("run it"),
        agent_tool_step("call_1", "fs/read_file", r#"{"path":"x.rs"}"#),
        action_output("call_1", "file contents"),
    ]);
    assert_eq!(history.len(), 3);
    let assistant = &history[1];
    assert_eq!(assistant.role, Role::Assistant);
    assert_eq!(assistant.tool_calls.len(), 1);
    assert_eq!(assistant.tool_calls[0].id, "call_1");
    assert_eq!(assistant.tool_calls[0].function.name, "fs/read_file");
    // Arguments round-trip through the JSON-string wire shape.
    assert_eq!(
        assistant.tool_calls[0].function.arguments,
        r#"{"path":"x.rs"}"#
    );
    let tool_result = &history[2];
    assert_eq!(tool_result.role, Role::Tool);
    assert_eq!(tool_result.tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(tool_result.content.as_deref(), Some("file contents"));
}

#[test]
fn compaction_step_becomes_boundary_and_summary() {
    let (history, points, summaries) = fold_history(&[
        user_step("a"),
        agent_text_step("b"),
        compaction_step("summary of a and b"),
        user_step("c"),
    ]);
    assert_eq!(history.len(), 3); // compaction is not a conversation message
    assert_eq!(points, vec![2]);
    assert_eq!(summaries, vec![Some("summary of a and b".to_string())]);
}

#[test]
fn meta_and_foreign_records_are_ignored() {
    let records = vec![
        AtifRecord::Meta {
            meta: crate::atif::DocumentMeta {
                schema_version: "ATIF-v2.0".into(),
                document_type: crate::atif::DocumentType::Events,
                create_time: None,
            },
        },
        user_step("hi"),
    ];
    let (history, _, _) = fold_history(&records);
    assert_eq!(history.len(), 1);
}
