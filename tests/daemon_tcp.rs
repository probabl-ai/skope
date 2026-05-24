//! End-to-end test for the daemon's HTTP/TCP surface: static asset serving
//! and a WebSocket upgrade.

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use ulid::Ulid;

use skope::fs::session::{SessionId, WorkspacePaths};
use skope::fs::state::{acquire, bootstrap, LockFile};
use skope::transport::proto::{Event, Op};
use skope::transport::server;

fn tmp_workspace() -> WorkspacePaths {
    let mut p: PathBuf = env::temp_dir();
    p.push(format!("skope-tcp-{}", Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    WorkspacePaths::new(p)
}

fn pick_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

async fn http_get(addr: SocketAddr, target: &str) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let head_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = std::str::from_utf8(&buf[..head_end]).unwrap();
    let first = head.lines().next().unwrap();
    let status: u16 = first.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = buf[head_end + 4..].to_vec();
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_serves_http_and_websocket() {
    let ws_paths = tmp_workspace();
    bootstrap(&ws_paths).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws_paths.session_dir(&session)).unwrap();
    let sock = acquire(&ws_paths, session.as_str()).unwrap();

    let port = pick_free_port();
    let bind: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server_paths = ws_paths.clone();
    let server_session = session.clone();
    let server_sock = sock.clone();
    let server = tokio::spawn(async move {
        server::run(server_paths, server_session, server_sock, bind, async {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Static assets.
    let (status, body) = http_get(bind, "/").await;
    assert_eq!(status, 200);
    assert!(body.starts_with(b"<!doctype html>"), "got {body:?}");
    let (status, _body) = http_get(bind, "/app.js").await;
    assert_eq!(status, 200);
    let (status, _body) = http_get(bind, "/style.css").await;
    assert_eq!(status, 200);
    let (status, _body) = http_get(bind, "/missing").await;
    assert_eq!(status, 404);

    // WebSocket upgrade on /ws and a round-trip op.
    let stream = TcpStream::connect(bind).await.unwrap();
    let request = format!("ws://{bind}/ws").into_client_request().unwrap();
    let (mut ws, _resp) = client_async(request, stream).await.unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&Op::Hello {
            client: Some("tcp-test".into()),
        })
        .unwrap(),
    ))
    .await
    .unwrap();
    let frame = ws.next().await.unwrap().unwrap();
    let text = match frame {
        Message::Text(t) => t,
        other => panic!("unexpected: {other:?}"),
    };
    let ev: Event = serde_json::from_str(&text).unwrap();
    match ev {
        Event::Welcome { session_id, .. } => assert_eq!(session_id, session.to_string()),
        other => panic!("expected Welcome, got {other:?}"),
    }

    drop(ws);
    let _ = tx.send(());
    server.await.unwrap();
    LockFile::remove(&ws_paths).unwrap();
}
