//! End-to-end transport test over UDS: subscribe / append / broadcast.

mod common;

use common::{next_event, send_op, Daemon};
use skope::fs::notebook::{read_all, EntryKind};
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
    send_op(&mut a, &Op::Subscribe { from: None }).await;
    match next_event(&mut a).await {
        Event::Subscribed { from, replayed } => {
            assert!(from.is_none());
            assert_eq!(replayed, 0);
        }
        ev => panic!("expected Subscribed, got {ev:?}"),
    }

    send_op(
        &mut a,
        &Op::Append {
            entry: Box::new(EntryKind::UserIntent {
                text: "hello world".into(),
            }),
        },
    )
    .await;
    send_op(&mut a, &Op::Ping).await;
    let (mut seen_entry, mut seen_pong) = (false, false);
    for _ in 0..4 {
        match next_event(&mut a).await {
            Event::NotebookEntry { entry } => match entry.kind {
                EntryKind::UserIntent { text } => {
                    assert_eq!(text, "hello world");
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

    let on_disk = read_all(daemon.paths.notebook_file(&daemon.session)).unwrap();
    assert_eq!(on_disk.len(), 1);

    // Client B: late subscriber replays + sees subsequent broadcast.
    let mut b = daemon.ws_uds().await;
    send_op(&mut b, &Op::Subscribe { from: None }).await;
    let (replayed_entry, replayed_count) =
        match (next_event(&mut b).await, next_event(&mut b).await) {
            (Event::NotebookEntry { entry }, Event::Subscribed { replayed, .. }) => {
                (entry, replayed)
            }
            (x, y) => panic!("unexpected pair: {x:?} {y:?}"),
        };
    assert_eq!(replayed_count, 1);
    match replayed_entry.kind {
        EntryKind::UserIntent { text } => assert_eq!(text, "hello world"),
        other => panic!("unexpected replayed entry: {other:?}"),
    }

    send_op(&mut b, &Op::Status).await;
    match next_event(&mut b).await {
        Event::Status {
            clients,
            entries_in_session,
            ..
        } => {
            assert_eq!(entries_in_session, 1);
            assert!(clients >= 1, "client count was {clients}");
        }
        ev => panic!("expected Status, got {ev:?}"),
    }

    send_op(
        &mut a,
        &Op::Append {
            entry: Box::new(EntryKind::AgentText {
                text: "second".into(),
            }),
        },
    )
    .await;
    send_op(&mut b, &Op::Ping).await;
    let mut got_second = false;
    for _ in 0..4 {
        match next_event(&mut b).await {
            Event::NotebookEntry { entry } => {
                if let EntryKind::AgentText { text } = entry.kind {
                    assert_eq!(text, "second");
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
