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

#[test]
fn tui_resolve_does_not_guess_default_port() {
    let workspace = std::env::temp_dir().join(format!("skope-resolve-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&workspace).unwrap();

    let error = ConnectTarget::resolve(&workspace, None).unwrap_err();
    assert!(
        error.to_string().contains("no live skope daemon found"),
        "unexpected error: {error:#}"
    );
}

/// End-to-end: `spawn_daemon` should start the cargo-built `skope`
/// binary, wait for the lock file + socket, return a `DaemonChild`,
/// and `shutdown()` should clean up gracefully.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_spawn_daemon_starts_then_shuts_down() {
    use std::path::PathBuf;
    use std::time::Duration;

    use skope::fs::daemon::LockFile;
    use skope::fs::session::WorkspacePaths;
    use skope::tui::{spawn_daemon, SpawnOptions};

    let Ok(python) = skope::kernel::find_python() else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let exe = PathBuf::from(env!("CARGO_BIN_EXE_skope"));
    let short = &ulid::Ulid::new().to_string()[..8];
    #[cfg(target_os = "macos")]
    let workspace = PathBuf::from(format!("/tmp/skope-spawn-{short}"));
    #[cfg(not(target_os = "macos"))]
    let workspace = std::env::temp_dir().join(format!("skope-spawn-{short}"));
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = WorkspacePaths::new(workspace.clone());

    // Auto-spawn must not inherit the direct daemon's fixed 8765 default.
    // Holding that port proves an omitted SpawnOptions::http requests port 0.
    let default_port = match std::net::TcpListener::bind("127.0.0.1:8765") {
        Ok(listener) => Some(listener),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => None,
        Err(e) => {
            eprintln!("skip: cannot reserve 127.0.0.1:8765: {e}");
            return;
        }
    };

    let opts = SpawnOptions {
        binary: Some(exe),
        python: Some(python.as_path().to_path_buf()),
        config_home: Some(workspace.join("user-config")),
        ..Default::default()
    };
    let (target, mut child) = spawn_daemon(&workspace, &opts).expect("spawn daemon");

    // Lock file should exist with the daemon's pid.
    let lock = LockFile::read(&paths)
        .unwrap()
        .expect("lock written by daemon");
    assert_eq!(lock.pid, child.pid());
    let tcp_addr = lock.tcp_addr.expect("published TCP address");
    assert_ne!(tcp_addr.port(), 0);
    assert_ne!(tcp_addr.port(), 8765);
    drop(default_port);

    let conn = connect(target).await.unwrap();
    handshake(conn).await;

    // Graceful shutdown. SIGINT → daemon's ctrl_c handler → lock cleanup.
    let started = std::time::Instant::now();
    child.shutdown(Duration::from_secs(5)).expect("shutdown");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "owned daemon was not reaped promptly"
    );

    // Lock file should be gone (daemon removes it on graceful exit).
    let after = LockFile::read(&paths).unwrap();
    assert!(after.is_none(), "expected lock to be removed");
}

#[test]
fn tui_spawn_daemon_reports_occupied_explicit_address_promptly() {
    use std::path::PathBuf;

    use skope::fs::daemon::LockFile;
    use skope::fs::session::WorkspacePaths;
    use skope::tui::{spawn_daemon, SpawnOptions};

    let Ok(python) = skope::kernel::find_python() else {
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let workspace = std::env::temp_dir().join(format!("skope-conflict-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = WorkspacePaths::new(workspace.clone());
    let options = SpawnOptions {
        binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_skope"))),
        http: Some(addr),
        python: Some(python.as_path().to_path_buf()),
        config_home: Some(workspace.join("user-config")),
        ..Default::default()
    };

    let started = std::time::Instant::now();
    let error = match spawn_daemon(&workspace, &options) {
        Ok(_) => panic!("spawn unexpectedly succeeded on occupied address"),
        Err(error) => error,
    };
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert!(error.to_string().contains("exited during startup"));
    assert!(LockFile::read(&paths).unwrap().is_none());
}

#[test]
fn concurrent_auto_spawns_produce_one_daemon() {
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};

    use skope::tui::{spawn_daemon, SpawnOptions};

    let Ok(python) = skope::kernel::find_python() else {
        return;
    };
    let short = &ulid::Ulid::new().to_string()[..8];
    #[cfg(target_os = "macos")]
    let workspace = PathBuf::from(format!("/tmp/skope-race-{short}"));
    #[cfg(not(target_os = "macos"))]
    let workspace = std::env::temp_dir().join(format!("skope-race-{short}"));
    std::fs::create_dir_all(&workspace).unwrap();
    let options = SpawnOptions {
        binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_skope"))),
        python: Some(python.as_path().to_path_buf()),
        config_home: Some(workspace.join("user-config")),
        ..Default::default()
    };
    let barrier = Arc::new(Barrier::new(2));
    let spawn = |barrier: Arc<Barrier>| {
        let workspace = workspace.clone();
        let options = options.clone();
        std::thread::spawn(move || {
            barrier.wait();
            spawn_daemon(&workspace, &options)
        })
    };
    let first = spawn(barrier.clone());
    let second = spawn(barrier);
    let first = first.join().unwrap();
    let second = second.join().unwrap();

    let (mut child, error) = match (first, second) {
        (Ok((_, child)), Err(error)) | (Err(error), Ok((_, child))) => (child, error),
        (Ok(_), Ok(_)) => panic!("both concurrent daemon spawns succeeded"),
        (Err(first), Err(second)) => panic!("both spawns failed: {first:#}; {second:#}"),
    };
    assert!(error.to_string().contains("exited during startup"));
    child.shutdown(std::time::Duration::from_secs(5)).unwrap();
}
