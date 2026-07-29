//! Per-session daemon core: session state, op dispatcher, accept loop.
//!
//! `run` binds both a UDS at `daemon/sock` and a TCP listener (HTTP+WS) on
//! 127.0.0.1, then accepts connections until the supplied `shutdown` future
//! resolves. Each accepted connection is handed off to `transport::ws` (UDS
//! WebSocket) or `transport::tcp` (HTTP routing + WS upgrade).

pub mod daemon;
pub mod ops;
pub mod session;

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
#[cfg(unix)]
use tokio::net::UnixListener;
use tracing::{error, info, info_span, warn, Instrument};

use crate::agent::{Provider, ProviderError};
use crate::config::SkopeConfig;
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::git::GitRepo;
use crate::kernel::{KernelHandle, PythonPath};
use crate::permissions::{Autonomy, Gate, PermissionStore};
use crate::transport::tcp;
#[cfg(unix)]
use crate::transport::ws;

pub use daemon::{ControlEvent, Daemon};
pub use session::{LiveEvent, PermissionOutcome, SessionHandle};

/// Single source of truth for the "agent disabled, here's how to fix it"
/// hint. Surfaced in:
///   - the daemon's startup log,
///   - the `AgentProviderStatus.error` field for fresh subscribers,
///   - the `Event::Error` returned when `Op::AgentRun` is attempted while
///     disabled.
///
/// Clients (TUI, web) just display this string verbatim — no
/// provider-list logic duplicated per client.
pub const AGENT_DISABLED_HINT: &str = "no provider credentials — run `skope login`";

/// Probe the provider once and broadcast the result via `emit_live`. On
/// a permanent error (bad key / bad model id) we also `disable_provider`
/// so subsequent `AgentRun`s fail fast instead of hitting the API
/// again. Transient errors keep the provider configured — the user can
/// retry by sending a prompt.
///
/// Extracted from `run` so it can be exercised by tests without
/// standing up the full daemon (git repo, kernel, listeners).
pub async fn run_provider_validation(
    state: SessionHandle,
    provider: std::sync::Arc<dyn Provider>,
    model: String,
) {
    let (ok, disabled, error) = match provider.validate().await {
        Ok(()) => {
            info!(model = %model, "agent provider validated");
            (true, false, None)
        }
        Err(ProviderError::Permanent(msg)) => {
            error!(error = %msg, "agent provider validation failed; disabling agent");
            state.disable_provider();
            (false, true, Some(msg))
        }
        Err(other) => {
            let msg = format!("{other}");
            warn!(error = %msg, "agent provider probe inconclusive; keeping provider configured");
            (false, false, Some(msg))
        }
    };
    state.emit_live(LiveEvent::AgentProviderStatus {
        configured: true,
        ok,
        disabled,
        model,
        error,
    });
}

