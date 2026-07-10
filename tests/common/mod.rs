//! Shared test harness for integration tests.
//!
//! `Daemon::spawn` boots a real daemon on a temp workspace with a free TCP
//! port; `ws_uds`/`ws_tcp` open WebSocket clients on either transport.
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
use skope::kernel::{find_python, PythonPath};
use skope::permissions::Autonomy;
use skope::transport::proto::Op;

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
        let sock = acquire(&paths, session.as_str()).unwrap();

        let port = pick_free_port();
        let tcp_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let (tx, rx) = oneshot::channel::<()>();
        let server_paths = paths.clone();
        let server_session = session.clone();
        let server_sock = sock.clone();
        let join = tokio::spawn(async move {
            core::run(
                server_paths,
                server_session,
                server_sock,
                tcp_addr,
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
        // Wait until both listeners accept connections; a fixed sleep
        // flakes on slow CI runners.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            // Windows has no UDS listener; only the TCP one must come up.
            #[cfg(unix)]
            let uds_up = UnixStream::connect(&sock).await.is_ok();
            #[cfg(not(unix))]
            let uds_up = true;
            let tcp_up = TcpStream::connect(tcp_addr).await.is_ok();
            if uds_up && tcp_up {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon listeners did not come up within 10s"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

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

fn tmp_workspace() -> WorkspacePaths {
    let mut p: PathBuf = env::temp_dir();
    p.push(format!("skope-it-{}", Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    WorkspacePaths::new(p)
}

fn pick_free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}
