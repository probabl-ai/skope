//! End-to-end: build a session, append entries, read them back, render XML.

use std::env;
use std::path::PathBuf;

use skope::fs::journal::{read_all, Entry, EntryKind, JournalWriter, PlanStep};
use skope::fs::render::render_all;
use skope::fs::session::{SessionId, WorkspacePaths};
use ulid::Ulid;

fn tmp_workspace() -> WorkspacePaths {
    let mut p: PathBuf = env::temp_dir();
    p.push(format!("skope-it-{}", Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    WorkspacePaths::new(p)
}

#[test]
fn write_read_render() {
    let ws = tmp_workspace();
    let id = SessionId::new_now().unwrap();
    let writer = JournalWriter::for_session(&ws, &id).unwrap();

    writer
        .append(
            &Entry::new(EntryKind::UserIntent {
                text: "Build a baseline".into(),
            })
            .unwrap(),
        )
        .unwrap();
    writer
        .append(
            &Entry::new(EntryKind::PlanProposed {
                steps: vec![PlanStep::Cell {
                    code: "df.shape".into(),
                }],
            })
            .unwrap(),
        )
        .unwrap();

    let path = ws.journal_file(&id);
    let entries = read_all(&path).unwrap();
    assert_eq!(entries.len(), 2);

    let xml = render_all(entries.iter());
    assert!(xml.contains("<user_intent"));
    assert!(xml.contains("<plan id="));
    assert!(xml.contains("<step kind=\"cell\">df.shape</step>"));
}

#[test]
fn agent_turn_tool_errors_roundtrips() {
    let ws = tmp_workspace();
    let id = SessionId::new_now().unwrap();
    let writer = JournalWriter::for_session(&ws, &id).unwrap();

    writer
        .append(
            &Entry::new(EntryKind::AgentTurn {
                model: "claude-opus-4-7".into(),
                input_tokens: Some(100),
                output_tokens: Some(20),
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                duration_ms: 999,
                stop_reason: Some("end_of_stream".into()),
                tool_calls: Some(14),
                tool_errors: Some(6),
            })
            .unwrap(),
        )
        .unwrap();

    let entries = read_all(ws.journal_file(&id)).unwrap();
    assert_eq!(entries.len(), 1);
    match &entries[0].kind {
        EntryKind::AgentTurn {
            tool_calls,
            tool_errors,
            ..
        } => {
            assert_eq!(*tool_calls, Some(14));
            assert_eq!(*tool_errors, Some(6));
        }
        other => panic!("expected AgentTurn, got {other:?}"),
    }

    let xml = render_all(entries.iter());
    assert!(xml.contains("tool_calls=\"14\""), "got: {xml}");
    assert!(xml.contains("tool_errors=\"6\""), "got: {xml}");
}

#[test]
fn agent_turn_without_tool_errors_field_deserializes_from_old_jsonl() {
    // Old journal lines won't have `tool_errors`. Construct the JSONL
    // line by hand and parse it through the production reader.
    let ws = tmp_workspace();
    let id = SessionId::new_now().unwrap();
    let path = ws.journal_file(&id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let line = r#"{"id":"01OLD","ts":"2026-01-01T00:00:00Z","kind":{"type":"agent_turn","model":"m","duration_ms":5,"tool_calls":3}}"#;
    std::fs::write(&path, format!("{line}\n")).unwrap();

    let entries = read_all(&path).unwrap();
    assert_eq!(entries.len(), 1);
    match &entries[0].kind {
        EntryKind::AgentTurn {
            tool_calls,
            tool_errors,
            ..
        } => {
            assert_eq!(*tool_calls, Some(3));
            assert_eq!(*tool_errors, None);
        }
        other => panic!("expected AgentTurn, got {other:?}"),
    }
}
