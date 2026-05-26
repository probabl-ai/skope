//! Shared in-memory state for the running session.
//!
//! `SessionHandle` is the single object the WS loop, ops dispatcher, and
//! kernel driver use to interact with notebook state. It owns:
//! - the JSONL writer (behind a mutex)
//! - the broadcast channel that fans appended entries out to subscribers
//! - the broadcast channel for live (non-persisted) cell stdout/stderr
//! - the Python kernel handle (eagerly spawned on session creation)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{broadcast, Mutex};
use tracing::warn;

use crate::agent::Provider;
use crate::backlog::BacklogStore;
use crate::files::ReadCache;
use crate::fs::notebook::{read_all, Entry, EntryKind, NotebookWriter, PermissionDecisionKind};
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::git::GitRepo;
use crate::kernel::KernelHandle;
use crate::permissions::{Autonomy, Decision, Gate, GateOutcome, PermissionRequest, Prompter};
use crate::plans::PlanStore;
use crate::snapshots::Snapshots;

const BROADCAST_CAPACITY: usize = 1024;
const LIVE_CAPACITY: usize = 1024;

#[derive(Clone)]
pub struct SessionHandle {
    inner: Arc<Inner>,
}

/// Result of `SessionHandle::run_with_permission`.
pub enum PermissionOutcome<T> {
    /// The gate allowed the action and it produced this value.
    Ran(T),
    /// The action was denied (hard deny, user click, or cancelled wait).
    Denied { reason: String },
}

/// Result of `SessionHandle::cell_run`: the assembled envelope plus the
/// id of the `cell_exec` notebook entry the run produced.
pub struct CellRunResult {
    pub envelope: crate::fs::notebook::CellEnvelope,
    pub entry_id: String,
}

#[derive(Debug, Clone)]
pub enum LiveEvent {
    CellStdout {
        cell_id: String,
        chunk: String,
    },
    CellStderr {
        cell_id: String,
        chunk: String,
    },
    AgentToken {
        delta: String,
    },
    /// Debug payload emitted before each provider call (including retries).
    AgentProviderRequest {
        turn: u32,
        attempt: u32,
        model: String,
        system: String,
        messages: serde_json::Value,
        tools: serde_json::Value,
    },
    /// Debug payload emitted after each provider call completes.
    AgentProviderResponse {
        turn: u32,
        attempt: u32,
        duration_ms: u64,
        text: String,
        tool_uses: serde_json::Value,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        stop_reason: Option<String>,
        error: Option<String>,
    },
    /// A tool is waiting for approval. UIs render an inline card.
    PermissionPending {
        request_id: String,
        tool: String,
        scope: String,
        rationale: Option<String>,
    },
    /// A pending approval has been resolved (so UIs can drop the card).
    PermissionResolved {
        request_id: String,
        decision: PermissionDecisionKind,
    },
    /// The session autonomy level changed.
    AutonomyChanged {
        level: String,
    },
    /// The plan has been (re)written on disk. UIs reload the plan tab.
    PlanUpdated {
        plan: crate::plans::Plan,
        warnings: Vec<crate::plans::PlanWarning>,
    },
    /// The backlog has been (re)written. UIs reload the backlog view.
    BacklogUpdated {
        backlog: crate::backlog::Backlog,
        warnings: Vec<crate::backlog::BacklogWarning>,
    },
    /// Outcome of the startup provider probe. Emitted once at session
    /// bootstrap so a client connecting after the daemon comes up can
    /// render the agent's status badge without waiting for the first
    /// `AgentRun`.
    AgentProviderStatus {
        configured: bool,
        ok: bool,
        model: String,
        error: Option<String>,
    },
    /// The agent loop hit its per-window iteration cap and soft-reset.
    /// See `design/22-turn-budget.md`.
    AgentTurnBudgetReset {
        iterations_used: u32,
        resets_remaining: u32,
    },
    /// The agent loop hit the cap with no resets left and stopped.
    AgentTurnBudgetExhausted {
        total_iterations: u32,
        resets_used: u32,
    },
}

