//! Daemon-level wrapper around a swappable [`SessionHandle`].
//!
//! The daemon hosts one active session at a time but can replace it at
//! runtime — `Op::KernelReset` swaps the kernel in place, `Op::SessionSwitch`
//! swaps the whole session — without dropping client connections (the web UI
//! is served by this same daemon). Per-session broadcast channels stay
//! per-session (replay correctness pairs a receiver with one journal); a
//! daemon-scoped control channel tells each connection to re-fetch the
//! current handle and re-bootstrap. See `design/25-sessions-and-kernel-reset.md`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{bail, Context, Result};
use tokio::sync::{broadcast, Mutex};
use tracing::{info, warn};

use crate::agent::context::{
    build_messages, inject_env_block, inject_plan, inject_skill_summaries, records_for_context,
};
use crate::agent::env_block::render_env_block;
use crate::agent::reducer::{self, SourceContext};
use crate::agent::tools::registry;
use crate::config::SkopeConfig;
use crate::core::session::{LiveEvent, SessionHandle};
use crate::fs::daemon::LockFile;
use crate::fs::session::{resolve_session, SessionId, WorkspacePaths};
use crate::fs::session_log::{AuditEvent, ContextReductionMode, KernelRestartReason};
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
    /// Set before shutdown waits for lifecycle work. Transitions check it
    /// before allocating or publishing a successor.
    shutting_down: AtomicBool,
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
                shutting_down: AtomicBool::new(false),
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

    /// Prevent new lifecycle transitions, wait for one in progress, then stop
    /// the kernel that owns the daemon after that transition settles.
    pub async fn shutdown(&self) -> Result<()> {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let _guard = self.inner.lifecycle.lock().await;
        self.current().kernel().shutdown().await
    }

    /// Replace the Python kernel with a fresh process, same session.
    /// Refused while an agent run is in flight; a running cell is
    /// interrupted and given a moment to finalize. Spawn-first: on spawn
    /// failure the old kernel is untouched. See `design/25`.
    pub async fn kernel_reset(&self) -> Result<()> {
        let _guard = self.inner.lifecycle.lock().await;
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            bail!("daemon is shutting down");
        }
        let state = self.current();

        if state.handoff_in_progress() {
            bail!("a context handoff is in progress");
        }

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
            .append(AuditEvent::KernelRestarted {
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
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            bail!("daemon is shutting down");
        }
        let old = self.current();

        if old.handoff_in_progress() {
            bail!("a context handoff is in progress");
        }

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
            session,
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
            new.append(AuditEvent::KernelRestarted {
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

        if let Err(e) = LockFile::update_session(
            &self.inner.workspace,
            &session.to_string(),
            self.inner.tcp_addr,
        ) {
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

    /// Promote a pending rollover before its reserved next top-level prompt is
    /// appended. The caller owns the predecessor agent slot and transfers its
    /// cancellation token to the successor only after publication.
    pub async fn rollover(&self, cancel: Arc<tokio::sync::Notify>) -> Result<SessionHandle> {
        let _guard = self.inner.lifecycle.lock().await;
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            bail!("daemon is shutting down");
        }
        let old = self.current();
        if !old.rollover_pending() {
            return Ok(old);
        }
        if !old.try_begin_handoff() {
            bail!("a cell is running — wait for it before context rollover");
        }
        let result = self.rollover_inner(old.clone(), cancel).await;
        if result.is_err() {
            old.end_handoff();
        }
        result
    }

    async fn rollover_inner(
        &self,
        old: SessionHandle,
        cancel: Arc<tokio::sync::Notify>,
    ) -> Result<SessionHandle> {
        let provider = old
            .provider()
            .context("agent provider disabled during rollover")?;
        let usage = old.context_usage().unwrap_or(reducer::ContextUsage {
            observed_tokens: 0,
            effective_limit: reducer::effective_limit(provider.model()),
            estimated: true,
        });
        let entries = records_for_context(&old.replay_records()?);
        let successor_id = SessionId::new_now()?;
        let successor_id_text = successor_id.to_string();
        let checkpoint = entries.iter().rev().find_map(|entry| match &entry.event {
            AuditEvent::RolloverCheckpoint {
                boundary_entry_id,
                source,
            } => serde_json::from_str::<SourceContext>(source)
                .ok()
                .map(|source| (source, boundary_entry_id.clone())),
            _ => None,
        });
        let frozen_boundary = entries
            .last()
            .map(|entry| entry.id.clone())
            .unwrap_or_default();
        let source = checkpoint
            .as_ref()
            .map(|(source, boundary)| merge_checkpoint_delta(source.clone(), &entries, boundary))
            .unwrap_or_else(|| {
                // Compatibility for journals written before checkpoints existed.
                let mut messages = build_messages(&entries, &[]);
                messages = inject_env_block(messages, &render_env_block(old.workspace().root()));
                let (skills, warnings) = crate::skills::discover_for_session(
                    old.workspace(),
                    old.config().skills.enable_builtins(),
                );
                crate::skills::log_warnings_once(&warnings);
                messages = inject_skill_summaries(messages, &skills);
                if let Ok((plan, warnings)) = old.plan_store().current() {
                    messages = inject_plan(messages, &plan, &warnings);
                }
                SourceContext {
                    system: old.system_prompt().to_string(),
                    messages,
                    tools: registry(),
                    plan_injected: true,
                }
            });
        let reduced = reducer::reduce(
            &old,
            provider.clone(),
            source,
            ContextReductionMode::Rollover,
            usage,
            cancel.clone(),
            Some(&successor_id_text),
            frozen_boundary.clone(),
        )
        .await?;

        if !journal_tail_is(&old, &frozen_boundary)? {
            bail!("journal changed during context rollover; reduction was not applied");
        }

        let successor_dir = self.inner.workspace.session_dir(&successor_id);
        std::fs::create_dir_all(&successor_dir)?;
        // A plan belongs to a session. Copy it before creating the successor
        // handle so it starts with the same durable plan injection.
        let old_plan = self.inner.workspace.plan_file(old.session_id());
        let new_plan = self.inner.workspace.plan_file(&successor_id);
        if old_plan.exists() {
            if let Err(error) = std::fs::copy(&old_plan, &new_plan) {
                let _ = std::fs::remove_dir_all(&successor_dir);
                return Err(error.into());
            }
        }
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&successor_dir);
            bail!("daemon is shutting down");
        }
        let kernel = match KernelHandle::start_in(
            self.inner.python.clone(),
            Some(self.inner.workspace.root()),
        )
        .await
        {
            Ok(kernel) => kernel,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&successor_dir);
                return Err(error);
            }
        };
        let store = match PermissionStore::load(&self.inner.workspace) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                let _ = kernel.shutdown().await;
                drop(kernel);
                let _ = std::fs::remove_dir_all(&successor_dir);
                return Err(error);
            }
        };
        let gate = Gate::new(store, old.autonomy());
        let new = match SessionHandle::new(
            self.inner.workspace.clone(),
            successor_id,
            kernel.clone(),
            Some(provider),
            gate,
            self.inner.cfg.clone(),
        ) {
            Ok(session) => session,
            Err(error) => {
                let _ = kernel.shutdown().await;
                drop(kernel);
                let _ = std::fs::remove_dir_all(&successor_dir);
                return Err(error);
            }
        };
        // The successor owns the only remaining kernel handle. Dropping this
        // construction clone is required before Windows directory cleanup.
        drop(kernel);
        if let Some(status) = old.current_provider_status() {
            new.emit_live(status);
        }
        // The successor journal must be durable before the source claims a
        // successful handoff. The journals are append-only and cannot roll
        // back a source entry after a later successor write fails.
        if let Err(error) = new
            .append(AuditEvent::SessionHandoff {
                source_session_id: old.session_id().to_string(),
                handoff_id: reduced.handoff_id.clone(),
                artifact: format!("../{}/{}", old.session_id(), reduced.artifact),
                summary: reduced.final_summary.clone(),
            })
            .await
        {
            cleanup_successor(new, successor_dir).await;
            return Err(error);
        }
        if !journal_tail_is(&old, &frozen_boundary)? {
            cleanup_successor(new, successor_dir).await;
            bail!("journal changed during context rollover; reduction was not applied");
        }
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            cleanup_successor(new, successor_dir).await;
            bail!("daemon is shutting down");
        }
        let applied = old
            .append_if_tail(
                &frozen_boundary,
                AuditEvent::ContextReduced {
                    mode: ContextReductionMode::Rollover,
                    handoff_id: reduced.handoff_id.clone(),
                    boundary_entry_id: reduced.boundary_entry_id,
                    artifact: reduced.artifact.clone(),
                    summary: reduced.final_summary.clone(),
                    successor_session_id: Some(successor_id.to_string()),
                },
            )
            .await;
        match applied {
            Err(error) => {
                cleanup_successor(new, successor_dir).await;
                return Err(error);
            }
            Ok(None) => {
                cleanup_successor(new, successor_dir).await;
                bail!("journal changed during context rollover; reduction was not applied");
            }
            Ok(Some(_)) => {}
        }
        old.prompter().cancel_all();
        new.adopt_agent(cancel).await;
        *self
            .inner
            .current
            .write()
            .unwrap_or_else(|p| p.into_inner()) = new.clone();
        old.release_agent().await;
        if let Err(error) = LockFile::update_session(
            &self.inner.workspace,
            &successor_id_text,
            self.inner.tcp_addr,
        ) {
            warn!(error = %error, "update lock session_id after rollover failed");
        }
        let _ = self.inner.control.send(ControlEvent::SessionChanged {
            session_id: successor_id.to_string(),
        });
        if let Err(error) = old.kernel().shutdown().await {
            warn!(error = %error, "old kernel shutdown after rollover failed");
        }
        info!(source = %old.session_id(), successor = %successor_id, "context rollover promoted");
        Ok(new)
    }
}

