//! End-to-end session switching: `Op::SessionSwitch` swaps the daemon's
//! active session in place, broadcasts `SessionChanged` to every client,
//! updates the lock file, and resumes existing sessions with a banner.

mod common;

use std::time::Duration;

use common::{assert_initial_replay, next_event, send_op, subscribe, Daemon};
use skope::fs::daemon::LockFile;
use skope::fs::session_log::{AuditEvent, Event as SessionEvent};
use skope::transport::proto::{Event, Op};

async fn drain_until<S, T>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    secs: u64,
    mut f: impl FnMut(Event) -> Option<T>,
) -> T
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for event"
        );
        let ev = match tokio::time::timeout(Duration::from_millis(500), next_event(ws)).await {
            Ok(ev) => ev,
            Err(_) => continue,
        };
        if let Some(t) = f(ev) {
            return t;
        }
    }
}

async fn subscribed<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, session_id: String)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (_, replay) = subscribe(ws, session_id).await;
    assert_initial_replay(&replay);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_switch_new_moves_all_clients_and_updates_lock() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let original = daemon.session.to_string();

    // Two clients on different transports both subscribe.
    let mut a = daemon.ws_uds().await;
    let mut b = daemon.ws_tcp().await;
    subscribed(&mut a, original.clone()).await;
    subscribed(&mut b, original.clone()).await;

    // Client A creates and switches to a fresh session.
    send_op(&mut a, &Op::SessionSwitch { session: None }).await;

    // Both clients observe SessionChanged with the same new id.
    let new_a = drain_until(&mut a, 10, |ev| match ev {
        Event::SessionChanged { session_id } => Some(session_id),
        _ => None,
    })
    .await;
    let new_b = drain_until(&mut b, 10, |ev| match ev {
        Event::SessionChanged { session_id } => Some(session_id),
        _ => None,
    })
    .await;
    assert_eq!(new_a, new_b, "all clients move to the same session");
    assert_ne!(new_a, original, "switch(None) creates a distinct session");

    // The lock file now records the new session.
    let lock = LockFile::read(&daemon.paths).unwrap().unwrap();
    assert_eq!(lock.session_id, new_a);

    // Re-bootstrap A onto the new session: fresh Welcome + empty replay.
    send_op(
        &mut a,
        &Op::Hello {
            client: Some("test".into()),
        },
    )
    .await;
    let welcome_id = drain_until(&mut a, 5, |ev| match ev {
        Event::Welcome { session_id, .. } => Some(session_id),
        _ => None,
    })
    .await;
    assert_eq!(welcome_id, new_a);
    let (replayed, replay) = subscribe(&mut a, new_a).await;
    assert_eq!(replayed, 3, "fresh session has three V1 seed records");
    assert_initial_replay(&replay);

    drop(a);
    drop(b);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_switch_resume_replays_old_journal_with_banner() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let original = daemon.session.to_string();

    let mut ws = daemon.ws_uds().await;
    subscribed(&mut ws, original.clone()).await;

    // Put something in the original session log.
    send_op(
        &mut ws,
        &Op::Append {
            entry: Box::new(AuditEvent::UserIntent {
                text: "explore the original session".into(),
            }),
        },
    )
    .await;
    drain_until(&mut ws, 5, |ev| match ev {
        Event::SessionRecord { record, .. } => matches!(
            record.event,
            SessionEvent::Audit {
                event: AuditEvent::UserIntent { .. },
                ..
            }
        )
        .then_some(()),
        _ => None,
    })
    .await;

    // Switch away to a fresh session…
    send_op(&mut ws, &Op::SessionSwitch { session: None }).await;
    let new_id = drain_until(&mut ws, 10, |ev| match ev {
        Event::SessionChanged { session_id } => Some(session_id),
        _ => None,
    })
    .await;
    assert_ne!(new_id, original);

    // …then switch back to the original by id (resume).
    send_op(
        &mut ws,
        &Op::SessionSwitch {
            session: Some(original.clone()),
        },
    )
    .await;
    drain_until(&mut ws, 10, |ev| match ev {
        Event::SessionChanged { session_id } => {
            assert_eq!(session_id, original);
            Some(())
        }
        _ => None,
    })
    .await;

    // Re-subscribe: replay carries the original user_intent AND a
    // kernel_restarted{session_resumed} banner appended on resume.
    let (replayed, replay) = subscribe(&mut ws, original.clone()).await;
    let mut saw_intent = false;
    let mut saw_resume_banner = false;
    for record in replay {
        match &record.event {
            SessionEvent::Audit {
                event: AuditEvent::UserIntent { text },
                ..
            } if text.contains("original session") => {
                saw_intent = true;
            }
            SessionEvent::Audit {
                event: AuditEvent::KernelRestarted { reason, .. },
                ..
            } => {
                assert!(matches!(
                    reason,
                    skope::fs::session_log::KernelRestartReason::SessionResumed
                ));
                saw_resume_banner = true;
            }
            _ => {}
        }
    }
    assert_eq!(replayed, 5, "resume must replay the V1 journal records");
    assert!(saw_intent, "resumed journal must replay the original entry");
    assert!(
        saw_resume_banner,
        "resume must append a kernel_restarted banner"
    );

    drop(ws);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_switch_refused_while_cell_running() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let mut ws = daemon.ws_uds().await;
    subscribed(&mut ws, daemon.session.to_string()).await;

    // Start a long-running cell.
    send_op(
        &mut ws,
        &Op::CellRun {
            cell_id: Some("slow".into()),
            language: "python".into(),
            code: "import time; time.sleep(10)".into(),
        },
    )
    .await;
    drain_until(&mut ws, 10, |ev| match ev {
        Event::SessionRecord { record, .. } => matches!(
            record.event,
            SessionEvent::Audit {
                event: AuditEvent::CellStarted { .. },
                ..
            }
        )
        .then_some(()),
        _ => None,
    })
    .await;

    // The switch is refused with an error scoped to session_switch.
    send_op(&mut ws, &Op::SessionSwitch { session: None }).await;
    let msg = drain_until(&mut ws, 5, |ev| match ev {
        Event::Error { op, message } if op.as_deref() == Some("session_switch") => Some(message),
        _ => None,
    })
    .await;
    assert!(msg.contains("cell is running"), "got: {msg}");

    // Clean up the cell.
    send_op(
        &mut ws,
        &Op::CellCancel {
            cell_id: "slow".into(),
        },
    )
    .await;

    drop(ws);
    daemon.shutdown().await;
}
