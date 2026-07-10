//! WebSocket connection for the TUI client.
//!
//! Two transports: Unix domain socket (preferred; discovered from
//! `.skope/daemon/lock`) and TCP fallback (default `127.0.0.1:8765`,
//! overridable via `--addr`). Both yield a `WebSocketStream` of an
//! async `Pin<Box<dyn AsyncRead + AsyncWrite>>` so the rest of the TUI
//! is transport-agnostic.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::{Context as _, Result};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, WebSocketStream};

#[cfg(unix)]
use crate::fs::daemon::pid_is_alive;
#[cfg(unix)]
use crate::fs::daemon::LockFile;
#[cfg(unix)]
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
    /// 2. (unix) Else read `<workspace>/.skope/daemon/lock`; if `pid` is
    ///    alive, use its UDS socket.
    /// 3. Else fall back to TCP `127.0.0.1:8765` (default daemon bind).
    ///    Auto-spawn happens in a later PR; today this surfaces a
    ///    connection error if no daemon is running.
    ///
    /// Windows has no UDS, so step 2 is skipped — the daemon is reached
    /// over loopback TCP. A non-default daemon `--http` port therefore
    /// needs an explicit `--addr` on the client.
    // ponytail: default-port TCP fallback on Windows; record the bound
    // addr in the lock if custom ports there ever matter.
    pub fn resolve(workspace: &Path, addr: Option<SocketAddr>) -> Result<Self> {
        if let Some(addr) = addr {
            return Ok(Self::Tcp(addr));
        }
        #[cfg(unix)]
        {
            let paths = WorkspacePaths::new(workspace.to_path_buf());
            if let Some(lock) = LockFile::read(&paths)? {
                if pid_is_alive(lock.pid) {
                    let sock = if lock.sock.is_absolute() {
                        lock.sock
                    } else {
                        workspace.join(&lock.sock)
                    };
                    return Ok(Self::Uds(sock));
                }
            }
        }
        #[cfg(windows)]
        let _ = workspace;
        // Default daemon bind (127.0.0.1:8765) as a const, no parse.
        Ok(Self::Tcp(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(127, 0, 0, 1),
            8765,
        ))))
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