/// Snapshot of the provider configuration at daemon boot. `core::run`
/// kicks off validation in the background and broadcasts the probe
/// outcome via `LiveEvent::AgentProviderStatus` once it's known.
///
/// `configured=false` → no `ANTHROPIC_API_KEY` at boot; no probe runs.
#[derive(Debug, Clone)]
pub struct ProviderStatus {
    pub configured: bool,
    pub model: String,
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
    cfg: std::sync::Arc<SkopeConfig>,
    shutdown: F,
) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    // Bootstrap the workspace git repo before anything else writes to
    // disk. The repo is the durable record of plan-step commits;
    // creating it lazily later races with file edits. Skipped entirely
    // when `git_integration` is disabled in the user's config.
    let git = GitRepo::new(workspace.root().to_path_buf());
    if cfg.git_integration_enabled() {
        git.ensure().context("ensure workspace git repo")?;
        info!(root = %workspace.root().display(), "git repo ready");
    } else {
        info!("git integration disabled in config; skipping ensure_repo()");
    }

    info!(python = %python.as_path().display(), "starting python kernel");
    // Keep a copy of the interpreter path: the Daemon needs it to respawn
    // kernels on reset / session switch.
    let python_for_daemon = python.clone();
    let kernel = KernelHandle::start_in(python, Some(workspace.root()))
        .await
        .context("start kernel")?;
    info!(pid = kernel.pid(), "python kernel ready");
    if let Some(p) = provider.as_ref() {
        info!(model = p.model(), "agent provider configured");
    } else {
        error!("======================================================================");
        error!("  AGENT DISABLED");
        error!("  {AGENT_DISABLED_HINT}");
        error!("======================================================================");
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
        cfg.clone(),
    )?;

    // Announce the provider's *configured* state immediately so clients
    // see "agent ready" while the network probe is in flight. The probe
    // itself runs in the background (next block) and re-emits a fresh
    // status when it resolves. This keeps daemon startup latency off the
    // critical path of the TCP/UDS bind below.
    state.emit_live(LiveEvent::AgentProviderStatus {
        configured: provider_status.configured,
        ok: provider_status.configured,
        // No creds at boot → genuinely disabled; otherwise optimistic until
        // validation either confirms or flips us into the Permanent path.
        disabled: !provider_status.configured,
        model: provider_status.model.clone(),
        // Daemon owns the user-facing hint so TUI/web don't each carry a
        // copy that drifts when providers are added.
        error: if provider_status.configured {
            None
        } else {
            Some(AGENT_DISABLED_HINT.to_string())
        },
    });

    // Background validation: probe the provider, then re-broadcast the
    // result. Off the critical path of the TCP/UDS bind below so the
    // TUI client doesn't wait on a network round-trip to come up.
    if let Some(p) = state.provider() {
        tokio::spawn(run_provider_validation(
            state.clone(),
            p,
            provider_status.model.clone(),
        ));
    }

    // Bind every listener before publishing the TCP endpoint. Publication
    // is the startup-readiness marker used by auto-spawning clients.
    let tcp_listener = tokio::net::TcpListener::bind(tcp_bind)
        .await
        .with_context(|| format!("bind TCP {tcp_bind}"))?;
    let tcp_addr = tcp_listener.local_addr().context("read TCP local addr")?;

    // UDS is unix-only; Windows clients discover the TCP endpoint in the lock.
    #[cfg(windows)]
    let _ = &sock; // the UDS path is meaningless without a UDS listener
    #[cfg(unix)]
    let uds = UnixListener::bind(&sock).with_context(|| format!("bind UDS {}", sock.display()))?;
    crate::fs::daemon::LockFile::update_tcp_addr(&workspace, session.as_str(), tcp_addr)
        .context("publish daemon TCP address")?;

    // Wrap the session so it can be swapped in place (kernel reset /
    // session switch) without dropping connections. Accept loops and the
    // WS driver work against the `Daemon`, not a fixed `SessionHandle`.
    let daemon = Daemon::new(
        workspace.clone(),
        python_for_daemon,
        cfg.clone(),
        state.clone(),
        tcp_addr,
    );

    #[cfg(unix)]
    info!(sock = %sock.display(), session = %session, "daemon listening (UDS)");
    info!(
        addr = %tcp_addr,
        web = %format!("http://{tcp_addr}/"),
        mcp = %format!("http://{tcp_addr}/mcp"),
        "daemon listening (Web UI + MCP)"
    );

    // `tokio::select!` does not accept `#[cfg]` on its branches, so the
    // UDS branch (unix-only) forces two versions of the accept loop. The
    // per-connection work is factored into `spawn_*_client` so only the
    // branch wiring differs between platforms.
    tokio::pin!(shutdown);
    #[cfg(unix)]
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received");
                break;
            }
            accepted = uds.accept() => match accepted {
                Ok((stream, _addr)) => spawn_uds_client(&daemon, stream),
                Err(e) => error!(error = %e, "uds accept failed"),
            },
            accepted = tcp_listener.accept() => match accepted {
                Ok((stream, peer)) => spawn_tcp_client(&daemon, stream, peer),
                Err(e) => error!(error = %e, "tcp accept failed"),
            },
        }
    }
    #[cfg(not(unix))]
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received");
                break;
            }
            accepted = tcp_listener.accept() => match accepted {
                Ok((stream, peer)) => spawn_tcp_client(&daemon, stream, peer),
                Err(e) => error!(error = %e, "tcp accept failed"),
            },
        }
    }

    #[cfg(unix)]
    {
        drop(uds);
        let _ = std::fs::remove_file(&sock);
    }
    drop(tcp_listener);
    // Shut down the *current* kernel — the boot-time `kernel` may have been
    // replaced by a reset or session switch during the daemon's lifetime.
    if let Err(e) = daemon.current().kernel().shutdown().await {
        warn!(error = %e, "kernel shutdown failed");
    }
    Ok(())
}

/// Spawn a client task for a TCP connection (loopback HTTP/WS).
fn spawn_tcp_client(daemon: &Daemon, stream: tokio::net::TcpStream, peer: std::net::SocketAddr) {
    let id = daemon.next_client_id();
    let d = daemon.clone();
    let span = info_span!("client", id = id, transport = "tcp", peer = %peer);
    tokio::spawn(
        async move {
            if let Err(e) = tcp::handle_connection(d, stream).await {
                warn!(error = %e, "tcp task ended with error");
            }
        }
        .instrument(span),
    );
}