struct Inner {
    session: SessionId,
    workspace: WorkspacePaths,
    notebook_path: PathBuf,
    writer: Mutex<NotebookWriter>,
    broadcast: broadcast::Sender<Entry>,
    live: broadcast::Sender<LiveEvent>,
    kernel: KernelHandle,
    provider: Option<Arc<dyn Provider>>,
    cell_in_flight: AtomicBool,
    agent_in_flight: AtomicBool,
    agent_cancel: Mutex<Option<Arc<tokio::sync::Notify>>>,
    started_at: Instant,
    next_client_id: AtomicU64,
    gate: Gate,
    prompter: Arc<Prompter>,
    read_cache: Arc<ReadCache>,
    snapshots: Arc<Snapshots>,
    plan_store: Arc<PlanStore>,
    plan_version: AtomicU64,
    backlog_store: Arc<BacklogStore>,
    git: Arc<GitRepo>,
}

impl SessionHandle {
    pub fn new(
        workspace: WorkspacePaths,
        session: SessionId,
        kernel: KernelHandle,
        provider: Option<Arc<dyn Provider>>,
        gate: Gate,
    ) -> Result<Self> {
        let notebook_path = workspace.notebook_file(&session);
        let writer = NotebookWriter::for_session(&workspace, &session)?;
        let (tx, _rx) = broadcast::channel::<Entry>(BROADCAST_CAPACITY);
        let (live_tx, _live_rx) = broadcast::channel::<LiveEvent>(LIVE_CAPACITY);
        let snapshots = Arc::new(Snapshots::for_session(&workspace, &session));
        let plan_path = workspace.plan_file(&session);
        let plan_store = Arc::new(PlanStore::at(plan_path));
        // Replay disk state so subsequent `set` calls advance the version
        // counter correctly across daemon restarts.
        let initial_version = match plan_store.load() {
            Ok((p, _)) if !p.steps.is_empty() || !p.goal.is_empty() => 1,
            _ => 0,
        };
        let backlog_store = Arc::new(BacklogStore::at(workspace.backlog_file()));
        let _ = backlog_store.load();
        let git = Arc::new(GitRepo::new(workspace.root().to_path_buf()));
        Ok(Self {
            inner: Arc::new(Inner {
                session,
                workspace,
                notebook_path,
                writer: Mutex::new(writer),
                broadcast: tx,
                live: live_tx,
                kernel,
                provider,
                cell_in_flight: AtomicBool::new(false),
                agent_in_flight: AtomicBool::new(false),
                agent_cancel: Mutex::new(None),
                started_at: Instant::now(),
                next_client_id: AtomicU64::new(0),
                gate,
                prompter: Arc::new(Prompter::new()),
                read_cache: Arc::new(ReadCache::new()),
                snapshots,
                plan_store,
                plan_version: AtomicU64::new(initial_version),
                backlog_store,
                git,
            }),
        })
    }

    pub fn git(&self) -> &Arc<GitRepo> {
        &self.inner.git
    }

    pub fn workspace(&self) -> &WorkspacePaths {
        &self.inner.workspace
    }

    pub fn read_cache(&self) -> &Arc<ReadCache> {
        &self.inner.read_cache
    }

    pub fn snapshots(&self) -> &Arc<Snapshots> {
        &self.inner.snapshots
    }

    pub fn plan_store(&self) -> &Arc<PlanStore> {
        &self.inner.plan_store
    }

    pub fn backlog_store(&self) -> &Arc<BacklogStore> {
        &self.inner.backlog_store
    }

    /// Bump the plan version counter and return the new value. Used by
    /// `plan(op="create")` to stamp `PlanCreated { version }` entries.
    pub fn next_plan_version(&self) -> u32 {
        let next = self.inner.plan_version.fetch_add(1, Ordering::SeqCst) + 1;
        next as u32
    }

    /// Current plan version (without bumping).
    pub fn plan_version(&self) -> u32 {
        self.inner.plan_version.load(Ordering::SeqCst) as u32
    }

    pub fn gate(&self) -> &Gate {
        &self.inner.gate
    }

    pub fn prompter(&self) -> &Arc<Prompter> {
        &self.inner.prompter
    }

    pub fn autonomy(&self) -> Autonomy {
        self.inner.gate.autonomy()
    }

