//! Smoke test for the TUI client skeleton.
//!
//! Boots an in-process daemon and verifies that `tui::connect` + the
//! hello/subscribe handshake produce a `Welcome` followed by a
//! `Subscribed` event over both UDS and TCP transports. The actual
//! terminal rendering is exercised in later PRs once the renderer
//! lands; the skeleton's job is just to talk the protocol.

mod common;

use common::Daemon;
use skope::transport::proto::{Event, Op};
use skope::tui::{connect, ConnectTarget};
use tokio_tungstenite::tungstenite::Message;

async fn handshake(mut conn: skope::tui::Connection) {
    // Hello + Subscribe.
    let hello = serde_json::to_string(&Op::Hello {
        client: Some("tui-smoke".into()),
    })
    .unwrap();
    conn.send(Message::Text(hello)).await.unwrap();
    let sub = serde_json::to_string(&Op::Subscribe { from: None }).unwrap();
    conn.send(Message::Text(sub)).await.unwrap();

    let mut saw_welcome = false;
    let mut saw_subscribed = false;
    for _ in 0..32 {
        let msg = conn.next().await.expect("stream closed").expect("ws frame");
        let text = match msg {
            Message::Text(t) => t,
            _ => continue,
        };
        let event: Event = serde_json::from_str(&text).unwrap();
        match event {
            Event::Welcome { .. } => saw_welcome = true,
            Event::Subscribed { .. } => {
                saw_subscribed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_welcome, "expected Welcome event");
    assert!(saw_subscribed, "expected Subscribed event");

    let _ = conn.close().await;
}

// UDS is unix-only; Windows exercises the same handshake over TCP below.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_handshake_over_uds() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let target = ConnectTarget::Uds(daemon.sock.clone());
    let conn = connect(target).await.unwrap();
    handshake(conn).await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_handshake_over_tcp() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let target = ConnectTarget::Tcp(daemon.tcp_addr);
    let conn = connect(target).await.unwrap();
    handshake(conn).await;
    daemon.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_resolve_prefers_uds_when_lock_alive() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    // No --addr → resolve picks UDS off the lock file the daemon wrote.
    let target = ConnectTarget::resolve(daemon.paths.root(), None).unwrap();
    match target {
        ConnectTarget::Uds(path) => assert_eq!(path, daemon.sock),
        ConnectTarget::Tcp(addr) => panic!("expected UDS, got TCP {addr}"),
    }
    daemon.shutdown().await;
}

/// End-to-end: `spawn_daemon` should start the cargo-built `skope`
/// binary, wait for the lock file + socket, return a `DaemonChild`,
/// and `shutdown()` should clean up gracefully.
#[test]
fn tui_spawn_daemon_starts_then_shuts_down() {
    use std::path::PathBuf;
    use std::time::Duration;

    use skope::fs::daemon::LockFile;
    use skope::fs::session::WorkspacePaths;
    use skope::tui::{spawn_daemon, SpawnOptions};

    if skope::kernel::find_python().is_err() {
        eprintln!("skip: python interpreter not available");
        return;
    }

    let exe = PathBuf::from(env!("CARGO_BIN_EXE_skope"));
    // macOS limits UDS paths to ~104 bytes; the default temp dir
    // (`/var/folders/.../T/`) plus our workspace path plus
    // `/.skope/daemon/sock` already exceeds that. Use `/tmp` and a
    // short id.
    let short = &ulid::Ulid::new().to_string()[..8];
    let workspace = PathBuf::from(format!("/tmp/skope-spawn-{short}"));
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = WorkspacePaths::new(workspace.clone());

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let opts = SpawnOptions {
        binary: Some(exe),
        http: Some(format!("127.0.0.1:{port}").parse().unwrap()),
        ..Default::default()
    };
    let mut child = spawn_daemon(&workspace, &opts).expect("spawn daemon");

    // Lock file should exist with the daemon's pid.
    let lock = LockFile::read(&paths)
        .unwrap()
        .expect("lock written by daemon");
    assert_eq!(lock.pid, child.pid());

    // Graceful shutdown. SIGINT → daemon's ctrl_c handler → lock cleanup.
    child.shutdown(Duration::from_secs(5)).expect("shutdown");

    // Lock file should be gone (daemon removes it on graceful exit).
    let after = LockFile::read(&paths).unwrap();
    assert!(after.is_none(), "expected lock to be removed");
}
