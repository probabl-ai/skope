//! HTTP/TCP surface: static asset serving + WebSocket upgrade.

mod common;

use std::net::SocketAddr;

use common::{next_event, send_op, Daemon};
use skope::transport::proto::{Event, Op};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
    (status, buf[head_end + 4..].to_vec())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_serves_http_and_websocket() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let addr = daemon.tcp_addr;

    let (status, body) = http_get(addr, "/").await;
    assert_eq!(status, 200);
    assert!(body.starts_with(b"<!doctype html>"), "got {body:?}");
    assert_eq!(http_get(addr, "/app.js").await.0, 200);
    assert_eq!(http_get(addr, "/style.css").await.0, 200);
    assert_eq!(http_get(addr, "/missing").await.0, 404);

    let mut ws = daemon.ws_tcp().await;
    send_op(
        &mut ws,
        &Op::Hello {
            client: Some("tcp-test".into()),
        },
    )
    .await;
    match next_event(&mut ws).await {
        Event::Welcome { session_id, .. } => {
            assert_eq!(session_id, daemon.session.to_string());
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    drop(ws);
    daemon.shutdown().await;
}
