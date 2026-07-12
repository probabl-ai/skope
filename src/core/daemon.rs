//! Daemon-level wrapper around a swappable [`SessionHandle`].
//!
//! The daemon hosts one active session at a time but can replace it at
//! runtime — `Op::KernelReset` swaps the kernel in place, `Op::SessionSwitch`
//! swaps the whole session — without dropping client connections (the web UI
//! is served by this same daemon). Per-session broadcast channels stay
//! per-session (replay correctness pairs a receiver with one journal); a
//! daemon-scoped control channel tells each connection to re-fetch the
//! current handle and re-bootstrap. See `design/25-sessions-and-kernel-reset.md`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{bail, Result};
use tokio::sync::{broadcast, Mutex};
use tracing::{info, warn};

use crate::config::SkopeConfig;
use crate::core::session::{LiveEvent, SessionHandle};
use crate::fs::daemon::LockFile;
use crate::fs::journal::{EntryKind, KernelRestartReason};
use crate::fs::session::{resolve_session, SessionId, WorkspacePaths};
use crate::kernel::KernelHandle;
use crate::kernel::PythonPath;
use crate::permissions::{Gate, PermissionStore};

/// Capacity of the daemon control broadcast. Control events are rare
/// (one per reset/switch) and idempotent, so a small buffer is plenty.
const CONTROL_CAPACITY: usize = 16;

/// How long `kernel_reset` waits for an interrupted cell to finalize
/// before swapping the kernel anyway (the `Exited` envelope from the old
/// kernel's teardown is the backstop that frees a still-stuck slot).
const CELL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const CELL_DRAIN_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Daemon-scoped control event. Broadcast to every WS connection.
#[derive(Debug, Clone)]
pub enum ControlEvent {
    /// The active session was swapped; connections re-fetch `current()`
    /// and re-bootstrap their client.
    SessionChanged { session_id: String },
}

#[derive(Clone)]
pub struct Daemon {
    inner: Arc<DaemonInner>,
}

struct DaemonInner {
    workspace: WorkspacePaths,
    python: PythonPath,
    cfg: Arc<SkopeConfig>,
    tcp_addr: std::net::SocketAddr,
    /// The active session. Swapped by reset/switch; read per-op so an op
    /// racing a swap always lands on the new session. Held only to clone /
    /// replace — never across `.await`.
    current: RwLock<SessionHandle>,
    /// Daemon-scoped control plane, outliving any single session.
    control: broadcast::Sender<ControlEvent>,
    /// Serializes `kernel_reset` and `session_switch` against each other.
    lifecycle: Mutex<()>,
    /// Connection-id counter, daemon-scoped so ids stay unique across swaps.
    next_client_id: AtomicU64,
}

impl Daemon {
    pub fn new(
        workspace: WorkspacePaths,
        python: PythonPath,
        cfg: Arc<SkopeConfig>,
        initial: SessionHandle,
        tcp_addr: std::net::SocketAddr,
    ) -> Self {
        let (control, _) = broadcast::channel(CONTROL_CAPACITY);
        Self {
            inner: Arc::new(DaemonInner {
                workspace,
                python,
                cfg,
                tcp_addr,
                current: RwLock::new(initial),
                control,
                lifecycle: Mutex::new(()),
                next_client_id: AtomicU64::new(0),
            }),
        }
    }

