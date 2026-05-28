//! End-to-end test for the permissions protocol over the WebSocket.
//!
//! Covers:
//! - `Op::SetAutonomy` toggles the level and broadcasts `AutonomyChanged`.
//! - Bad level strings return an `error` event.
//! - `Op::ApprovePermission` for a non-existent request is a silent no-op
//!   (no error event, no journal write).
//!
//! Full file-tool flows are exercised in commits 3-5; this commit covers
//! only the framework.

mod common;

use common::{next_event, send_op, Daemon};
use skope::fs::journal::{read_all, EntryKind, PermissionDecisionKind};
use skope::transport::proto::{Event, Op};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_autonomy_persists_and_broadcasts() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let mut ws = daemon.ws_uds().await;
    // Drain the welcome we don't need.
    send_op(
        &mut ws,
        &Op::Hello {
            client: Some("test".into()),
        },
    )
    .await;
    let _ = next_event(&mut ws).await; // Welcome
    send_op(&mut ws, &Op::Subscribe { from: None }).await;
    // Skip Subscribed (no replay yet).
    let _ = next_event(&mut ws).await;

    send_op(&mut ws, &Op::SetAutonomy { level: "L3".into() }).await;
    // Expect the `autonomy_changed` journal entry and the live broadcast,
    // order is "journal_entry first" because append writes before live.
    let mut saw_entry = false;
    let mut saw_broadcast = false;
    for _ in 0..4 {
        match next_event(&mut ws).await {
            Event::JournalEntry { entry } => {
                if let EntryKind::AutonomyChanged { from, to } = entry.kind {
                    assert_eq!(from, "L2");
                    assert_eq!(to, "L3");
                    saw_entry = true;
                }
            }
            Event::AutonomyChanged { level } => {
                assert_eq!(level, "L3");
                saw_broadcast = true;
            }
            other => panic!("unexpected event: {other:?}"),
        }
        if saw_entry && saw_broadcast {
            break;
        }
    }
    assert!(saw_entry, "no autonomy_changed entry on the journal");
    assert!(saw_broadcast, "no autonomy_changed live event");

    // On-disk journal records the change.
    let on_disk = read_all(daemon.paths.journal_file(&daemon.session)).unwrap();
    assert!(
        on_disk
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::AutonomyChanged { to, .. } if to == "L3")),
        "journal missing autonomy_changed entry"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_autonomy_level_returns_error() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let mut ws = daemon.ws_uds().await;
    send_op(
        &mut ws,
        &Op::Hello {
            client: Some("test".into()),
        },
    )
    .await;
    let _ = next_event(&mut ws).await;

    send_op(&mut ws, &Op::SetAutonomy { level: "L9".into() }).await;
    match next_event(&mut ws).await {
        Event::Error { op, message } => {
            assert_eq!(op.as_deref(), Some("set_autonomy"));
            assert!(message.contains("L9"), "message was {message}");
        }
        other => panic!("expected error, got {other:?}"),
    }

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approve_permission_for_unknown_request_is_silent_noop() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let mut ws = daemon.ws_uds().await;
    send_op(
        &mut ws,
        &Op::Hello {
            client: Some("test".into()),
        },
    )
    .await;
    let _ = next_event(&mut ws).await;

    send_op(
        &mut ws,
        &Op::ApprovePermission {
            request_id: "01-does-not-exist".into(),
            decision: PermissionDecisionKind::AllowOnce,
        },
    )
    .await;
    // Follow with a ping; the only event we should see is the pong.
    send_op(&mut ws, &Op::Ping).await;
    match next_event(&mut ws).await {
        Event::Pong => {}
        other => panic!("expected Pong, got {other:?}"),
    }

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_plan_for_unknown_request_is_silent_noop() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let mut ws = daemon.ws_uds().await;
    send_op(
        &mut ws,
        &Op::Hello {
            client: Some("test".into()),
        },
    )
    .await;
    let _ = next_event(&mut ws).await;

    send_op(
        &mut ws,
        &Op::EditPlan {
            request_id: "01-does-not-exist".into(),
            content: "# Plan\n".into(),
        },
    )
    .await;
    send_op(&mut ws, &Op::Ping).await;
    match next_event(&mut ws).await {
        Event::Pong => {}
        other => panic!("expected Pong, got {other:?}"),
    }

    daemon.shutdown().await;
}
