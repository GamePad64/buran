//! `buran sessions export <id>`: consolidate the events document into an
//! ATIF v2.0 `"trajectories"` document (ADR 0014 §7 — the RFC's Phase 1–3
//! subset for buran's linear streams).

use buran_core::atif::emit;
use buran_core::llm::types::ChatMessage;
use buran_core::store::{SessionHead, Store};

fn head() -> SessionHead {
    SessionHead {
        model: "m".into(),
        provider: "p".into(),
        started_at: "2026-11-29T00:00:00Z".parse().unwrap(),
        cwd: "/w".into(),
        forked_from: None,
        subagent_of: None,
    }
}

/// Build a session with one full turn (user, assistant+tool, tool output,
/// usage) and export it.
#[test]
fn export_consolidates_events_into_a_trajectories_document() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut f = store.create(head()).unwrap();
    let id = f.id().to_string();

    f.append(&emit::message_event(&id, &ChatMessage::user("run it")))
        .unwrap();
    f.append(&emit::message_event(
        &id,
        &ChatMessage::assistant_with_tool_calls(vec![buran_core::llm::types::ToolCallReq {
            id: "call_1".into(),
            ty: buran_core::llm::types::FunctionType::Function,
            function: buran_core::llm::types::FunctionCall {
                name: "fs/read".into(),
                arguments: r#"{"path":"x"}"#.into(),
            },
        }]),
    ))
    .unwrap();
    f.append(&emit::message_event(
        &id,
        &ChatMessage::tool("call_1", "file text"),
    ))
    .unwrap();
    f.append(&emit::message_event(&id, &ChatMessage::assistant("done")))
        .unwrap();
    f.append(&emit::usage_event(
        &id,
        &buran_core::llm::types::Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
        },
    ))
    .unwrap();
    drop(f);

    let out = dir.path().join("export.atif.jsonl");
    buran_agent::run::sessions_export_for_test(&store, &id, &out).unwrap();

    let text = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // Line 1: meta with document_type trajectories.
    assert_eq!(lines[0]["type"], "meta");
    assert_eq!(lines[0]["meta"]["schema_version"], "ATIF-v2.0");
    assert_eq!(lines[0]["meta"]["document_type"], "trajectories");

    // The trajectory row precedes its steps; steps are contiguous 1..N
    // with derived step_ids, and the tool call + output are colocated on
    // ONE step's Action (the whole point of consolidation).
    let kinds: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(kinds[0], "meta");
    let traj_idx = kinds.iter().position(|k| *k == "trajectory").unwrap();
    let step_positions: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == "step")
        .map(|(i, _)| i)
        .collect();
    assert!(step_positions.iter().all(|p| *p > traj_idx));

    // Steps: 1=user, 2=agent(tools), 3=agent(text). Consolidation folds
    // the assistant-with-tools + its output into one step per R7+R2, and
    // usage attaches to the last agent step's metrics per R9 (not its
    // own step — R9 is an attach rule, not an open rule).
    let step_ids: Vec<u64> = lines
        .iter()
        .filter(|l| l["type"] == "step")
        .map(|l| l["step"]["step_id"].as_u64().unwrap())
        .collect();
    assert_eq!(step_ids, vec![1, 2, 3]);

    // The tool call and its output live on the same step.
    let tool_step = lines
        .iter()
        .find(|l| l["type"] == "step" && l["step"].get("actions").is_some())
        .expect("a step carrying actions");
    let actions = tool_step["step"]["actions"].as_array().unwrap();
    assert_eq!(actions[0]["action_id"], "call_1");
    assert_eq!(actions[0]["name"], "fs/read");
    assert_eq!(
        actions[0]["output"][0]["text"], "file text",
        "output colocated on the action"
    );

    // stop_reason + metrics consolidated on the final agent step.
    let last_step = lines.iter().rev().find(|l| l["type"] == "step").unwrap();
    assert_eq!(last_step["step"]["stop_reason"], "completed");
    assert_eq!(last_step["step"]["metrics"]["input_tokens"], 10);
}

#[test]
fn export_of_unknown_id_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let out = dir.path().join("x.atif.jsonl");
    assert!(buran_agent::run::sessions_export_for_test(&store, "no-such-id", &out).is_err());
}
