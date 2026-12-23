//! One session's view ingest: actor `ClientEvent`s drive a `ui::App`.
//! Extracted verbatim from the single-session loop so the multi loop
//! renders the same rich view (spec: 2026-12-21-tui-single-cycle-design).

use crate::acp_client::ClientEvent;
use crate::ui::App;

pub fn apply_client_event(app: &mut App, evt: ClientEvent) {
    match evt {
        ClientEvent::Text(chunk) => app.append_assistant(&chunk),
        ClientEvent::UserText(chunk) => app.push_user(&chunk),
        ClientEvent::Question(question) => app.question = Some(question),
        // The question settled hub-wide (another subscriber answered, or
        // the forward failed): close the modal. Check the id before
        // taking — an unrelated resolution must leave the modal parked.
        ClientEvent::PermissionResolved { request_id } => {
            if app
                .question
                .as_ref()
                .is_some_and(|q| q.request_id() == request_id)
                && let Some(q) = app.question.take()
            {
                app.push_permission(&q, "resolved elsewhere");
            }
        }
        // Tool-call transparency (ADR 0012 sibling): under allow_all no
        // modal asks — the transcript shows calls.
        ClientEvent::ToolCallStarted { title } => app.push_tool_call(&title, None, None),
        ClientEvent::ToolCallOutput { text } => app.append_tool_output(&text),
        ClientEvent::ToolCallFinished {
            call_id,
            status,
            diff,
        } => app.push_tool_call(&call_id, Some(status), diff),
        // End-of-turn context usage: updates the status bar's rightmost block.
        ClientEvent::Usage { used, size } => {
            let info = app.session_info.get_or_insert_with(Default::default);
            info.context_used = Some(used);
            info.context_size = size;
        }
        // The command registry: replaces the menu rows wholesale. An open
        // menu closes — its rows may no longer exist.
        ClientEvent::Commands(rows) => {
            app.commands = rows;
            app.menu_selected = None;
            app.menu_focus = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_client::{ClientEvent, PermissionQuestion};
    use crate::ui::App;

    #[test]
    fn text_appends_user_text_pushes_question_parks() {
        let mut app = App::default();
        apply_client_event(&mut app, ClientEvent::Text("hi".into()));
        apply_client_event(&mut app, ClientEvent::UserText("me".into()));
        // Assistant text merges into one entry; user text is its own line.
        assert_eq!(app.entries.len(), 2);

        let (reply_tx, _reply_rx) = tokio::sync::mpsc::channel(1);
        let q = PermissionQuestion::new(7, serde_json::json!({}), reply_tx);
        apply_client_event(&mut app, ClientEvent::Question(q));
        assert!(app.question.is_some());
    }

    #[test]
    fn resolved_closes_only_matching_question() {
        let mut app = App::default();
        let (reply_tx, _rx) = tokio::sync::mpsc::channel(1);
        app.question = Some(PermissionQuestion::new(7, serde_json::json!({}), reply_tx));
        apply_client_event(&mut app, ClientEvent::PermissionResolved { request_id: 9 });
        assert!(
            app.question.is_some(),
            "unrelated resolution must not close"
        );
        apply_client_event(&mut app, ClientEvent::PermissionResolved { request_id: 7 });
        // Settled hub-wide: the modal closes with a note.
        assert!(app.question.is_none());
    }

    #[test]
    fn tool_calls_and_usage_fill_the_status_bar() {
        let mut app = App::default();
        apply_client_event(
            &mut app,
            ClientEvent::ToolCallStarted { title: "ls".into() },
        );
        apply_client_event(&mut app, ClientEvent::ToolCallOutput { text: "a".into() });
        apply_client_event(
            &mut app,
            ClientEvent::ToolCallFinished {
                call_id: "ls".into(),
                status: "completed".into(),
                diff: None,
            },
        );
        assert!(!app.entries.is_empty());
        apply_client_event(
            &mut app,
            ClientEvent::Usage {
                used: 100,
                size: 1000,
            },
        );
        let info = app.session_info.expect("usage creates session_info");
        assert_eq!(info.context_used, Some(100));
        assert_eq!(info.context_size, 1000);
    }
}
