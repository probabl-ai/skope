//! Per-session daemon core: session state, op dispatcher, accept loop.
//!
//! `run` binds both a UDS at `daemon/sock` and a TCP listener (HTTP+WS) on
//! 127.0.0.1, then accepts connections until the supplied `shutdown` future
//! resolves. Each accepted connection is handed off to `transport::ws` (UDS
//! WebSocket) or `transport::tcp` (HTTP routing + WS upgrade).

pub mod ops;
pub mod session;

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use tokio::net::UnixListener;
use tracing::{error, info, info_span, warn, Instrument};

use crate::agent::Provider;
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::git::GitRepo;
use crate::kernel::{KernelHandle, PythonPath};
use crate::permissions::{Autonomy, Gate, PermissionStore};
use crate::transport::{tcp, ws};

pub use session::{LiveEvent, PermissionOutcome, SessionHandle};

/// Outcome of the startup provider validation probe (`main.rs` does
/// the probe; `core::run` broadcasts it as a `LiveEvent` once the
/// session is ready).
///
/// `configured=false` → no `ANTHROPIC_API_KEY` at boot; `ok` is
/// meaningless in that case. `configured=true` plus `ok=false` →
/// probe failed, agent disabled for this session.
#[derive(Debug, Clone)]
pub struct ProviderStatus {
    pub configured: bool,
    pub ok: bool,
    pub model: String,
    pub error: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run<F>(
    workspace: WorkspacePaths,
    session: SessionId,
    sock: PathBuf,
    tcp_bind: SocketAddr,
    python: PythonPath,
    provider: Option<std::sync::Arc<dyn Provider>>,
    provider_status: ProviderStatus,
    autonomy: Autonomy,
    shutdown: F,
) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    // Bootstrap the workspace git repo before anything else writes to
    // disk. The repo is the durable record of plan-step commits;
    // creating it lazily later races with file edits.
    let git = GitRepo::new(workspace.root().to_path_buf());
    git.ensure().context("ensure workspace git repo")?;
    info!(root = %workspace.root().display(), "git repo ready");

    info!(python = %python.as_path().display(), "starting python kernel");
    let kernel = KernelHandle::start_in(python, Some(workspace.root()))
        .await
        .context("start kernel")?;
    info!(pid = kernel.pid(), "python kernel ready");
    if let Some(p) = provider.as_ref() {
        info!(model = p.model(), "agent provider configured");
    } else {
        info!("agent disabled (no provider)");
    }

    let store = std::sync::Arc::new(PermissionStore::load(&workspace).context("load permissions")?);
    let gate = Gate::new(store, autonomy);
    info!(level = %autonomy, "autonomy initialized");

    let state = SessionHandle::new(
        workspace.clone(),
        session.clone(),
        kernel.clone(),
        provider,
        gate,
    )?;

    // Broadcast the startup provider probe result as a live event so
    // any client that connects after this point gets the agent status
    // without waiting for the first `AgentRun`. The first subscriber
    // can also receive a buffered copy.
    state.emit_live(LiveEvent::AgentProviderStatus {
        configured: provider_status.configured,
        ok: provider_status.ok,
        model: provider_status.model,
        error: provider_status.error,
    });

    let uds = UnixListener::bind(&sock).with_context(|| format!("bind UDS {}", sock.display()))?;
    let tcp_listener = tokio::net::TcpListener::bind(tcp_bind)
        .await
        .with_context(|| format!("bind TCP {tcp_bind}"))?;
    let tcp_addr = tcp_listener.local_addr().context("read TCP local addr")?;

    info!(sock = %sock.display(), session = %session, "daemon listening (UDS)");
    info!(addr = %tcp_addr, "daemon listening (HTTP/WS) — open http://{tcp_addr}/");

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received");
                break;
            }
            accepted = uds.accept() => match accepted {
                Ok((stream, _addr)) => {
                    let id = state.next_client_id();
                    let s = state.clone();
                    let span = info_span!("client", id = id, transport = "uds");
                    tokio::spawn(async move {
                        match tokio_tungstenite::accept_async(stream).await {
                            Ok(socket) => {
                                if let Err(e) = ws::drive(s, socket).await {
                                    warn!(error = %e, "client task ended with error");
                                }
                            }
                            Err(e) => warn!(error = %e, "ws handshake failed"),
                        }
                    }.instrument(span));
                }
                Err(e) => error!(error = %e, "uds accept failed"),
            },
            accepted = tcp_listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let id = state.next_client_id();
                    let s = state.clone();
                    let span = info_span!("client", id = id, transport = "tcp", peer = %peer);
                    tokio::spawn(async move {
                        if let Err(e) = tcp::handle_connection(s, stream).await {
                            warn!(error = %e, "tcp task ended with error");
                        }
                    }.instrument(span));
                }
                Err(e) => error!(error = %e, "tcp accept failed"),
            },
        }
    }

    drop(uds);
    drop(tcp_listener);
    let _ = std::fs::remove_file(&sock);
    if let Err(e) = kernel.shutdown().await {
        warn!(error = %e, "kernel shutdown failed");
    }
    Ok(())
}
