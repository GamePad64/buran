//! Folding an ATIF events stream back into conversation state
//! (loadSession resume, ADR 0014). The R-rule subset buran's writer
//! emits: user/system steps → messages; agent steps → assistant
//! messages with tool calls; action output updates → tool messages;
//! system steps with `compaction` → compaction boundaries.

use crate::atif::{AtifRecord, Source, Step};
use crate::llm::types::{ChatMessage, Role, ToolCallReq};

/// Fold records into `(history, compaction_points, compaction_summaries)`
/// — the three pieces `SessionState` is built from.
pub fn fold_history(records: &[AtifRecord]) -> (Vec<ChatMessage>, Vec<usize>, Vec<Option<String>>) {
    let mut history: Vec<ChatMessage> = Vec::new();
    let mut compaction_points = Vec::new();
    let mut compaction_summaries = Vec::new();
    for record in records {
        let AtifRecord::Event { event, .. } = record else {
            continue; // meta and foreign row types are not conversation
        };
        if let Some(step) = &event.step {
            fold_step(
                step,
                &mut history,
                &mut compaction_points,
                &mut compaction_summaries,
            );
        }
        if let Some(action) = &event.action
            && let Some(output) = &action.output
        {
            // R2: action output update → tool result message.
            let text: String = output
                .iter()
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                history.push(ChatMessage::tool(action.action_id.clone(), text));
            }
        }
    }
    (history, compaction_points, compaction_summaries)
}

fn fold_step(
    step: &Step,
    history: &mut Vec<ChatMessage>,
    compaction_points: &mut Vec<usize>,
    compaction_summaries: &mut Vec<Option<String>>,
) {
    let text = step_text(step);
    match step.source {
        Source::User => {
            if !text.is_empty() {
                history.push(ChatMessage::user(text));
            }
        }
        Source::System => {
            // Two kinds of system steps: compaction boundaries (consumed
            // by the projection as boundary + summary) and in-band system
            // notes (the loop guard's cut note) that belong to the
            // conversation and must survive a resume.
            if let Some(compaction) = &step.compaction {
                compaction_points.push(history.len());
                compaction_summaries.push(compaction.summary.clone());
            } else if !text.is_empty() {
                history.push(ChatMessage::system(text));
            }
        }
        Source::Agent => {
            let actions = step.actions.as_deref().unwrap_or_default();
            if actions.is_empty() {
                if !text.is_empty() {
                    history.push(ChatMessage::assistant(text));
                }
            } else {
                // One assistant message carrying the tool calls; the
                // prose (if any) rides along as content, matching the
                // loop's `assistant_with_tool_calls` shape.
                let tool_calls: Vec<ToolCallReq> = actions
                    .iter()
                    .map(|action| ToolCallReq {
                        id: action.action_id.clone(),
                        ty: crate::llm::types::FunctionType::Function,
                        function: crate::llm::types::FunctionCall {
                            name: action.name.clone().unwrap_or_default(),
                            arguments: action
                                .arguments
                                .as_ref()
                                .map(serde_json::Value::to_string)
                                .unwrap_or_else(|| "{}".into()),
                        },
                    })
                    .collect();
                let mut message = ChatMessage::assistant_with_tool_calls(tool_calls);
                if !text.is_empty() {
                    message.content = Some(text);
                }
                history.push(message);
            }
        }
    }
}

/// Text of a step's content parts — replay-to-client helper.
pub fn step_text(step: &Step) -> String {
    step.content
        .as_ref()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Role mapping for replay rendering.
pub fn step_role(step: &Step) -> Role {
    match step.source {
        Source::System => Role::System,
        Source::User => Role::User,
        Source::Agent => Role::Assistant,
    }
}
