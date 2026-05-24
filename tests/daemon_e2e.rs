//! End-to-end transport test: spawn the daemon, connect a WS client over
//! UDS, exercise the small protocol surface.

use std::env;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::UnixStream;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use ulid::Ulid;

use skope::fs::notebook::{read_all, EntryKind};
use skope::fs::session::{SessionId, WorkspacePaths};
use skope::fs::state::{acquire, bootstrap, LockFile};
use skope::transport::proto::{Event, Op};
use skope::transport::server;

fn tmp_workspace() -> WorkspacePaths {
    let mut p: PathBuf = env::temp_dir();
    p.push(format!("skope-e2e-{}", Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    WorkspacePaths::new(p)
}

async fn connect(sock: &PathBuf) -> tokio_tungstenite::WebSocketStream<UnixStream> {
    let stream = UnixStream::connect(sock).await.expect("connect uds");
    // tungstenite needs *some* URL even though we're on UDS; the host is
    // ignored on the wire.
    let request = "ws://localhost/".into_client_request().unwrap();
    let (ws, _resp) = client_async(request, stream).await.expect("ws handshake");
    ws
}

async fn next_event(ws: &mut tokio_tungstenite::WebSocketStream<UnixStream>) -> Event {
    loop {
        let msg = ws
            .next()
            .await
            .expect("stream closed")
            .expect("ws frame error");
        if let Message::Text(text) = msg {
            return serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("bad event {text:?}: {e}"));
        }
    }
}

async fn send_op(ws: &mut tokio_tungstenite::WebSocketStream<UnixStream>, op: &Op) {
    let s = serde_json::to_string(op).unwrap();
    ws.send(Message::Text(s)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_handles_full_protocol() {
    let ws_paths = tmp_workspace();
    bootstrap(&ws_paths).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws_paths.session_dir(&session)).unwrap();
    let sock = acquire(&ws_paths, session.as_str()).unwrap();

    // Drive the server to completion via a oneshot shutdown.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server_paths = ws_paths.clone();
    let server_session = session.clone();
    let server_sock = sock.clone();
    let server = tokio::spawn(async move {
        server::run(
            server_paths,
            server_session,
            server_sock,
            "127.0.0.1:0".parse().unwrap(),
            async {
                let _ = rx.await;
            },
        )
        .await
        .unwrap();
    });

    // Give the listener a moment to bind.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Client A: hello + subscribe (empty notebook) + append + status.
    let mut a = connect(&sock).await;
    send_op(
        &mut a,
        &Op::Hello {
            client: Some("test-a".into()),
        },
    )
    .await;
    match next_event(&mut a).await {
        Event::Welcome { session_id, .. } => assert_eq!(session_id, session.to_string()),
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

    // Wait for the appended entry to come back via broadcast. We may need a
    // ping-like turn because the client drains broadcast between reads.
    send_op(&mut a, &Op::Ping).await;
    let mut seen_entry = false;
    let mut seen_pong = false;
    for _ in 0..4 {
        match next_event(&mut a).await {
            Event::NotebookEntry { entry } => {
                match entry.kind {
                    EntryKind::UserIntent { text } => assert_eq!(text, "hello world"),
                    other => panic!("unexpected entry: {other:?}"),
                }
                seen_entry = true;
            }
            Event::Pong => {
                seen_pong = true;
            }
            ev => panic!("unexpected event: {ev:?}"),
        }
        if seen_entry && seen_pong {
            break;
        }
    }
    assert!(seen_entry, "client A never received its appended entry");
    assert!(seen_pong, "no pong received");

    // Persistence: the JSONL file should contain exactly one entry.
    let on_disk = read_all(ws_paths.notebook_file(&session)).unwrap();
    assert_eq!(on_disk.len(), 1);

    // Client B: connect after the append, subscribe should replay 1 entry.
    let mut b = connect(&sock).await;
    send_op(&mut b, &Op::Subscribe { from: None }).await;
    let ev1 = next_event(&mut b).await;
    let ev2 = next_event(&mut b).await;
    let (replayed, replayed_count) = match (ev1, ev2) {
        (Event::NotebookEntry { entry }, Event::Subscribed { replayed, .. }) => (entry, replayed),
        (a, b) => panic!("unexpected pair: {a:?} {b:?}"),
    };
    assert_eq!(replayed_count, 1);
    match replayed.kind {
        EntryKind::UserIntent { text } => assert_eq!(text, "hello world"),
        other => panic!("unexpected replayed entry: {other:?}"),
    }

    // Status reports both clients and one entry.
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

    // Broadcast fan-out: A appends again, B sees it.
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

    // Shut down.
    drop(a);
    drop(b);
    let _ = tx.send(());
    server.await.unwrap();
    LockFile::remove(&ws_paths).unwrap();
}
