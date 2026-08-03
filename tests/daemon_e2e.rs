//! End-to-end transport test over UDS: replay / append / broadcast.

mod common;

use common::{assert_initial_replay, next_event, send_op, subscribe, Daemon};
use skope::fs::session_log::{AuditEvent, Event as SessionEvent, SessionLog};
use skope::transport::proto::{Event, Op};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_handles_full_protocol() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    // Client A: hello, subscribe, append, ping.
    let mut a = daemon.ws_uds().await;
    send_op(
        &mut a,
        &Op::Hello {
            client: Some("test-a".into()),
        },
    )
    .await;
    match next_event(&mut a).await {
        Event::Welcome { session_id, .. } => {
            assert_eq!(session_id, daemon.session.to_string());
        }
        ev => panic!("unexpected event: {ev:?}"),
    }
    let (replayed, replay) = subscribe(&mut a, daemon.session.to_string()).await;
    assert_eq!(replayed, 3);
    assert_initial_replay(&replay);

    send_op(
        &mut a,
        &Op::Append {
            entry: Box::new(AuditEvent::UserIntent {
                text: "hello world".into(),
            }),
        },
    )
    .await;
    send_op(&mut a, &Op::Ping).await;
    let (mut seen_entry, mut seen_pong) = (false, false);
    for _ in 0..4 {
        match next_event(&mut a).await {
            Event::SessionRecord { record, .. } => match record.event {
                SessionEvent::Audit {
                    event: AuditEvent::UserIntent { text },
                    ..
                } => {
                    assert_eq!(text, "hello world");
                    assert_eq!(record.seq.get(), 4);
                    seen_entry = true;
                }
                other => panic!("unexpected entry: {other:?}"),
            },
            Event::Pong => seen_pong = true,
            ev => panic!("unexpected event: {ev:?}"),
        }
        if seen_entry && seen_pong {
            break;
        }
    }
    assert!(seen_entry, "client A never received its appended entry");
    assert!(seen_pong, "no pong received");

    let on_disk = SessionLog::open(
        daemon.paths.session_log_file(&daemon.session),
        daemon.session,
    )
    .unwrap()
    .replay()
    .unwrap();
    assert_eq!(on_disk.len(), 4);
    assert_eq!(on_disk[3].sequence().get(), 4);

    // Client B: late subscriber replays + sees subsequent broadcast.
    let mut b = daemon.ws_uds().await;
    let (replayed_count, mut replay) = subscribe(&mut b, daemon.session.to_string()).await;
    assert_eq!(replayed_count, 4);
    assert_initial_replay(&replay[..3]);
    assert_eq!(replay.len(), 4);
    let replayed_entry = replay.pop().unwrap();
    assert_eq!(replayed_entry.seq.get(), 4);
    match replayed_entry.event {
        SessionEvent::Audit {
            event: AuditEvent::UserIntent { text },
            ..
        } => assert_eq!(text, "hello world"),
        other => panic!("unexpected replayed record: {other:?}"),
    }

    send_op(&mut b, &Op::Status).await;
    match next_event(&mut b).await {
        Event::Status {
            clients,
            entries_in_session,
            ..
        } => {
            assert_eq!(entries_in_session, 4);
            assert!(clients >= 1, "client count was {clients}");
        }
        ev => panic!("expected Status, got {ev:?}"),
    }

    send_op(
        &mut a,
        &Op::Append {
            entry: Box::new(AuditEvent::AgentText {
                text: "second".into(),
            }),
        },
    )
    .await;
    send_op(&mut b, &Op::Ping).await;
    let mut got_second = false;
    for _ in 0..4 {
        match next_event(&mut b).await {
            Event::SessionRecord { record, .. } => {
                if let SessionEvent::Audit {
                    event: AuditEvent::AgentText { text },
                    ..
                } = record.event
                {
                    assert_eq!(text, "second");
                    assert_eq!(record.seq.get(), 5);
                    got_second = true;
                }
            }
            Event::Pong => {}
            ev => panic!("unexpected event on B: {ev:?}"),
        }
        if got_second {
            break;
        }
    }
    assert!(got_second, "client B did not receive broadcast");

    drop(a);
    drop(b);
    daemon.shutdown().await;
}
