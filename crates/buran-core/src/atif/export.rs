//! Consolidation: events document → trajectories document (ADR 0014 §7).
//! The RFC's Stream Consolidation Algorithm, Phase 1–3 subset for buran's
//! linear writer: no branch machinery (buran never emits `branch`), one
//! trajectory per file, R-rules simplified to a sequential fold.

use std::io::Write;
use std::path::Path;

use super::{Action, AtifRecord, Source, Step, TrajectoryEvent};
use crate::store::Store;

/// Consolidate one session's events document into a `.atif.jsonl`
/// `"trajectories"` document at `out`.
pub fn export(store: &Store, id: &str, out: &Path) -> Result<(), crate::store::StoreError> {
    let (_, records) = store.open(id)?;
    let mut file = std::fs::File::create(out)?;
    let mut line = String::new();

    // Line 1: meta, document_type trajectories.
    let meta = serde_json::json!({
        "type": "meta",
        "meta": {
            "schema_version": "ATIF-v2.0",
            "document_type": "trajectories",
            "create_time": crate::store::rfc3339_now(),
        }
    });
    line.push_str(&meta.to_string());
    line.push('\n');

    // The trajectory row: from the head patch (first trajectory event).
    let head_patch = records.iter().find_map(|r| match r {
        AtifRecord::Event { event, .. } => event.trajectory.as_ref().map(|_| event),
        _ => None,
    });
    let trajectory_row = match head_patch {
        Some(event) => {
            let patch = event.trajectory.as_ref().unwrap();
            serde_json::json!({
                "type": "trajectory",
                "session_id": id,
                "trajectory_id": id,
                "trajectory": patch,
            })
        }
        None => serde_json::json!({
            "type": "trajectory",
            "session_id": id,
            "trajectory_id": id,
            "trajectory": {},
        }),
    };
    line.push_str(&trajectory_row.to_string());
    line.push('\n');

    // Steps: fold events (R-subset). One fold state machine pass, then
    // number steps 1..N and emit.
    let steps = fold_steps(&records);
    let mut step_id = 0u64;
    for step in steps {
        step_id += 1;
        let mut value =
            serde_json::to_value(&step).map_err(|e| crate::store::StoreError::Corrupt {
                path: out.to_path_buf(),
                reason: format!("serialize step: {e}"),
            })?;
        value["step_id"] = serde_json::json!(step_id);
        let record = serde_json::json!({
            "type": "step",
            "session_id": id,
            "trajectory_id": id,
            "step": value,
        });
        line.push_str(&record.to_string());
        line.push('\n');
    }

    file.write_all(line.as_bytes())?;
    Ok(())
}

/// The sequential fold (R6/R7/R2/R9/R10 subset for linear streams):
/// - user/system steps open their own steps (R3/R4);
/// - the FIRST agent content or action event opens an agent step (R6);
/// - following agent slices with the same turn merge into it (R7);
/// - action output updates attach to the action inside the open step
///   (R2) — but when the output arrives after a step already emitted
///   agent TEXT (a closed observation), a NEW step opens (R10);
/// - metrics-only agent events attach to the current step's metrics (R9).
///
/// Compaction system steps pass through as their own steps.
fn fold_steps(records: &[AtifRecord]) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut actions_by_id: std::collections::HashMap<String, Action> =
        std::collections::HashMap::new();

    for record in records {
        let AtifRecord::Event { event, .. } = record else {
            continue;
        };
        let TrajectoryEvent { step, action, .. } = event.as_ref();

        if let Some(action) = action {
            // R2: in-place update on a declared action, wherever it
            // lives — BOTH in the index and in the owning step's
            // actions[] (the step owns the emitted copy; the index keeps
            // the live one, so both must carry the update).
            if let Some(declared) = actions_by_id.get_mut(&action.action_id) {
                merge_action(declared, action);
            }
            for step in steps.iter_mut() {
                if let Some(actions) = &mut step.actions {
                    for declared in actions.iter_mut() {
                        if declared.action_id == action.action_id {
                            merge_action(declared, action);
                        }
                    }
                }
            }
            continue;
        }

        let Some(step) = step else { continue };
        match step.source {
            Source::User | Source::System => {
                // R3: user/system steps are their own consolidated steps.
                steps.push(clone_step(step));
                // System steps with compaction pass through; their
                // declared actions (none today) would index here.
            }
            Source::Agent => {
                let metrics_only =
                    step.metrics.is_some() && step.content.is_none() && step.actions.is_none();
                if metrics_only {
                    // R9: attach usage to the most recent agent step. A
                    // turn that reached the usage event finished its LLM
                    // round cleanly: the consolidated step's stop reason
                    // is "completed" unless the slice carried one.
                    if let Some(last) = steps.last_mut() {
                        last.metrics = step.metrics.clone();
                        if last.stop_reason.is_none() {
                            last.stop_reason = Some("completed".into());
                        }
                    }
                    continue;
                }
                let opens_new = steps
                    .last()
                    .map(|last| {
                        // R7 merges into an open agent step that has no
                        // resolved actions yet; R10 opens a new one after
                        // the observation round closed.
                        last.source == Source::Agent && !step_resolved(last)
                    })
                    .unwrap_or(false);
                if opens_new {
                    let last = steps.last_mut().unwrap();
                    merge_step(last, step);
                    index_actions(last, &mut actions_by_id);
                } else {
                    // R6/R8/R10: open a fresh agent step.
                    let mut fresh = clone_step(step);
                    index_actions(&mut fresh, &mut actions_by_id);
                    steps.push(fresh);
                }
            }
        }
    }
    steps
}

/// An agent step is "resolved" when its actions carry output — the
/// observation round closed; the next agent content opens a new step.
fn step_resolved(step: &Step) -> bool {
    step.actions
        .as_ref()
        .is_some_and(|actions| actions.iter().any(|a| a.output.is_some()))
}

fn clone_step(step: &Step) -> Step {
    Step {
        step_id: None, // derived at emission
        source: step.source,
        start_time: step.start_time.clone(),
        end_time: step.end_time.clone(),
        content: step.content.clone(),
        actions: step.actions.clone(),
        compaction: step.compaction.clone(),
        stop_reason: step.stop_reason.clone(),
        error: step.error.clone(),
        metrics: step.metrics.clone(),
    }
}

fn merge_step(target: &mut Step, incoming: &Step) {
    if let Some(content) = &incoming.content {
        target
            .content
            .get_or_insert_with(Vec::new)
            .extend(content.iter().cloned());
    }
    if let Some(actions) = &incoming.actions {
        target
            .actions
            .get_or_insert_with(Vec::new)
            .extend(actions.iter().cloned());
    }
    if incoming.stop_reason.is_some() {
        target.stop_reason = incoming.stop_reason.clone();
    }
    if incoming.metrics.is_some() {
        target.metrics = incoming.metrics.clone();
    }
}

fn index_actions(step: &mut Step, index: &mut std::collections::HashMap<String, Action>) {
    if let Some(actions) = &step.actions {
        for action in actions {
            index.insert(action.action_id.clone(), action.clone());
        }
    }
}

fn merge_action(declared: &mut Action, update: &Action) {
    if let Some(output) = &update.output {
        declared
            .output
            .get_or_insert_with(Vec::new)
            .extend(output.iter().cloned());
    }
    if update.errored.is_some() {
        declared.errored = update.errored;
    }
    if update.end_time.is_some() {
        declared.end_time = update.end_time.clone();
    }
}
