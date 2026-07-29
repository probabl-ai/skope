//! HTTP/TCP surface: static asset serving + WebSocket upgrade.

mod common;

use std::net::SocketAddr;

use common::{next_event, send_op, Daemon};
use serde_json::{json, Value};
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

async fn http_post(addr: SocketAddr, target: &str, body: Value) -> (u16, Value) {
    let (status, _, body) = http_post_response(addr, target, body).await;
    (status, body)
}

async fn http_post_response(addr: SocketAddr, target: &str, body: Value) -> (u16, String, Value) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = serde_json::to_vec(&body).unwrap();
    let req = format!(
        "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    s.write_all(&body).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let head_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = std::str::from_utf8(&buf[..head_end]).unwrap().to_owned();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let value = if buf.len() == head_end + 4 {
        Value::Null
    } else {
        serde_json::from_slice(&buf[head_end + 4..]).unwrap()
    };
    (status, head, value)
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

    let (status, initialize) = http_post(
        addr,
        "/mcp",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {} }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(initialize["result"]["serverInfo"]["name"], "skope");

    let (status, tools) = http_post(
        addr,
        "/mcp",
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 4);

    let (status, snapshot) = http_post(
        addr,
        "/mcp",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "skope_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(snapshot["result"]["structuredContent"]["state"], "idle");

    let (status, _) = http_post(
        addr,
        "/mcp",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(http_get(addr, "/mcp").await.0, 405);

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_requests_follow_the_daemons_current_session_without_reinitializing() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let addr = daemon.tcp_addr;
    let original = daemon.session.to_string();

    let (status, headers, initialize) = http_post_response(
        addr,
        "/mcp",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {} }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(initialize["result"]["serverInfo"]["name"], "skope");
    assert!(
        !headers
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("mcp-session-id:")),
        "stateless MCP must not assign an MCP session ID: {headers}"
    );

    let (status, initial_status) = http_post(
        addr,
        "/mcp",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "skope_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        initial_status["result"]["structuredContent"]["session"]["id"],
        original
    );

    let mut ws = daemon.ws_tcp().await;
    send_op(&mut ws, &Op::SessionSwitch { session: None }).await;
    let replacement = match next_event(&mut ws).await {
        Event::SessionChanged { session_id } => session_id,
        other => panic!("expected SessionChanged, got {other:?}"),
    };
    assert_ne!(replacement, original);
    drop(ws);

    let (status, replacement_status) = http_post(
        addr,
        "/mcp",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "skope_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        replacement_status["result"]["structuredContent"]["session"]["id"],
        replacement
    );

    let (status, tools) = http_post(
        addr,
        "/mcp",
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, 200);
    assert!(tools["result"]["tools"].is_array());

    daemon.shutdown().await;
}