/// Spawn a client task for a UDS connection (unix only).
#[cfg(unix)]
fn spawn_uds_client(daemon: &Daemon, stream: tokio::net::UnixStream) {
    let id = daemon.next_client_id();
    let d = daemon.clone();
    let span = info_span!("client", id = id, transport = "uds");
    tokio::spawn(
        async move {
            match tokio_tungstenite::accept_async(stream).await {
                Ok(socket) => {
                    if let Err(e) = ws::drive(d, socket).await {
                        warn!(error = %e, "client task ended with error");
                    }
                }
                Err(e) => warn!(error = %e, "ws handshake failed"),
            }
        }
        .instrument(span),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::{Message, ProviderEvent, ToolSpec};
    use crate::agent::ProviderError;
    use crate::fs::daemon::bootstrap;
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Gate, PermissionStore};
    use async_trait::async_trait;
    use std::env;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use ulid::Ulid;

    /// Test fake provider: `validate` returns whatever the test wired in.
    /// `stream` is unimplemented since the tests never exercise it.
    struct FakeProvider {
        result: std::sync::Mutex<Option<Result<(), ProviderError>>>,
    }

    impl FakeProvider {
        fn new(result: Result<(), ProviderError>) -> Self {
            Self {
                result: std::sync::Mutex::new(Some(result)),
            }
        }
    }

    #[async_trait]
    impl Provider for FakeProvider {
        fn model(&self) -> &str {
            "fake-model"
        }
        async fn stream(
            &self,
            _system: &str,
            _messages: Vec<Message>,
            _tools: Vec<ToolSpec>,
            _events: mpsc::Sender<ProviderEvent>,
        ) -> Result<(), ProviderError> {
            unreachable!("FakeProvider::stream should not be called in validation tests")
        }
        async fn validate(&self) -> Result<(), ProviderError> {
            // Tests build a fresh fake per case, so a single `.take()` is fine.
            self.result
                .lock()
                .unwrap()
                .take()
                .expect("FakeProvider::validate called twice")
        }
    }

    async fn build_state(provider: Option<Arc<dyn Provider>>) -> Option<SessionHandle> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python).await.ok()?;
        let mut p = env::temp_dir();
        p.push(format!("skope-core-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let store = Arc::new(PermissionStore::load(&ws).unwrap());
        let gate = Gate::new(store, Autonomy::default());
        let cfg = Arc::new(SkopeConfig::default());
        Some(SessionHandle::new(ws, session, kernel, provider, gate, cfg).unwrap())
    }

    fn extract_status(ev: &LiveEvent) -> (bool, bool, bool, &str, Option<&str>) {
        match ev {
            LiveEvent::AgentProviderStatus {
                configured,
                ok,
                disabled,
                model,
                error,
            } => (
                *configured,
                *ok,
                *disabled,
                model.as_str(),
                error.as_deref(),
            ),
            other => panic!("expected AgentProviderStatus, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validation_ok_keeps_provider_and_emits_ok_status() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(Ok(())));
        let Some(state) = build_state(Some(provider.clone())).await else {
            return;
        };
        let mut rx = state.subscribe_live();
        run_provider_validation(state.clone(), provider, "m".into()).await;
        let ev = rx.recv().await.expect("status broadcast");
        let (configured, ok, disabled, model, error) = extract_status(&ev);
        assert!(configured && ok && !disabled && model == "m" && error.is_none());
        // Provider is still configured for `AgentRun`.
        assert!(state.provider().is_some(), "provider should remain enabled");
        // Cache is populated for late subscribers.
        let cached = state
            .current_provider_status()
            .expect("cached status present");
        assert!(matches!(
            cached,
            LiveEvent::AgentProviderStatus { ok: true, .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validation_permanent_disables_provider() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(Err(
            ProviderError::Permanent("bad key".into()),
        )));
        let Some(state) = build_state(Some(provider.clone())).await else {
            return;
        };
        let mut rx = state.subscribe_live();
        run_provider_validation(state.clone(), provider, "m".into()).await;
        let ev = rx.recv().await.expect("status broadcast");
        let (_, ok, disabled, _, error) = extract_status(&ev);
        assert!(!ok);
        assert!(disabled, "Permanent failure must set disabled=true");
        assert_eq!(error, Some("bad key"));
        // Permanent error → provider dropped so the next AgentRun short-circuits.
        assert!(
            state.provider().is_none(),
            "permanent error should disable provider"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn validation_transient_keeps_provider() {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::new(Err(
            ProviderError::Transient("network blip".into()),
        )));
        let Some(state) = build_state(Some(provider.clone())).await else {
            return;
        };
        let mut rx = state.subscribe_live();
        run_provider_validation(state.clone(), provider, "m".into()).await;
        let ev = rx.recv().await.expect("status broadcast");
        let (configured, ok, disabled, _, error) = extract_status(&ev);
        assert!(configured);
        assert!(!ok);
        assert!(
            !disabled,
            "Transient probe failure must NOT flip disabled — provider stays alive"
        );
        assert!(error.is_some());
        // Transient → provider stays so the user can retry by sending a prompt.
        assert!(
            state.provider().is_some(),
            "transient error should keep provider"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn current_provider_status_caches_latest_emit() {
        let Some(state) = build_state(None).await else {
            return;
        };
        assert!(state.current_provider_status().is_none());

        state.emit_live(LiveEvent::AgentProviderStatus {
            configured: true,
            ok: false,
            disabled: false,
            model: "m".into(),
            error: Some("probing".into()),
        });
        state.emit_live(LiveEvent::AgentProviderStatus {
            configured: true,
            ok: true,
            disabled: false,
            model: "m".into(),
            error: None,
        });

        // Late subscriber would only see the second event via the cache,
        // since `tokio::sync::broadcast` does not replay history.
        let ev = state.current_provider_status().unwrap();
        let (_, ok, _, _, error) = extract_status(&ev);
        assert!(ok && error.is_none(), "cache should hold the latest emit");
    }
}
