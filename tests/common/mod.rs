//! Shared test harness for integration tests.
//!
//! `Daemon::spawn` boots a real daemon on a temp workspace with an OS-picked
//! TCP port; `ws_uds`/`ws_tcp` open WebSocket clients on either transport.
//! `shutdown` returns once the server task has cleanly stopped.

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::SinkExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use ulid::Ulid;

use skope::core::{self, ProviderStatus};
use skope::fs::daemon::{acquire, bootstrap, LockFile};
use skope::fs::session::{SessionId, WorkspacePaths};
use skope::fs::session_log::{Event as SessionEvent, Record};
use skope::kernel::{find_python, PythonPath};
use skope::permissions::Autonomy;
use skope::transport::proto::{Event, Op};

#[allow(dead_code)] // each integration test only uses a subset of fields.
pub struct Daemon {
    pub paths: WorkspacePaths,
    pub session: SessionId,
    pub sock: PathBuf,
    pub tcp_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

#[allow(dead_code)] // each integration test only uses a subset of methods.
impl Daemon {
    /// Spawn a daemon for the existing integration tests (no kernel needed
    /// in protocol-only tests). Returns `None` if python3/python isn't
    /// available — callers should skip in that case.
    pub async fn spawn() -> Option<Self> {
        let python = find_python().ok()?;
        Some(Self::spawn_with_python(python).await)
    }

    pub async fn spawn_with_python(python: PythonPath) -> Self {
        let paths = tmp_workspace();
        bootstrap(&paths).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(paths.session_dir(&session)).unwrap();
        let daemon_lock = acquire(&paths, &session.to_string()).unwrap();
        let sock = daemon_lock.sock().to_path_buf();

        let tcp_bind: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let (tx, rx) = oneshot::channel::<()>();
        let server_paths = paths.clone();
        let server_session = session;
        let server_sock = sock.clone();
        let join = tokio::spawn(async move {
            let _daemon_lock = daemon_lock;
            core::run(
                server_paths,
                server_session,
                server_sock,
                tcp_bind,
                python,
                None, // no provider in tests
                ProviderStatus {
                    configured: false,
                    model: String::new(),
                },
                Autonomy::default(),
                std::sync::Arc::new(skope::config::SkopeConfig::default()),
                async {
                    let _ = rx.await;
                },
            )
            .await
            .unwrap();
        });
        // Endpoint publication means every listener has bound.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let tcp_addr = loop {
            if let Some(addr) = LockFile::read(&paths)
                .unwrap()
                .and_then(|lock| lock.tcp_addr)
            {
                break addr;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon listeners did not come up within 10s"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };

        Self {
            paths,
            session,
            sock,
            tcp_addr,
            shutdown_tx: Some(tx),
            join: Some(join),
        }
    }

    /// Open a WebSocket over the daemon's UDS (unix). The returned stream
    /// type is generic to the test helpers (`send_op`/`next_event`), so
    /// Windows transparently routes `ws_uds` over loopback TCP instead —
    /// letting the shared e2e tests run unchanged on both platforms.
    #[cfg(unix)]
    pub async fn ws_uds(&self) -> WebSocketStream<UnixStream> {
        let stream = UnixStream::connect(&self.sock).await.unwrap();
        let request = "ws://localhost/".into_client_request().unwrap();
        let (ws, _) = client_async(request, stream).await.unwrap();
        ws
    }

    #[cfg(windows)]
    pub async fn ws_uds(&self) -> WebSocketStream<TcpStream> {
        self.ws_tcp().await
    }

    pub async fn ws_tcp(&self) -> WebSocketStream<TcpStream> {
        let stream = TcpStream::connect(self.tcp_addr).await.unwrap();
        let request = format!("ws://{}/ws", self.tcp_addr)
            .into_client_request()
            .unwrap();
        let (ws, _) = client_async(request, stream).await.unwrap();
        ws
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(j) = self.join.take() {
            j.await.unwrap();
        }
        LockFile::remove(&self.paths).ok();
    }
}

#[allow(dead_code)]
pub async fn send_op<S>(ws: &mut WebSocketStream<S>, op: &Op)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let s = serde_json::to_string(op).unwrap();
    ws.send(Message::Text(s)).await.unwrap();
}

#[allow(dead_code)]
pub async fn next_event<S>(ws: &mut WebSocketStream<S>) -> skope::transport::proto::Event
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use futures_util::StreamExt;
    use skope::transport::proto::Event;
    loop {
        let msg = ws.next().await.expect("stream closed").expect("ws frame");
        if let Message::Text(text) = msg {
            let ev: Event =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad event {text}: {e}"));
            // The daemon now forwards a cached `AgentProviderStatus` to
            // every new client right after subscribe so late subscribers
            // see the agent state. Integration tests that don't exercise
            // the agent don't care about this packet; skip it transparently
            // so existing `next_event` assertions stay readable.
            if matches!(ev, Event::AgentProviderStatus { .. }) {
                continue;
            }
            return ev;
        }
    }
}

/// Subscribe and return the V1 records replayed before completion.
#[allow(dead_code)]
pub async fn subscribe<S>(ws: &mut WebSocketStream<S>, session_id: String) -> (usize, Vec<Record>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send_op(
        ws,
        &Op::Subscribe {
            session_id,
            after_seq: None,
        },
    )
    .await;
    let mut records = Vec::new();
    loop {
        match next_event(ws).await {
            Event::SessionRecord { record, .. } => records.push(*record),
            Event::SessionReplayComplete { replayed, .. } => {
                assert_eq!(
                    records.len(),
                    replayed,
                    "replay count must match V1 records"
                );
                return (replayed, records);
            }
            Event::SessionLogHeader { .. } => {}
            event => panic!("expected V1 replay record or completion, got {event:?}"),
        }
    }
}

/// Assert the V1 seed records that initialize every new session journal.
#[allow(dead_code)]
pub fn assert_initial_replay(records: &[Record]) {
    assert_eq!(
        records.len(),
        3,
        "fresh session must replay its V1 seed records"
    );
    assert!(matches!(
        records[0].event,
        SessionEvent::ContextEpochStarted { .. }
    ));
    assert!(matches!(
        records[1].event,
        SessionEvent::KernelBootstrapStarted { clean: true, .. }
    ));
    assert!(matches!(
        records[2].event,
        SessionEvent::KernelBootstrapReady { .. }
    ));
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.seq.get(), (index + 1) as u64);
    }
}

fn tmp_workspace() -> WorkspacePaths {
    let mut p: PathBuf = env::temp_dir();
    p.push(format!("skope-it-{}", Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    WorkspacePaths::new(p)
}