    /// A clone of the current session handle. Cheap (`Arc`-backed).
    pub fn current(&self) -> SessionHandle {
        self.inner
            .current
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn workspace(&self) -> &WorkspacePaths {
        &self.inner.workspace
    }

    pub fn subscribe_control(&self) -> broadcast::Receiver<ControlEvent> {
        self.inner.control.subscribe()
    }

    pub fn next_client_id(&self) -> u64 {
        self.inner.next_client_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Replace the Python kernel with a fresh process, same session.
    /// Refused while an agent run is in flight; a running cell is
    /// interrupted and given a moment to finalize. Spawn-first: on spawn
    /// failure the old kernel is untouched. See `design/25`.
    pub async fn kernel_reset(&self) -> Result<()> {
        let _guard = self.inner.lifecycle.lock().await;
        let state = self.current();

        if state.agent_busy() {
            bail!("an agent run is in flight — cancel it first, then reset the kernel");
        }

        // Spawn the replacement before touching the old kernel so a failed
        // spawn leaves the session fully intact and retryable.
        let new =
            KernelHandle::start_in(self.inner.python.clone(), Some(self.inner.workspace.root()))
                .await?;
        let new_pid = new.pid();

        // Interrupt a running cell and let it finalize (it observes the
        // SIGINT, or the old kernel's `Exited` once we shut it down).
        if state.cell_busy() {
            let _ = state.kernel().interrupt();
            let deadline = std::time::Instant::now() + CELL_DRAIN_TIMEOUT;
            while state.cell_busy() && std::time::Instant::now() < deadline {
                tokio::time::sleep(CELL_DRAIN_POLL).await;
            }
        }

        let old = state.replace_kernel(new);
        let old_pid = old.pid();
        if let Err(e) = old.shutdown().await {
            warn!(error = %e, "old kernel shutdown after reset failed");
        }

        state
            .append(EntryKind::KernelRestarted {
                reason: KernelRestartReason::UserRequested,
                old_pid: Some(old_pid),
                new_pid,
            })
            .await?;
        info!(old_pid, new_pid, "kernel reset");
        Ok(())
    }

    /// Switch the daemon's active session in place. `None` creates a fresh
    /// session. Refused while a cell or agent run is in flight. Broadcasts
    /// `ControlEvent::SessionChanged` on success. See `design/25`.
    pub async fn session_switch(&self, target: Option<String>) -> Result<SessionId> {
        let _guard = self.inner.lifecycle.lock().await;
        let old = self.current();

        if old.agent_busy() {
            bail!("an agent run is in flight — cancel it first, then switch sessions");
        }
        if old.cell_busy() {
            bail!("a cell is running — wait for it or cancel it, then switch sessions");
        }

        // Resolve the target session and whether we're resuming an existing
        // one (resumed journals get a `kernel_restarted` banner).
        let (session, resumed) = match target {
            Some(raw) => {
                let id = SessionId::parse(&raw)
                    .ok_or_else(|| anyhow::anyhow!("invalid session id: {raw}"))?;
                if &id == old.session_id() {
                    bail!("already on session {id}");
                }
                if !self.inner.workspace.session_dir(&id).is_dir() {
                    bail!("unknown session: {id}");
                }
                (id, true)
            }
            None => (resolve_session(&self.inner.workspace, None)?, false),
        };

        // Spawn-first: a failed kernel spawn leaves the old session intact.
        let kernel =
            KernelHandle::start_in(self.inner.python.clone(), Some(self.inner.workspace.root()))
                .await?;
        let new_pid = kernel.pid();

        // Fresh permission store (session-scoped allows reset by design);
        // autonomy level carries over.
        let store = Arc::new(PermissionStore::load(&self.inner.workspace)?);
        let gate = Gate::new(store, old.autonomy());
        let new = match SessionHandle::new(
            self.inner.workspace.clone(),
            session.clone(),
            kernel.clone(),
            old.provider(),
            gate,
            self.inner.cfg.clone(),
        ) {
            Ok(h) => h,
            Err(e) => {
                // Roll back the just-spawned kernel; old session untouched.
                let _ = kernel.shutdown().await;
                return Err(e);
            }
        };

        // Seed the new handle's cached provider status so a client that
        // re-bootstraps onto it sees the agent badge without a re-probe.
        if let Some(LiveEvent::AgentProviderStatus {
            configured,
            ok,
            disabled,
            model,
            error,
        }) = old.current_provider_status()
        {
            new.emit_live(LiveEvent::AgentProviderStatus {
                configured,
                ok,
                disabled,
                model,
                error,
            });
        }

        // A resumed session's journal shows stale cells; record the restart
        // banner so both clients render it after replay.
        if resumed {
            new.append(EntryKind::KernelRestarted {
                reason: KernelRestartReason::SessionResumed,
                old_pid: None,
                new_pid,
            })
            .await?;
        }

        // Defensive: any pending approvals belong to the old session. They
        // auto-deny into the old journal (in practice none, since agent is
        // idle). Then perform the swap.
        old.prompter().cancel_all();
        *self
            .inner
            .current
            .write()
            .unwrap_or_else(|p| p.into_inner()) = new;

        if let Err(e) =
            LockFile::update_session(&self.inner.workspace, session.as_str(), self.inner.tcp_addr)
        {
            warn!(error = %e, "update lock session_id after switch failed");
        }
        let _ = self.inner.control.send(ControlEvent::SessionChanged {
            session_id: session.to_string(),
        });

        // Tear down the old kernel last (journal is fsynced per-append).
        if let Err(e) = old.kernel().shutdown().await {
            warn!(error = %e, "old kernel shutdown after switch failed");
        }
        info!(session = %session, resumed, "session switched");
        Ok(session)
    }
}
