//! End-to-end: build a session, append entries, read them back, render XML.

use std::env;
use std::path::PathBuf;

use skope::fs::notebook::{read_all, Entry, EntryKind, NotebookWriter, PlanStep};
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
    let writer = NotebookWriter::for_session(&ws, &id).unwrap();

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

    let path = ws.notebook_file(&id);
    let entries = read_all(&path).unwrap();
    assert_eq!(entries.len(), 2);

    let xml = render_all(entries.iter());
    assert!(xml.contains("<user_intent"));
    assert!(xml.contains("<plan id="));
    assert!(xml.contains("<step kind=\"cell\">df.shape</step>"));
}
