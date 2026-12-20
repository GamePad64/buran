//! Store tests for the ATIF events document (ADR 0014): meta head line,
//! trajectory-patch head event, appends, crash-tolerance rules carried
//! over from ADR 0007.

use super::*;
use crate::atif::{AtifRecord, Source, Step, TrajectoryEvent};

/// The head of a fresh session: line 1 meta, line 2 trajectory patch
/// carrying agent/env/lineage. Line 3+ is turn traffic.
#[test]
fn create_writes_meta_and_trajectory_head_lines() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let file = store
        .create(SessionHead {
            model: "m".into(),
            provider: "p".into(),
            started_at: "2026-11-29T00:00:00Z".into(),
            cwd: "/repo".into(),
            forked_from: None,
            subagent_of: None,
            project_id: None,
        })
        .unwrap();
    drop(file);

    let text = std::fs::read_to_string(dir.path().join(format!("{}.atif-e.jsonl", latest_id(&store)))).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);

    let meta: AtifRecord = serde_json::from_str(lines[0]).unwrap();
    let AtifRecord::Meta { meta } = meta else { panic!() };
    assert_eq!(meta.document_type, crate::atif::DocumentType::Events);
    assert_eq!(meta.schema_version, "ATIF-v2.0");

    let head: AtifRecord = serde_json::from_str(lines[1]).unwrap();
    let AtifRecord::Event {
        session_id,
        trajectory_id,
        event,
    } = head
    else {
        panic!()
    };
    assert_eq!(session_id.as_deref(), trajectory_id.as_deref()); // one trajectory per file
    let patch = event.trajectory.as_ref().unwrap();
    assert_eq!(patch.agent.as_ref().unwrap().name, "buran");
    assert_eq!(patch.agent.as_ref().unwrap().model.as_ref().unwrap().name.as_deref(), Some("m"));
    assert_eq!(
        patch.environments.as_ref().unwrap()[0].cwd.as_deref(),
        Some("/repo")
    );
}

fn latest_id(store: &Store) -> String {
    store.latest().unwrap().unwrap()
}

/// Lineage: forked_from and subagent_of land on the head patch.
#[test]
fn head_patch_carries_lineage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    store
        .create(SessionHead {
            model: "m".into(),
            provider: "p".into(),
            started_at: "2026-11-29T00:00:00Z".into(),
            cwd: "/w".into(),
            forked_from: Some("parent-id".into()),
            subagent_of: None,
            project_id: None,
        })
        .unwrap();
    store
        .create(SessionHead {
            model: "m".into(),
            provider: "p".into(),
            started_at: "2026-11-29T00:00:01Z".into(),
            cwd: "/w".into(),
            forked_from: None,
            subagent_of: Some("parent-id".into()),
            project_id: None,
        })
        .unwrap();

    let all = store.list().unwrap();
    assert_eq!(all.len(), 2);
    let fork = &all[0];
    assert_eq!(fork.forked_from.as_deref(), Some("parent-id"));
    let sub = &all[1];
    assert_eq!(sub.subagent_of.as_deref(), Some("parent-id"));
}

/// Appending a user step event lands as one line and replays back.
#[test]
fn appended_event_replays_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut file = store
        .create(SessionHead {
            model: "m".into(),
            provider: "p".into(),
            started_at: "2026-11-29T00:00:00Z".into(),
            cwd: "/w".into(),
            forked_from: None,
            subagent_of: None,
            project_id: None,
        })
        .unwrap();
    let id = file.id().to_string();
    file.append(&AtifRecord::Event {
        session_id: Some(id.clone()),
        trajectory_id: Some(id.clone()),
        event: Box::new(TrajectoryEvent {
            event_id: "e-1".into(),
            timestamp: "2026-11-29T00:00:01Z".into(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: Some(Box::new(Step {
                step_id: None,
                source: Source::User,
                start_time: None,
                end_time: None,
                content: Some(vec![crate::atif::ContentPart {
                    ty: Some("text".into()),
                    text: Some("hello".into()),
                }]),
                actions: None,
                compaction: None,
                stop_reason: None,
                error: None,
                metrics: None,
            })),
            action: None,
        }),
    })
    .unwrap();

    let (_file2, events) = store.open(&id).unwrap();
    // The reader returns AtifRecords: head trajectory event + user step.
    assert_eq!(events.len(), 2);
    assert!(events[1].step().unwrap().source == Source::User);
}
