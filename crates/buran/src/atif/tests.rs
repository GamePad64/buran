//! Wire-shape tests against fixture lines pinned from harbor RFC 0004
//! Supplemental 0004-B (PR #4134). These are not illustrative: a drift
//! between our serde shapes and the spec's JSON breaks interop with every
//! ATIF consumer, so the exact byte shapes are asserted.

use super::*;

/// Supplemental 0004-B events fixture, line 1 (meta) — verbatim.
#[test]
fn meta_line_round_trips_the_spec_fixture() {
    let line = r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events","create_time":"2026-10-30T10:00:01Z"}}"#;
    let record: AtifRecord = serde_json::from_str(line).unwrap();
    let AtifRecord::Meta { meta } = &record else {
        panic!("not a meta record: {record:?}");
    };
    assert_eq!(meta.schema_version, "ATIF-v2.0");
    assert_eq!(meta.document_type, DocumentType::Events);
    // Byte-for-byte re-serialization: field order and omission must match
    // the spec's emission (serde_json preserves struct order).
    assert_eq!(serde_json::to_string(&record).unwrap(), line);
}

/// Supplemental 0004-B Claude Code fixture: reasoning-slice event —
/// verbatim (field set we must ACCEPT on read; our writer may emit a
/// subset). Parsing is the contract.
#[test]
fn agent_step_event_parses_the_spec_fixture() {
    let line = r#"{"type":"event","session_id":"sess-cc","trajectory_id":"sess-cc","event":{"event_id":"a-1","timestamp":"2026-10-30T10:00:01Z","response_id":"msg_01XYZ","step":{"source":"agent","content":[{"reasoning":{"text":"Check git status first.","signature":"ErUBCkY..."}}],"metrics":{"input_tokens":1150,"output_tokens":12,"cache_read_tokens":1000,"cache_write_tokens":100}}}}"#;
    let record: AtifRecord = serde_json::from_str(line).unwrap();
    let AtifRecord::Event {
        session_id,
        trajectory_id,
        event,
    } = &record
    else {
        panic!("not an event: {record:?}");
    };
    assert_eq!(session_id.as_deref(), Some("sess-cc"));
    assert_eq!(trajectory_id.as_deref(), Some("sess-cc"));
    assert_eq!(event.event_id, "a-1");
    assert_eq!(event.response_id.as_deref(), Some("msg_01XYZ"));
    let step = event.step.as_ref().unwrap();
    assert_eq!(step.source, Source::Agent);
    // reasoning part we do not model: content is dropped by deserialization?
    // No — ContentPart only knows `text`; the reasoning part parses as a
    // part with no text (unknown fields ignored, `text` absent). That is
    // lossy for foreign files but our writer never emits reasoning parts.
    // The metrics matter: they must parse.
    let metrics = step.metrics.as_ref().unwrap();
    assert_eq!(metrics.input_tokens, Some(1150));
    assert_eq!(metrics.cache_read_tokens, Some(1000));
}

/// Action output-update event (R2 shape) — the fixture line for `u-2`.
#[test]
fn action_output_update_parses_the_spec_fixture() {
    let line = r#"{"type":"event","session_id":"sess-cc","trajectory_id":"sess-cc","event":{"event_id":"u-2","timestamp":"2026-10-30T10:00:04Z","action":{"action_id":"toolu_01A","errored":false,"output":[{"text":"M src/auth.py"}],"end_time":"2026-10-30T10:00:04Z"}}}"#;
    let record: AtifRecord = serde_json::from_str(line).unwrap();
    let AtifRecord::Event { event, .. } = &record else {
        panic!()
    };
    let action = event.action.as_ref().unwrap();
    assert_eq!(action.action_id, "toolu_01A");
    assert_eq!(action.errored, Some(false));
    let out = action.output.as_ref().unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].text.as_deref(), Some("M src/auth.py"));
    assert_eq!(
        action.end_time,
        Some("2026-10-30T10:00:04Z".parse().unwrap())
    );
}

/// Unknown row types are skipped by the reader (RFC rule) — the enum
/// fails to deserialize, which the reader treats as skip, not error.
#[test]
fn unknown_record_type_is_not_parseable_and_thus_skippable() {
    let line = r#"{"type":"future-thing","payload":42}"#;
    assert!(serde_json::from_str::<AtifRecord>(line).is_err());
}

/// Buran's own emission shape: a full agent step with an action
/// declaration, exactly as the server will write it. Serializes with
/// populated `type` discriminators (strict writer rule).
#[test]
fn buran_agent_step_with_action_serializes_cleanly() {
    let record = AtifRecord::Event {
        session_id: Some("s".into()),
        trajectory_id: Some("s".into()),
        event: Box::new(TrajectoryEvent {
            event_id: "e-3".into(),
            timestamp: "2026-11-29T00:00:00Z".parse().unwrap(),
            response_id: None,
            branch: None,
            trajectory: None,
            step: Some(Box::new(Step {
                step_id: None,
                source: Source::Agent,
                start_time: None,
                end_time: None,
                content: Some(vec![ContentPart {
                    ty: Some("text".into()),
                    text: Some("Running it.".into()),
                }]),
                actions: Some(vec![Action {
                    action_id: "call_1".into(),
                    ty: Some("tool".into()),
                    name: Some("act-filesystem/read_file".into()),
                    arguments: Some(serde_json::json!({"path": "x.rs"})),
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
                metrics: Some(StepMetrics {
                    input_tokens: Some(120),
                    output_tokens: Some(8),
                    cache_read_tokens: None,
                    cost_usd: None,
                    response_id: None,
                }),
            })),
            action: None,
        }),
    };
    let line = serde_json::to_string(&record).unwrap();
    // Round trip must be identity (our subset is lossless).
    let back: AtifRecord = serde_json::from_str(&line).unwrap();
    assert_eq!(back, record);
    assert!(line.contains(r#""source":"agent""#));
    assert!(line.contains(r#""action_id":"call_1""#));
}