    /// Update the session autonomy level. Appends a notebook entry and
    /// broadcasts a live event. Returns the new level on change.
    pub async fn set_autonomy(&self, level: Autonomy) -> Result<Autonomy> {
        let from = self.inner.gate.autonomy();
        if from == level {
            return Ok(level);
        }
        self.inner.gate.set_autonomy(level);
        self.append(EntryKind::AutonomyChanged {
            from: from.to_string(),
            to: level.to_string(),
        })
        .await?;
        self.emit_live(LiveEvent::AutonomyChanged {
            level: level.to_string(),
        });
        Ok(level)
    }

    /// Run an async tool action behind the permission gate.
    ///
    /// - If the gate auto-allows, `action` runs.
    /// - If `NeedsPrompt`, a `PermissionRequest` entry is appended and a
    ///   `PermissionPending` live event is broadcast. Once any client
    ///   responds (or the prompter is cancelled), a `PermissionDecision`
    ///   entry records the outcome and `action` runs iff allowed.
    /// - If `Deny`, no prompt; a `PermissionDecision { actor=auto }`
    ///   entry is appended and `action` is not run.
    pub async fn run_with_permission<F, T, Fut>(
        &self,
        req: PermissionRequest,
        action: F,
    ) -> Result<PermissionOutcome<T>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let outcome = self.inner.gate.check(&req);
        match outcome {
            GateOutcome::Allow => Ok(PermissionOutcome::Ran(action().await?)),
            GateOutcome::Deny { reason } => {
                self.append(EntryKind::PermissionDecision {
                    request_id: String::new(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    decision: PermissionDecisionKind::Deny,
                    actor: "auto".into(),
                })
                .await?;
                Ok(PermissionOutcome::Denied { reason })
            }
            GateOutcome::NeedsPrompt => {
                let pending = self.inner.prompter.request(&req);
                let request_id = pending.request_id.clone();
                self.append(EntryKind::PermissionRequest {
                    request_id: request_id.clone(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    rationale: req.rationale.clone(),
                })
                .await?;
                self.emit_live(LiveEvent::PermissionPending {
                    request_id: request_id.clone(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    rationale: req.rationale.clone(),
                });

                let decision = match pending.receiver.await {
                    Ok(d) => d,
                    Err(_) => {
                        // Prompter cancelled (e.g. agent cancel).
                        self.append(EntryKind::PermissionDecision {
                            request_id: request_id.clone(),
                            tool: req.tool.clone(),
                            scope: req.scope.clone(),
                            decision: PermissionDecisionKind::Deny,
                            actor: "auto".into(),
                        })
                        .await?;
                        return Ok(PermissionOutcome::Denied {
                            reason: "approval cancelled".into(),
                        });
                    }
                };
                let kind = match decision {
                    Decision::AllowOnce => PermissionDecisionKind::AllowOnce,
                    Decision::AllowSession => PermissionDecisionKind::AllowSession,
                    Decision::AllowAlways => PermissionDecisionKind::AllowAlways,
                    Decision::Deny => PermissionDecisionKind::Deny,
                };
                // Persist allow rules before recording the decision so
                // reloads see them.
                match decision {
                    Decision::AllowSession => self
                        .inner
                        .gate
                        .store()
                        .allow_session(req.tool.clone(), req.scope.clone()),
                    Decision::AllowAlways => {
                        self.inner
                            .gate
                            .store()
                            .allow_always(req.tool.clone(), req.scope.clone())?;
                    }
                    _ => {}
                }
                self.append(EntryKind::PermissionDecision {
                    request_id: request_id.clone(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    decision: kind,
                    actor: "user".into(),
                })
                .await?;
                self.emit_live(LiveEvent::PermissionResolved {
                    request_id,
                    decision: kind,
                });
                match decision {
                    Decision::Deny => Ok(PermissionOutcome::Denied {
                        reason: "user denied".into(),
                    }),
                    _ => Ok(PermissionOutcome::Ran(action().await?)),
                }
            }
        }
    }

    /// Reserve the agent slot for one run. Returns the cancellation token
    /// the run should respect, or `None` if another run is in flight.
    pub async fn try_acquire_agent(&self) -> Option<Arc<tokio::sync::Notify>> {
        if self.inner.agent_in_flight.swap(true, Ordering::SeqCst) {
            return None;
        }
        let notify = Arc::new(tokio::sync::Notify::new());
        *self.inner.agent_cancel.lock().await = Some(notify.clone());
        Some(notify)
    }

    pub async fn release_agent(&self) {
        self.inner.agent_in_flight.store(false, Ordering::SeqCst);
        *self.inner.agent_cancel.lock().await = None;
    }

    /// Signal cancellation to the active agent run, if any.
    pub async fn cancel_agent(&self) {
        if let Some(n) = self.inner.agent_cancel.lock().await.as_ref() {
            n.notify_waiters();
        }
    }

    pub fn kernel(&self) -> &KernelHandle {
        &self.inner.kernel
    }

    pub fn provider(&self) -> Option<&Arc<dyn Provider>> {
        self.inner.provider.as_ref()
    }

    pub fn subscribe_live(&self) -> broadcast::Receiver<LiveEvent> {
        self.inner.live.subscribe()
    }

    /// Reserve the kernel for one cell. Returns `false` if another cell is
    /// already running.
    pub fn try_acquire_cell(&self) -> bool {
        !self.inner.cell_in_flight.swap(true, Ordering::SeqCst)
    }

    pub fn release_cell(&self) {
        self.inner.cell_in_flight.store(false, Ordering::SeqCst);
    }

    pub fn emit_live(&self, ev: LiveEvent) {
        let _ = self.inner.live.send(ev);
    }

    pub fn session_id(&self) -> &SessionId {
        &self.inner.session
    }

    pub fn notebook_path(&self) -> &Path {
        &self.inner.notebook_path
    }

    pub fn uptime(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    pub fn client_count(&self) -> usize {
        self.inner.broadcast.receiver_count()
    }

    pub fn next_client_id(&self) -> u64 {
        self.inner.next_client_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Append an entry: write to JSONL under the mutex, then broadcast.
    pub async fn append(&self, kind: EntryKind) -> Result<Entry> {
        let entry = Entry::new(kind)?;
        {
            let writer = self.inner.writer.lock().await;
            writer.append(&entry)?;
        }
        // Best-effort: the channel may have no receivers, that's fine.
        let _ = self.inner.broadcast.send(entry.clone());
        Ok(entry)
    }

    /// Read the notebook from disk. Returns an empty vec on error (logged).
    pub fn read_all(&self) -> Vec<Entry> {
        read_all(&self.inner.notebook_path).unwrap_or_else(|e| {
            warn!(error = %e, "read notebook failed; treating as empty");
            Vec::new()
        })
    }

    /// Subscribe to future entries. Existing entries are not replayed; the
    /// caller is expected to read them via `read_all` for replay.
    pub fn subscribe(&self) -> broadcast::Receiver<Entry> {
        self.inner.broadcast.subscribe()
    }

    /// Drive one cell end to end:
    /// 1. Mark in-flight; append `cell_started`.
    /// 2. Subscribe to the kernel; send `Run`.
    /// 3. Forward stdout/stderr as live events and accumulate them.
    /// 4. Capture `return` / `error` envelopes.
    /// 5. On `done`, append a `cell_exec` (or `cell_aborted`) entry.
    ///
    /// Returns the assembled envelope **and** the id of the appended
    /// `cell_exec` entry so callers (e.g. the agent tool dispatcher)
    /// can carry it through `ToolOutcome.entry_id`. Returns `None` if
    /// the kernel died mid-cell (a `cell_aborted` entry is appended).
    pub async fn cell_run(
        &self,
        cell_id: String,
        language: String,
        code: String,
    ) -> Result<Option<CellRunResult>> {
        use crate::fs::notebook::{CellEnvelope, CellStatus, ResultValue};
        use crate::kernel::proto::{CellStatusWire, KernelCommand, KernelEnvelope};
        use tokio::sync::broadcast::error::RecvError;

        // Append the cell_started entry up front. The kernel will also emit
        // its own `Started` envelope, but the notebook truth is the entry.
        self.append(EntryKind::CellStarted {
            cell_id: cell_id.clone(),
            language: language.clone(),
            code: code.clone(),
        })
        .await?;

        let mut sub = self.inner.kernel.subscribe();
        self.inner
            .kernel
            .send(KernelCommand::Run {
                cell_id: cell_id.clone(),
                code: code.clone(),
            })
            .await?;

        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut result: Option<ResultValue> = None;
        let mut introspection: Option<serde_json::Value> = None;
        let mut displays: Vec<crate::fs::notebook::Display> = Vec::new();
        let mut error_text: Option<String> = None;

        loop {
            let ev = match sub.recv().await {
                Ok(ev) => ev,
                Err(RecvError::Lagged(n)) => {
                    warn!(skipped = n, "session lagged on kernel envelopes");
                    continue;
                }
                Err(RecvError::Closed) => {
                    // Kernel died mid-cell.
                    self.append(EntryKind::CellAborted {
                        cell_id: cell_id.clone(),
                        reason: "kernel channel closed".into(),
                    })
                    .await?;
                    return Ok(None);
                }
            };
            // Ignore envelopes for other cells (paranoia; we serialize).
            match &ev {
                KernelEnvelope::Stdout { cell_id: cid, .. }
                | KernelEnvelope::Stderr { cell_id: cid, .. }
                | KernelEnvelope::Started { cell_id: cid, .. }
                | KernelEnvelope::Return { cell_id: cid, .. }
                | KernelEnvelope::Display { cell_id: cid, .. }
                | KernelEnvelope::Error { cell_id: cid, .. }
                | KernelEnvelope::Done { cell_id: cid, .. }
                    if cid != &cell_id =>
                {
                    continue;
                }
                _ => {}
            }
            match ev {
                KernelEnvelope::Stdout { data, .. } => {
                    stdout.push_str(&data);
                    self.emit_live(LiveEvent::CellStdout {
                        cell_id: cell_id.clone(),
                        chunk: data,
                    });
                }
                KernelEnvelope::Stderr { data, .. } => {
                    stderr.push_str(&data);
                    self.emit_live(LiveEvent::CellStderr {
                        cell_id: cell_id.clone(),
                        chunk: data,
                    });
                }
                KernelEnvelope::Return {
                    result: payload,
                    introspection: intro,
                    ..
                } => {
                    result = Some(ResultValue {
                        ty: payload.ty,
                        title: payload.title,
                        preview: payload.preview,
                        preview_truncated: payload.preview_truncated,
                        bytes_estimate: payload.bytes_estimate,
                        handle: None,
                    });
                    introspection = intro;
                }
                KernelEnvelope::Display {
                    mime,
                    data,
                    bytes,
                    width,
                    height,
                    truncated,
                    ..
                } => {
                    displays.push(crate::fs::notebook::Display {
                        mime,
                        data,
                        bytes,
                        width,
                        height,
                        truncated,
                    });
                }
                KernelEnvelope::Error { data, .. } => {
                    error_text = Some(data);
                }
                KernelEnvelope::Done {
                    status,
                    duration_ms,
                    ..
                } => {
                    let status = match status {
                        CellStatusWire::Ok => CellStatus::Ok,
                        CellStatusWire::Error => CellStatus::Error,
                        CellStatusWire::Aborted => CellStatus::Aborted,
                    };
                    let final_stderr = match (error_text, stderr.is_empty()) {
                        (Some(t), true) => t,
                        (Some(t), false) => format!("{stderr}\n{t}"),
                        (None, _) => stderr,
                    };
                    let envelope = CellEnvelope {
                        status,
                        stdout,
                        stderr: final_stderr,
                        duration_ms: Some(duration_ms),
                        result,
                        introspection,
                        displays,
                    };
                    let entry = self
                        .append(EntryKind::CellExec {
                            cell_id,
                            language,
                            code,
                            envelope: Box::new(envelope.clone()),
                        })
                        .await?;
                    return Ok(Some(CellRunResult {
                        envelope,
                        entry_id: entry.id,
                    }));
                }
                _ => {}
            }
        }
    }
}
