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

use common::{assert_initial_replay, next_event, send_op, subscribe, Daemon};
use skope::fs::session_log::{AuditEvent, Event as SessionEvent, PermissionDecision, SessionLog};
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
    let (_, replay) = subscribe(&mut ws, daemon.session.to_string()).await;
    assert_initial_replay(&replay);

    send_op(&mut ws, &Op::SetAutonomy { level: "L3".into() }).await;
    // Expect the durable audit record and the live broadcast.
    let mut saw_record = false;
    let mut saw_broadcast = false;
    for _ in 0..4 {
        match next_event(&mut ws).await {
            Event::SessionRecord { record, .. } => {
                if let SessionEvent::Audit {
                    event: AuditEvent::AutonomyChanged { from, to },
                    ..
                } = record.event
                {
                    assert_eq!(from, "L2");
                    assert_eq!(to, "L3");
                    assert_eq!(record.seq.get(), 4);
                    saw_record = true;
                }
            }
            Event::AutonomyChanged { level } => {
                assert_eq!(level, "L3");
                saw_broadcast = true;
            }
            other => panic!("unexpected event: {other:?}"),
        }
        if saw_record && saw_broadcast {
            break;
        }
    }
    assert!(saw_record, "no autonomy_changed record in the session log");
    assert!(saw_broadcast, "no autonomy_changed live event");

    // On-disk session log records the change in sequence order.
    let on_disk = SessionLog::open(
        daemon.paths.session_log_file(&daemon.session),
        daemon.session,
    )
    .unwrap()
    .replay()
    .unwrap();
    assert!(
        on_disk
            .iter()
            .any(|record| matches!(record.event(), SessionEvent::Audit { event: AuditEvent::AutonomyChanged { to, .. }, .. } if to == "L3")),
        "session log missing autonomy_changed record"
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
            decision: PermissionDecision::AllowOnce,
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