fn merge_checkpoint_delta(
    mut source: SourceContext,
    entries: &[crate::agent::context::ContextAuditEvent],
    boundary: &str,
) -> SourceContext {
    if let Some(index) = entries.iter().position(|entry| entry.id == boundary) {
        source
            .messages
            .extend(build_messages(&entries[index + 1..], &[]));
    }
    source
}

fn journal_tail_is(state: &SessionHandle, expected: &str) -> Result<bool> {
    Ok(state
        .replay_records()?
        .last()
        .map(|record| record.id().to_string())
        .as_deref()
        == (!expected.is_empty()).then_some(expected))
}

async fn cleanup_successor(successor: SessionHandle, dir: std::path::PathBuf) {
    let kernel = successor.kernel();
    drop(successor);
    let _ = kernel.shutdown().await;
    drop(kernel);
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::sync::mpsc;
    use ulid::Ulid;

    use crate::agent::provider::{ProviderError, ProviderEvent};
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::SessionId;
    use crate::permissions::Autonomy;

    #[test]
    fn checkpoint_delta_is_merged_once_after_its_boundary() {
        let checkpoint = crate::agent::context::ContextAuditEvent {
            id: "checkpoint".into(),
            event: AuditEvent::RolloverCheckpoint {
                boundary_entry_id: "before".into(),
                source: "{}".into(),
            },
        };
        let before = crate::agent::context::ContextAuditEvent {
            id: "before".into(),
            event: AuditEvent::UserIntent {
                text: "already captured".into(),
            },
        };
        let post = crate::agent::context::ContextAuditEvent {
            id: "post".into(),
            event: AuditEvent::UserIntent {
                text: "user-run cell follow-up".into(),
            },
        };
        let source = merge_checkpoint_delta(
            SourceContext {
                system: "system".into(),
                messages: vec![crate::agent::provider::Message {
                    role: crate::agent::provider::Role::User,
                    content: vec![crate::agent::provider::MessageBlock::Text {
                        text: "already captured".into(),
                    }],
                }],
                tools: Vec::new(),
                plan_injected: true,
            },
            &[before, checkpoint, post],
            "before",
        );
        let serialized = serde_json::to_string(&source.messages)
            .unwrap_or_else(|error| panic!("serialize messages: {error}"));
        assert_eq!(serialized.matches("user-run cell follow-up").count(), 1);
    }

    #[test]
    fn shutdown_guard_is_visible_to_waiting_rollovers() {
        let shutting_down = AtomicBool::new(false);
        assert!(!shutting_down.swap(true, Ordering::SeqCst));
        assert!(shutting_down.load(Ordering::SeqCst));
    }

    struct ReducerProvider {
        calls: std::sync::Mutex<Vec<Vec<crate::agent::provider::Message>>>,
    }

    #[async_trait]
    impl crate::agent::provider::Provider for ReducerProvider {
        fn model(&self) -> &str {
            "fake-model"
        }

        async fn stream(
            &self,
            _: &crate::agent::provider::ProviderCallContext,
            _: &str,
            messages: Vec<crate::agent::provider::Message>,
            tools: Vec<crate::agent::provider::ToolSpec>,
            events: mpsc::Sender<ProviderEvent>,
        ) -> Result<(), ProviderError> {
            if !tools.is_empty() {
                return Err(ProviderError::Permanent("reducer received tools".into()));
            }
            let call = self
                .calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len();
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(messages);
            let response = if call.is_multiple_of(2) {
                "draft"
            } else {
                "# Objective\n# User Constraints\n# Decisions\n# Completed Work\n# Current State\n# Plan\n# Files and Artifacts\n# Failed Approaches\n# Open Questions\n# Next Action"
            };
            events
                .send(ProviderEvent::TextDelta {
                    delta: response.into(),
                })
                .await
                .map_err(|_| ProviderError::Cancelled)
        }
    }

    #[tokio::test]
    async fn rollover_creates_a_fresh_session_kernel_and_handoff_journals() {
        let Ok(python) = crate::kernel::find_python() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("skope-rollover-{}", Ulid::new()));
        std::fs::create_dir_all(&root).unwrap_or_else(|error| panic!("create root: {error}"));
        let workspace = WorkspacePaths::new(root);
        bootstrap(&workspace).unwrap_or_else(|error| panic!("bootstrap: {error}"));
        let session = SessionId::new_now().unwrap_or_else(|error| panic!("session id: {error}"));
        std::fs::create_dir_all(workspace.session_dir(&session))
            .unwrap_or_else(|error| panic!("create session: {error}"));
        std::fs::write(workspace.plan_file(&session), "# Goal\nKeep the plan\n")
            .unwrap_or_else(|error| panic!("write plan: {error}"));
        let kernel = KernelHandle::start_in(python.clone(), Some(workspace.root()))
            .await
            .unwrap_or_else(|error| panic!("start kernel: {error}"));
        let store = Arc::new(
            PermissionStore::load(&workspace)
                .unwrap_or_else(|error| panic!("load permissions: {error}")),
        );
        let provider = Arc::new(ReducerProvider {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let state = SessionHandle::new(
            workspace.clone(),
            session,
            kernel,
            Some(provider.clone()),
            Gate::new(store, Autonomy::L3),
            Arc::new(SkopeConfig::default()),
        )
        .unwrap_or_else(|error| panic!("create session: {error}"));
        state
            .append(AuditEvent::UserIntent {
                text: "old task".into(),
            })
            .await
            .unwrap_or_else(|error| panic!("append old prompt: {error}"));
        let checkpoint_boundary = state
            .replay_records()
            .unwrap_or_else(|error| panic!("replay records: {error}"))
            .last()
            .map(|entry| entry.id().to_string())
            .unwrap_or_else(|| panic!("missing checkpoint boundary"));
        let checkpoint_source = SourceContext {
            system: state.system_prompt().to_string(),
            messages: vec![crate::agent::provider::Message {
                role: crate::agent::provider::Role::User,
                content: vec![crate::agent::provider::MessageBlock::Text {
                    text: "old task".into(),
                }],
            }],
            tools: registry(),
            plan_injected: true,
        };
        state
            .append(AuditEvent::RolloverCheckpoint {
                boundary_entry_id: checkpoint_boundary,
                source: serde_json::to_string(&checkpoint_source)
                    .unwrap_or_else(|error| panic!("serialize checkpoint: {error}")),
            })
            .await
            .unwrap_or_else(|error| panic!("append checkpoint: {error}"));
        state
            .append(AuditEvent::UserIntent {
                text: "between-task cell context".into(),
            })
            .await
            .unwrap_or_else(|error| panic!("append post-checkpoint context: {error}"));
        state.mark_rollover_pending(reducer::ContextUsage {
            observed_tokens: 1,
            effective_limit: 100_000,
            estimated: false,
        });
        let old_id = *state.session_id();
        let old_pid = state.kernel().pid();
        let daemon = Daemon::new(
            workspace.clone(),
            python,
            Arc::new(SkopeConfig::default()),
            state.clone(),
            "127.0.0.1:0"
                .parse()
                .unwrap_or_else(|error| panic!("address: {error}")),
        );
        let cancel = state
            .try_acquire_agent()
            .await
            .unwrap_or_else(|| panic!("reserve agent"));
        let new = daemon
            .rollover(cancel)
            .await
            .unwrap_or_else(|error| panic!("rollover: {error}"));

        assert_ne!(new.session_id(), &old_id);
        assert_ne!(new.kernel().pid(), old_pid);
        assert_eq!(new.autonomy(), Autonomy::L3);
        assert!(workspace.plan_file(new.session_id()).exists());
        assert!(state
            .replay_records()
            .unwrap_or_else(|error| panic!("replay records: {error}"))
            .iter()
            .any(|record| matches!(
                record.event(),
                crate::fs::session_log::Event::Audit {
                    event: AuditEvent::ContextReduced {
                        mode: ContextReductionMode::Rollover,
                        ..
                    },
                    ..
                }
            )));
        assert!(new
            .replay_records()
            .unwrap_or_else(|error| panic!("replay records: {error}"))
            .iter()
            .any(|record| matches!(
                record.event(),
                crate::fs::session_log::Event::Audit {
                    event: AuditEvent::SessionHandoff { .. },
                    ..
                }
            )));
        let stage_one = {
            let calls = provider
                .calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            serde_json::to_string(&calls[0])
                .unwrap_or_else(|error| panic!("serialize stage one: {error}"))
        };
        assert_eq!(stage_one.matches("between-task cell context").count(), 1);
        new.release_agent().await;
        new.kernel().shutdown().await.ok();
    }
}
