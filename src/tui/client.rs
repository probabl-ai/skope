//! WebSocket connection for the TUI client.
//!
//! Two transports: Unix domain socket on Unix and loopback TCP on Windows,
//! both discovered from `.skope/daemon/lock` (or overridden via `--addr`).
//! Both yield a `WebSocketStream` of an
//! async `Pin<Box<dyn AsyncRead + AsyncWrite>>` so the rest of the TUI
//! is transport-agnostic.

use std::net::SocketAddr;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, WebSocketStream};

use crate::fs::daemon::{pid_is_alive, LockFile};
use crate::fs::session::WorkspacePaths;

/// What we resolved the connection to: either a UDS path or a TCP addr.
#[derive(Debug, Clone)]
pub enum ConnectTarget {
    #[cfg(unix)]
    Uds(PathBuf),
    Tcp(SocketAddr),
}

impl ConnectTarget {
    /// Pick a target for `skope tui`:
    ///
    /// 1. If `addr` is set → TCP.
    /// 2. Else read `<workspace>/.skope/daemon/lock`; if `pid` is alive,
    ///    use its platform endpoint.
    /// 3. Else return an error. Callers that permit auto-spawn handle that
    ///    separately; attach-only clients never guess a daemon endpoint.
    ///
    pub fn resolve(workspace: &Path, addr: Option<SocketAddr>) -> Result<Self> {
        if let Some(addr) = addr {
            return Ok(Self::Tcp(addr));
        }
        discover(workspace)?.with_context(|| {
            format!(
                "no live skope daemon found in {}; start one or allow auto-spawn",
                workspace.display()
            )
        })
    }
}

/// Discover the endpoint published by this workspace's live daemon.
pub(super) fn discover(workspace: &Path) -> Result<Option<ConnectTarget>> {
    let workspace = std::path::absolute(workspace).context("resolve workspace path")?;
    let paths = WorkspacePaths::new(workspace.clone());
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let owner_active = LockFile::owner_active(&paths)?;
        let Some(lock) = LockFile::read(&paths)? else {
            if !owner_active {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                anyhow::bail!("live daemon did not publish its lock metadata");
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        if !pid_is_alive(lock.pid) {
            if !owner_active {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                anyhow::bail!("live daemon did not publish current lock metadata");
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        // Legacy daemons did not hold owner.lock. Their live pid remains
        // authoritative so clients attach instead of starting a competitor.
        if !owner_active {
            return target_for_lock(&workspace, &lock).map(Some);
        }
        if endpoint_ready(&workspace, &lock) {
            return target_for_lock(&workspace, &lock).map(Some);
        }
        if Instant::now() >= deadline {
            anyhow::bail!("live daemon {} did not publish its endpoint", lock.pid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn endpoint_ready(workspace: &Path, lock: &LockFile) -> bool {
    if lock.tcp_addr.is_some() {
        return true;
    }
    #[cfg(unix)]
    {
        let sock = if lock.sock.is_absolute() {
            lock.sock.clone()
        } else {
            workspace.join(&lock.sock)
        };
        sock.exists()
    }
    #[cfg(windows)]
    {
        let _ = workspace;
        false
    }
}

/// Resolve a live lock to the platform's local control endpoint.
pub(super) fn target_for_lock(workspace: &Path, lock: &LockFile) -> Result<ConnectTarget> {
    #[cfg(unix)]
    {
        let sock = if lock.sock.is_absolute() {
            lock.sock.clone()
        } else {
            workspace.join(&lock.sock)
        };
        Ok(ConnectTarget::Uds(sock))
    }
    #[cfg(windows)]
    {
        let _ = workspace;
        let addr = lock.tcp_addr.context(
            "live daemon lock has no TCP address; restart the daemon with this skope version",
        )?;
        Ok(ConnectTarget::Tcp(addr))
    }
}

/// A connected WebSocket. The inner stream is type-erased so both
/// transports flow through the same code paths.
pub struct Connection {
    ws: WebSocketStream<AnyStream>,
}

impl Connection {
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        use futures_util::SinkExt as _;
        self.ws.send(msg).await.context("ws send")?;
        Ok(())
    }

    pub async fn next(
        &mut self,
    ) -> Option<std::result::Result<Message, tokio_tungstenite::tungstenite::Error>> {
        use futures_util::StreamExt as _;
        self.ws.next().await
    }

    pub async fn close(&mut self) -> Result<()> {
        #[allow(unused_imports)]
        use futures_util::SinkExt;
        self.ws.close(None).await.context("ws close")?;
        Ok(())
    }
}

/// Open a WebSocket to the resolved target.
pub async fn connect(target: ConnectTarget) -> Result<Connection> {
    let ws = match target {
        #[cfg(unix)]
        ConnectTarget::Uds(path) => {
            let stream = UnixStream::connect(&path)
                .await
                .with_context(|| format!("connect uds {}", path.display()))?;
            let request = "ws://localhost/"
                .into_client_request()
                .context("build ws request")?;
            let (ws, _) = client_async(request, AnyStream::Uds(stream))
                .await
                .context("ws handshake (uds)")?;
            ws
        }
        ConnectTarget::Tcp(addr) => {
            let stream = TcpStream::connect(addr)
                .await
                .with_context(|| format!("connect tcp {addr} — is `skope daemon` running?"))?;
            let request = format!("ws://{addr}/ws")
                .into_client_request()
                .context("build ws request")?;
            let (ws, _) = client_async(request, AnyStream::Tcp(stream))
                .await
                .context("ws handshake (tcp)")?;
            ws
        }
    };
    Ok(Connection { ws })
}

/// Type-erased async stream over either a UDS or TCP socket.
///
/// `WebSocketStream` is generic over its inner I/O type. We need a
/// single concrete type so `Connection` doesn't have to be generic;
/// this enum forwards the four trait methods to whichever variant is
/// active.
pub enum AnyStream {
    #[cfg(unix)]
    Uds(UnixStream),
    Tcp(TcpStream),
}

impl AsyncRead for AnyStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            AnyStream::Uds(s) => Pin::new(s).poll_read(cx, buf),
            AnyStream::Tcp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for AnyStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            AnyStream::Uds(s) => Pin::new(s).poll_write(cx, buf),
            AnyStream::Tcp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            AnyStream::Uds(s) => Pin::new(s).poll_flush(cx),
            AnyStream::Tcp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            AnyStream::Uds(s) => Pin::new(s).poll_shutdown(cx),
            AnyStream::Tcp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}
