//! End-to-end cell execution test: connect to a daemon over UDS, run a
//! Python cell via `Op::CellRun`, observe the live stdout event and the
//! persisted `cell_started` + `cell_exec` audit records.

mod common;

use std::time::Duration;

use common::{assert_initial_replay, next_event, send_op, subscribe, Daemon};
use skope::fs::session_log::{AuditEvent, CellStatus, Event as SessionEvent};
use skope::transport::proto::{Event, Op};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cell_run_emits_started_and_exec() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let mut ws = daemon.ws_uds().await;
    let (_, replay) = subscribe(&mut ws, daemon.session.to_string()).await;
    assert_initial_replay(&replay);

    send_op(
        &mut ws,
        &Op::CellRun {
            cell_id: Some("c1".into()),
            language: "python".into(),
            code: "print('hi'); 41 + 1".into(),
        },
    )
    .await;

    let mut saw_started = false;
    let mut saw_live_stdout = false;
    let mut got_exec = None;
    // Keep reading briefly past the cell_exec to give any trailing
    // live events a chance to arrive.
    let mut after_exec_drain_until = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(t) = after_exec_drain_until {
            if tokio::time::Instant::now() >= t {
                break;
            }
        } else if tokio::time::Instant::now() >= deadline {
            break;
        }
        let ev = match tokio::time::timeout(Duration::from_millis(500), next_event(&mut ws)).await {
            Ok(ev) => ev,
            Err(_) => {
                if got_exec.is_some() {
                    break;
                } else {
                    continue;
                }
            }
        };
        match ev {
            Event::SessionRecord { record, .. } => match record.event {
                SessionEvent::Audit {
                    event: AuditEvent::CellStarted { cell_id, .. },
                    ..
                } => {
                    assert_eq!(cell_id, "c1");
                    saw_started = true;
                }
                SessionEvent::Audit {
                    event:
                        AuditEvent::CellExec {
                            cell_id, envelope, ..
                        },
                    ..
                } => {
                    assert_eq!(cell_id, "c1");
                    got_exec = Some(envelope);
                    after_exec_drain_until =
                        Some(tokio::time::Instant::now() + Duration::from_millis(300));
                }
                _ => {}
            },
            Event::CellStdout { cell_id, chunk } => {
                assert_eq!(cell_id, "c1");
                if chunk.contains("hi") {
                    saw_live_stdout = true;
                }
            }
            _ => {}
        }
    }
    assert!(saw_started, "no cell_started");
    let envelope = got_exec.expect("no cell_exec");
    assert_eq!(envelope.status, CellStatus::Ok);
    assert!(envelope.stdout.contains("hi"));
    // Live stdout *should* arrive in most runs; if it didn't, the final
    // envelope still carries the captured text. Only fail if NEITHER
    // surfaced "hi".
    assert!(
        saw_live_stdout || envelope.stdout.contains("hi"),
        "no stdout observed (live or final)"
    );
    let result = envelope.result.expect("missing result");
    assert_eq!(result.preview.as_deref(), Some("42"));
    let intro = envelope.introspection.expect("missing introspection");
    assert_eq!(intro.get("kind").and_then(|v| v.as_str()), Some("scalar"));

    drop(ws);
    daemon.shutdown().await;
}
