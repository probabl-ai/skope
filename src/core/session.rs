//! Shared in-memory state for the running session.
//!
//! `SessionHandle` is the single object the WS loop, ops dispatcher, and
//! kernel driver use to interact with journal state. It owns:
//! - the JSONL writer (behind a mutex)
//! - the broadcast channel that fans appended entries out to subscribers
//! - the broadcast channel for live (non-persisted) cell stdout/stderr
//! - the Python kernel handle (eagerly spawned on session creation)

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{broadcast, Mutex};
use tracing::warn;

use crate::agent::Provider;
use crate::backlog::BacklogStore;
use crate::config::SkopeConfig;
use crate::files::ReadCache;
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::fs::session_log::{
    renders::SessionRenders, AuditEvent, EpochId, Event as SessionEvent, KernelBootstrapId,
    PermissionActor, PermissionDecision, SessionLog, ValidatedRecord,
};
use crate::git::GitRepo;
use crate::kernel::KernelHandle;
use crate::permissions::{Autonomy, Decision, Gate, GateOutcome, PermissionRequest, Prompter};
use crate::plans::PlanStore;
use crate::snapshots::Snapshots;

const BROADCAST_CAPACITY: usize = 1024;
const LIVE_CAPACITY: usize = 1024;

/// Bytes to buffer before flushing a coalesced live stdout/stderr event,
/// and the maximum wall-clock latency between a byte arriving and the
/// chunk reaching subscribers. The kernel can produce hundreds of lines
/// per second (CatBoost-style progress); coalescing keeps the per-client
/// broadcast channel and the browser's render loop from being lapped.
const LIVE_COALESCE_BYTES: usize = 8 * 1024;
const LIVE_COALESCE_WINDOW: Duration = Duration::from_millis(25);

/// Append-only stdout/stderr accumulator with a head + tail cap.
///
/// Keeps the first `cap/2` bytes verbatim (`head`) and the last `cap/2`
/// bytes in a sliding ring (`tail`). Bytes dropped from the middle are
/// counted (`elided_bytes` + `elided_lines`) so `finalize` can splice
/// an explicit marker between the head and tail. The tail is trimmed at
/// the next `\n` so the elision never lands mid-line.
struct BoundedAccumulator {
    cap: usize,
    head: String,
    /// Sliding window of the latest bytes. Once both ends are full, each
    /// push trims from the front by the same number of bytes to maintain
    /// `tail.len() <= cap/2`.
    tail: std::collections::VecDeque<u8>,
    elided_bytes: usize,
    elided_lines: usize,
}

impl BoundedAccumulator {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            head: String::new(),
            tail: std::collections::VecDeque::new(),
            elided_bytes: 0,
            elided_lines: 0,
        }
    }

    fn push(&mut self, data: &str) {
        let half = self.cap / 2;
        // Phase 1: fill the head up to half.
        let head_room = half.saturating_sub(self.head.len());
        let (to_head, rest) = if head_room >= data.len() {
            (data, "")
        } else {
            // Split at a UTF-8 boundary at or before head_room. data is
            // a &str so any char-boundary is safe to split on.
            let mut split = head_room;
            while split > 0 && !data.is_char_boundary(split) {
                split -= 1;
            }
            (&data[..split], &data[split..])
        };
        self.head.push_str(to_head);
        if rest.is_empty() {
            return;
        }
        // Phase 2: append the rest to the tail. Trim oldest bytes if the
        // tail overflows. Count dropped bytes (and lines among them) as
        // elided. Trim only on a `\n` boundary to keep the marker neat.
        let bytes = rest.as_bytes();
        self.tail.extend(bytes.iter().copied());
        let mut trimmed_mid_line = false;
        while self.tail.len() > half {
            let popped = self.tail.pop_front();
            match popped {
                Some(b) => {
                    self.elided_bytes += 1;
                    if b == b'\n' {
                        self.elided_lines += 1;
                        trimmed_mid_line = false;
                    } else {
                        trimmed_mid_line = true;
                    }
                }
                None => break,
            }
        }
        // Align the tail start to the next `\n` so the spliced output
        // never starts mid-line — but only when THIS push's trim left it
        // mid-line. A sticky "ever elided" check here used to shave one
        // line off the tail on every subsequent push.
        if trimmed_mid_line {
            while let Some(&first) = self.tail.front() {
                if first == b'\n' {
                    self.tail.pop_front();
                    self.elided_bytes += 1;
                    self.elided_lines += 1;
                    break;
                }
                self.tail.pop_front();
                self.elided_bytes += 1;
            }
        }
    }

    fn finalize(self) -> String {
        if self.elided_bytes == 0 && self.tail.is_empty() {
            return self.head;
        }
        if self.elided_bytes == 0 {
            // Tail is non-empty but we never overflowed (head didn't fill
            // — possible if cap is tiny). Just concatenate.
            let mut out = self.head;
            out.push_str(&String::from_utf8_lossy(self.tail.as_slices().0));
            out.push_str(&String::from_utf8_lossy(self.tail.as_slices().1));
            return out;
        }
        let mut out = self.head;
        // Ensure the marker sits on its own line.
        if !out.ends_with('\n') {
            out.push('\n');
        }
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "[\u{2026} {bytes} bytes / {lines} lines elided \u{2026}]",
            bytes = self.elided_bytes,
            lines = self.elided_lines,
        );
        // VecDeque<u8> may be in two pieces; concatenate via slices.
        let (a, b) = self.tail.as_slices();
        out.push_str(&String::from_utf8_lossy(a));
        out.push_str(&String::from_utf8_lossy(b));
        out
    }
}

/// Buffers live stdout/stderr chunks until either `LIVE_COALESCE_BYTES`
/// bytes have accumulated or `LIVE_COALESCE_WINDOW` has elapsed since
/// the first byte of the current buffer arrived. The owning
/// `cell_run` loop drives flushing via `tokio::select!`.
struct LiveCoalescer {
    buf: String,
    /// Deadline by which the buffer must be flushed, in monotonic time.
    /// `None` when `buf` is empty.
    flush_at: Option<Instant>,
}

impl LiveCoalescer {
    fn new() -> Self {
        Self {
            buf: String::new(),
            flush_at: None,
        }
    }

    fn push(&mut self, chunk: &str) {
        if self.buf.is_empty() {
            self.flush_at = Some(Instant::now() + LIVE_COALESCE_WINDOW);
        }
        self.buf.push_str(chunk);
    }

    fn should_flush_by_size(&self) -> bool {
        self.buf.len() >= LIVE_COALESCE_BYTES
    }

    fn deadline(&self) -> Option<Instant> {
        self.flush_at
    }

    /// Take the buffered chunk, leaving the coalescer empty. Returns
    /// `None` if nothing was buffered.
    fn take(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        self.flush_at = None;
        Some(std::mem::take(&mut self.buf))
    }
}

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
/// id of the `cell_exec` journal entry the run produced.
pub struct CellRunResult {
    pub envelope: crate::fs::session_log::CellEnvelope,
    pub entry_id: String,
}

/// Result of `SessionHandle::script_run`: the finalized script envelope
/// (capped stdout/stderr, exit code, status) plus the id of the
/// `script_exec` journal entry the run produced. Returned `None` only
/// when the supervisor died before emitting a terminal `Done`.
pub struct ScriptRunResult {
    pub envelope: crate::fs::session_log::ScriptEnvelopeRecord,
    pub entry_id: String,
}

#[derive(Debug, Clone)]
pub enum LiveEvent {
    /// Current context occupancy and rollover policy.
    ContextStatus {
        context: crate::agent::reducer::ContextStatus,
    },
    CellStdout {
        cell_id: String,
        chunk: String,
    },
    CellStderr {
        cell_id: String,
        chunk: String,
    },
    /// Coalesced live stdout from a `script_run`. Not persisted; the
    /// `script_exec` journal entry is the durable record.
    ScriptStdout {
        script_id: String,
        chunk: String,
    },
    ScriptStderr {
        script_id: String,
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
        cache_creation_input_tokens: Option<u32>,
        cache_read_input_tokens: Option<u32>,
        stop_reason: Option<String>,
        error: Option<String>,
    },
    /// A tool is waiting for approval. UIs render an inline card, or — for
    /// plan approvals (`plan` == true) — the plan modal seeded with
    /// `plan_markdown`.
    PermissionPending {
        request_id: String,
        tool: String,
        scope: String,
        rationale: Option<String>,
        plan: bool,
        plan_markdown: Option<String>,
    },
    /// A pending approval has been resolved (so UIs can drop the card).
    PermissionResolved {
        request_id: String,
        decision: PermissionDecision,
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
        /// True when the daemon has nulled out the provider and any
        /// `AgentRun` will fail — either no creds at boot, or a Permanent
        /// validation error. Transient probe failures leave `disabled=false`
        /// because the provider stays alive and stream() works.
        disabled: bool,
        model: String,
        error: Option<String>,
    },
    /// The agent run stopped because the provider's rate or usage limit
    /// won't lift soon. Ephemeral notice for a banner; the agent-sourced
    /// journal `Error` entry is the durable record. Deliberately NOT
    /// cached for late subscribers (unlike `AgentProviderStatus`) — the
    /// journal replay carries the transcript card, and a stale "rate
    /// limited" banner after the reset would be a lie.
    AgentRateLimited {
        message: String,
        /// Unix seconds when the provider says the limit resets.
        resets_at: Option<u64>,
        retry_after_secs: Option<u64>,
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
    session_log_path: PathBuf,
    writer: Mutex<SessionLog>,
    renders: std::sync::Mutex<SessionRenders>,
    records: broadcast::Sender<ValidatedRecord>,
    live: broadcast::Sender<LiveEvent>,
    /// The session's Python kernel. Behind an `RwLock` so `Op::KernelReset`
    /// / session switch can swap in a fresh process without rebuilding the
    /// whole `SessionHandle`. The lock is only ever held long enough to
    /// clone the (Arc-backed) handle or `mem::replace` it — never across an
    /// `.await` — so a `std::sync` lock is correct and cheap. Uses the same
    /// poison-tolerant `unwrap_or_else(|p| p.into_inner())` pattern as the
    /// other std locks on `Inner`.
    kernel: std::sync::RwLock<KernelHandle>,
    /// Wrapped in a mutex so the background startup probe can clear the
    /// provider on a permanent error without rebuilding `SessionHandle`.
    /// Reads happen once per `AgentRun`, so an uncontended `std::Mutex`
    /// is cheaper than dragging in `arc-swap` (which can't hold a
    /// `dyn Trait` directly anyway: `RefCnt` requires `Sized`).
    provider: std::sync::Mutex<Option<Arc<dyn Provider>>>,
    /// Provider model retained for operational context status if validation
    /// later disables the provider.
    context_model: String,
    /// Latest `AgentProviderStatus` we've emitted. Cached because
    /// `tokio::sync::broadcast` does not replay history to subscribers
    /// that connect after the send — the WS driver reads this on every
    /// new connection and forwards it before entering the main loop.
    /// Stored as `Option<LiveEvent>` so the variant fields stay in one
    /// place (no parallel struct to keep in sync with `LiveEvent`).
    last_provider_status: std::sync::Mutex<Option<LiveEvent>>,
    /// Single-slot Python execution lock, shared between `cell_run` and
    /// `script_run`. A running script blocks a cell, and vice versa.
    cell_in_flight: AtomicBool,
    /// Handle to the currently-running script (if any), so
    /// `Op::ScriptCancel` and `SessionHandle::cancel_script` can reach
    /// it. Set inside `script_run` after spawn, cleared on exit.
    current_script: Mutex<Option<crate::scripts::ScriptHandle>>,
    agent_in_flight: AtomicBool,
    agent_cancel: Mutex<Option<Arc<tokio::sync::Notify>>>,
    rollover_pending: AtomicBool,
    handoff_in_progress: AtomicBool,
    /// Serializes cell admission with handoff admission. A successful handoff
    /// admission means no cell can acquire the execution slot afterward.
    handoff_gate: std::sync::Mutex<()>,
    latest_context_usage: AtomicU64,
    started_at: Instant,
    next_client_id: AtomicU64,
    gate: Gate,
    prompter: Arc<Prompter>,
    /// request_id -> current editable `plan.md` markdown for an in-flight
    /// plan approval. Seeded when `PermissionPending { plan: true }` is
    /// emitted, mutated by `Op::EditPlan`, cleared on resolve.
    pending_plan_md: std::sync::Mutex<std::collections::HashMap<String, String>>,
    read_cache: Arc<ReadCache>,
    snapshots: Arc<Snapshots>,
    plan_store: Arc<PlanStore>,
    plan_version: AtomicU64,
    backlog_store: Arc<BacklogStore>,
    git: Arc<GitRepo>,
    cfg: Arc<SkopeConfig>,
    /// Resolved system prompt for this session. Either the embedded
    /// `include_str!("agent/system.md")` fallback or the contents of
    /// `cfg.system_prompt_path` if set. Read once at session start so
    /// the per-turn loop doesn't re-stat the file.
    system_prompt: Arc<str>,
}

impl SessionHandle {
    pub fn new(
        workspace: WorkspacePaths,
        session: SessionId,
        kernel: KernelHandle,
        provider: Option<Arc<dyn Provider>>,
        gate: Gate,
        cfg: Arc<SkopeConfig>,
    ) -> Result<Self> {
        let session_log_path = workspace.session_log_file(&session);
        let mut writer = if session_log_path.exists() {
            SessionLog::open(&session_log_path, session).context("open session log")?
        } else {
            SessionLog::create(&session_log_path, session).context("create session log")?
        };
        if writer
            .replay()
            .context("replay typed session log")?
            .is_empty()
        {
            let epoch_id = EpochId::new();
            let bootstrap_id = KernelBootstrapId::new();
            writer.append(SessionEvent::ContextEpochStarted {
                epoch_id,
                previous_epoch_id: None,
            })?;
            writer.append(SessionEvent::KernelBootstrapStarted {
                bootstrap_id,
                epoch_id,
                clean: true,
            })?;
            writer.append(SessionEvent::KernelBootstrapReady { bootstrap_id })?;
        }
        let context_model = provider
            .as_ref()
            .map(|provider| provider.model().to_string())
            .unwrap_or_else(|| "unknown".into());
        // A completed rollover is terminal for its predecessor. Older
        // journals lack `estimated`, so retain compatibility while scanning.
        let records = writer.replay().context("replay typed session log")?;
        let pending_usage = records
            .iter()
            .fold(None, |pending, record| match record.event() {
                SessionEvent::Audit { event, .. } => match event {
                    AuditEvent::RolloverPending {
                        observed_tokens,
                        effective_limit,
                        estimated,
                    } => Some((*observed_tokens, *effective_limit, *estimated)),
                    AuditEvent::ContextReduced {
                        mode: crate::fs::session_log::ContextReductionMode::Rollover,
                        ..
                    } => None,
                    _ => pending,
                },
                _ => pending,
            });
        let mut cells = HashSet::new();
        let mut scripts = HashSet::new();
        for record in records {
            let SessionEvent::Audit { event, .. } = record.event() else {
                continue;
            };
            match event {
                AuditEvent::CellStarted { cell_id, .. } => {
                    cells.insert(cell_id.clone());
                }
                AuditEvent::CellExec { cell_id, .. } | AuditEvent::CellAborted { cell_id, .. } => {
                    cells.remove(cell_id);
                }
                AuditEvent::ScriptStarted { script_id, .. } => {
                    scripts.insert(script_id.clone());
                }
                AuditEvent::ScriptExec { script_id, .. }
                | AuditEvent::ScriptAborted { script_id, .. } => {
                    scripts.remove(script_id);
                }
                _ => {}
            }
        }
        for cell_id in cells {
            writer.append(SessionEvent::Audit {
                execution_id: None,
                event: AuditEvent::CellAborted {
                    cell_id,
                    reason: "daemon restarted before cell completion".into(),
                },
            })?;
        }
        for script_id in scripts {
            writer.append(SessionEvent::Audit {
                execution_id: None,
                event: AuditEvent::ScriptAborted {
                    script_id,
                    reason: "daemon restarted before script completion".into(),
                },
            })?;
        }
        let mut renders = SessionRenders::default();
        for record in writer.replay().context("replay typed session log")? {
            renders.on_record(&record);
        }
        let (record_tx, _record_rx) = broadcast::channel::<ValidatedRecord>(BROADCAST_CAPACITY);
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
        let system_prompt = resolve_system_prompt(&cfg);
        Ok(Self {
            inner: Arc::new(Inner {
                session,
                workspace,
                session_log_path,
                writer: Mutex::new(writer),
                renders: std::sync::Mutex::new(renders),
                records: record_tx,
                live: live_tx,
                kernel: std::sync::RwLock::new(kernel),
                provider: std::sync::Mutex::new(provider),
                context_model,
                last_provider_status: std::sync::Mutex::new(None),
                cell_in_flight: AtomicBool::new(false),
                current_script: Mutex::new(None),
                agent_in_flight: AtomicBool::new(false),
                agent_cancel: Mutex::new(None),
                rollover_pending: AtomicBool::new(pending_usage.is_some()),
                handoff_in_progress: AtomicBool::new(false),
                handoff_gate: std::sync::Mutex::new(()),
                latest_context_usage: AtomicU64::new(pending_usage.map_or(
                    0,
                    |(observed, limit, estimated)| {
                        ((estimated as u64) << 63) | ((observed as u64) << 32) | limit as u64
                    },
                )),
                started_at: Instant::now(),
                next_client_id: AtomicU64::new(0),
                gate,
                prompter: Arc::new(Prompter::new()),
                pending_plan_md: std::sync::Mutex::new(std::collections::HashMap::new()),
                read_cache: Arc::new(ReadCache::new()),
                snapshots,
                plan_store,
                plan_version: AtomicU64::new(initial_version),
                backlog_store,
                git,
                cfg,
                system_prompt,
            }),
        })
    }

    pub fn config(&self) -> &Arc<SkopeConfig> {
        &self.inner.cfg
    }

    pub fn system_prompt(&self) -> &str {
        &self.inner.system_prompt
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

    /// Apply a user edit to the in-flight plan approval `request_id`.
    /// Writes the markdown to `plan.md`, broadcasts `PlanUpdated`, and
    /// updates the stored editable markdown — **without** resolving the
    /// approval (edit is non-terminal; the user still Approves / Denies).
    /// Returns `false` if there is no pending plan approval for that id.
    pub fn edit_pending_plan(&self, request_id: &str, markdown: &str) -> bool {
        {
            let mut map = self
                .inner
                .pending_plan_md
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !map.contains_key(request_id) {
                return false;
            }
            map.insert(request_id.to_string(), markdown.to_string());
        }
        match self.inner.plan_store.save_markdown(markdown) {
            Ok((plan, warnings)) => {
                self.emit_live(LiveEvent::PlanUpdated { plan, warnings });
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "plan edit save failed");
                false
            }
        }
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

    /// Update the session autonomy level. Appends a journal entry and
    /// broadcasts a live event. Returns the new level on change.
    pub async fn set_autonomy(&self, level: Autonomy) -> Result<Autonomy> {
        let from = self.inner.gate.autonomy();
        if from == level {
            return Ok(level);
        }
        self.inner.gate.set_autonomy(level);
        self.append(AuditEvent::AutonomyChanged {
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
                self.append(AuditEvent::PermissionDecided {
                    request_id: String::new(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    decision: PermissionDecision::Deny,
                    actor: PermissionActor::Auto,
                })
                .await?;
                Ok(PermissionOutcome::Denied { reason })
            }
            GateOutcome::NeedsPrompt => {
                let pending = self.inner.prompter.request(&req);
                let request_id = pending.request_id.clone();
                self.append(AuditEvent::PermissionRequested {
                    request_id: request_id.clone(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    rationale: req.rationale.clone(),
                })
                .await?;
                if req.plan_approval {
                    if let Some(md) = req.plan_markdown.clone() {
                        self.inner
                            .pending_plan_md
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(request_id.clone(), md);
                    }
                }
                self.emit_live(LiveEvent::PermissionPending {
                    request_id: request_id.clone(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    rationale: req.rationale.clone(),
                    plan: req.plan_approval,
                    plan_markdown: req.plan_markdown.clone(),
                });

                let decision = match pending.receiver.await {
                    Ok(d) => d,
                    Err(_) => {
                        // Prompter cancelled (e.g. agent cancel).
                        self.inner
                            .pending_plan_md
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&request_id);
                        self.append(AuditEvent::PermissionDecided {
                            request_id: request_id.clone(),
                            tool: req.tool.clone(),
                            scope: req.scope.clone(),
                            decision: PermissionDecision::Deny,
                            actor: PermissionActor::Auto,
                        })
                        .await?;
                        // Mirror the resolved path: without this, every
                        // connected UI keeps showing the stale approval
                        // card after the prompt is cancelled.
                        self.emit_live(LiveEvent::PermissionResolved {
                            request_id,
                            decision: PermissionDecision::Deny,
                        });
                        return Ok(PermissionOutcome::Denied {
                            reason: "approval cancelled".into(),
                        });
                    }
                };
                let kind = match decision {
                    Decision::AllowOnce => PermissionDecision::AllowOnce,
                    Decision::AllowSession => PermissionDecision::AllowSession,
                    Decision::AllowAlways => PermissionDecision::AllowAlways,
                    Decision::Deny => PermissionDecision::Deny,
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
                self.append(AuditEvent::PermissionDecided {
                    request_id: request_id.clone(),
                    tool: req.tool.clone(),
                    scope: req.scope.clone(),
                    decision: kind,
                    actor: PermissionActor::User,
                })
                .await?;
                self.inner
                    .pending_plan_md
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&request_id);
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
    ///
    /// The cancel token is installed under the `agent_cancel` lock *before*
    /// the slot is observable as taken, so a racing `cancel_agent` (which
    /// takes the same lock) can never run in the window between reserving
    /// the slot and installing the token.
    pub async fn try_acquire_agent(&self) -> Option<Arc<tokio::sync::Notify>> {
        let mut guard = self.inner.agent_cancel.lock().await;
        if self.inner.agent_in_flight.swap(true, Ordering::SeqCst) {
            return None;
        }
        let notify = Arc::new(tokio::sync::Notify::new());
        *guard = Some(notify.clone());
        Some(notify)
    }

    pub async fn release_agent(&self) {
        let mut guard = self.inner.agent_cancel.lock().await;
        self.inner.agent_in_flight.store(false, Ordering::SeqCst);
        *guard = None;
    }

    /// Install a reserved cancellation token after a rollover promotion.
    pub async fn adopt_agent(&self, cancel: Arc<tokio::sync::Notify>) {
        let mut guard = self.inner.agent_cancel.lock().await;
        self.inner.agent_in_flight.store(true, Ordering::SeqCst);
        *guard = Some(cancel);
    }

    pub fn rollover_pending(&self) -> bool {
        self.inner.rollover_pending.load(Ordering::SeqCst)
    }

    /// Whether a rollover has frozen this source session's mutation boundary.
    pub fn handoff_in_progress(&self) -> bool {
        self.inner.handoff_in_progress.load(Ordering::SeqCst)
    }

    /// Freeze mutations only when no cell owns the execution slot.
    pub fn try_begin_handoff(&self) -> bool {
        let _guard = self
            .inner
            .handoff_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.handoff_in_progress() || self.inner.cell_in_flight.load(Ordering::SeqCst) {
            return false;
        }
        self.inner.handoff_in_progress.store(true, Ordering::SeqCst);
        true
    }

    pub fn end_handoff(&self) {
        self.inner
            .handoff_in_progress
            .store(false, Ordering::SeqCst);
    }

    pub fn mark_rollover_pending(&self, usage: crate::agent::reducer::ContextUsage) {
        self.inner.rollover_pending.store(true, Ordering::SeqCst);
        self.record_context_usage(usage);
    }

    pub fn record_context_usage(&self, usage: crate::agent::reducer::ContextUsage) {
        self.inner.latest_context_usage.store(
            ((usage.estimated as u64) << 63)
                | ((usage.observed_tokens as u64) << 32)
                | usage.effective_limit as u64,
            Ordering::SeqCst,
        );
        self.emit_live(LiveEvent::ContextStatus {
            context: self.context_status(),
        });
    }

    pub fn context_usage(&self) -> Option<crate::agent::reducer::ContextUsage> {
        let raw = self.inner.latest_context_usage.load(Ordering::SeqCst);
        (raw != 0).then_some(crate::agent::reducer::ContextUsage {
            observed_tokens: ((raw & !(1 << 63)) >> 32) as u32,
            effective_limit: raw as u32,
            estimated: raw & (1 << 63) != 0,
        })
    }

    /// Current context occupancy, based only on the latest normal request.
    pub fn context_status(&self) -> crate::agent::reducer::ContextStatus {
        crate::agent::reducer::ContextStatus::new(
            &self.inner.context_model,
            self.context_usage(),
            self.rollover_pending(),
        )
    }

    /// Signal cancellation to the active agent run, if any.
    pub async fn cancel_agent(&self) {
        if let Some(n) = self.inner.agent_cancel.lock().await.as_ref() {
            // `notify_one` retains a permit if promotion has not started the
            // successor yet. `notify_waiters` loses that cancellation gap.
            n.notify_one();
        }
    }

    /// Clone of the session's current kernel handle. Returns a clone (not a
    /// borrow) because the kernel lives behind an `RwLock` to support
    /// in-place reset/switch; `KernelHandle` is `Arc`-backed so the clone is
    /// cheap. Callers that span a reset deliberately keep talking to the
    /// generation they captured (see `cell_run`).
    pub fn kernel(&self) -> KernelHandle {
        self.inner
            .kernel
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Swap in a fresh kernel, returning the old handle so the caller can
    /// shut it down. Used by `Daemon::kernel_reset` / `session_switch`.
    pub fn replace_kernel(&self, new: KernelHandle) -> KernelHandle {
        let mut guard = self.inner.kernel.write().unwrap_or_else(|p| p.into_inner());
        std::mem::replace(&mut *guard, new)
    }

    /// True while a cell or script holds the single Python execution slot.
    pub fn cell_busy(&self) -> bool {
        self.inner.cell_in_flight.load(Ordering::SeqCst)
    }

    /// True while an agent run is in flight.
    pub fn agent_busy(&self) -> bool {
        self.inner.agent_in_flight.load(Ordering::SeqCst)
    }

    pub fn provider(&self) -> Option<Arc<dyn Provider>> {
        self.inner.provider.lock().ok()?.clone()
    }

    /// Drop the provider — used when startup validation reports a
    /// permanent error (e.g. invalid API key). Subsequent `AgentRun`
    /// ops will see `None` and return a configured-but-disabled error.
    pub fn disable_provider(&self) {
        if let Ok(mut g) = self.inner.provider.lock() {
            *g = None;
        }
    }

    pub fn subscribe_live(&self) -> broadcast::Receiver<LiveEvent> {
        self.inner.live.subscribe()
    }

    /// Most recently emitted `AgentProviderStatus`, if any. The WS driver
    /// calls this on every new connection and forwards the event before
    /// entering the recv loop, so late subscribers see the current agent
    /// state instead of having to wait for the next `AgentRun`.
    pub fn current_provider_status(&self) -> Option<LiveEvent> {
        self.inner
            .last_provider_status
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    /// Reserve the kernel for one cell. Returns `false` if another cell is
    /// already running.
    pub fn try_acquire_cell(&self) -> bool {
        let _guard = self
            .inner
            .handoff_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.handoff_in_progress() || self.inner.cell_in_flight.swap(true, Ordering::SeqCst) {
            return false;
        }
        true
    }

    pub fn release_cell(&self) {
        self.inner.cell_in_flight.store(false, Ordering::SeqCst);
    }

    pub fn emit_live(&self, ev: LiveEvent) {
        if matches!(ev, LiveEvent::AgentProviderStatus { .. }) {
            if let Ok(mut g) = self.inner.last_provider_status.lock() {
                *g = Some(ev.clone());
            }
        }
        let _ = self.inner.live.send(ev);
    }

    pub fn session_id(&self) -> &SessionId {
        &self.inner.session
    }

    pub fn journal_path(&self) -> &Path {
        &self.inner.session_log_path
    }

    pub fn uptime(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    pub fn client_count(&self) -> usize {
        self.inner.records.receiver_count()
    }

    pub fn next_client_id(&self) -> u64 {
        self.inner.next_client_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Append one typed event, fold it after sync, then broadcast it.
    pub async fn append_event(&self, event: SessionEvent) -> Result<ValidatedRecord> {
        let mut writer = self.inner.writer.lock().await;
        let record = writer.append(event)?;
        self.inner
            .renders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .on_record(&record);
        let _ = self.inner.records.send(record.clone());
        Ok(record)
    }

    /// Replay validated V1 records without projecting them into legacy entries.
    pub fn replay_records(&self) -> Result<Vec<ValidatedRecord>> {
        let log = SessionLog::open(&self.inner.session_log_path, *self.session_id())?;
        log.replay()
    }

    /// Current durable context epoch.
    pub fn active_epoch(&self) -> Option<EpochId> {
        self.inner
            .renders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .context()
            .active_epoch()
    }

    /// Subscribe to validated V1 records appended after subscription.
    pub fn subscribe_records(&self) -> broadcast::Receiver<ValidatedRecord> {
        self.inner.records.subscribe()
    }

    /// Append one typed audit event.
    pub async fn append(&self, kind: AuditEvent) -> Result<ValidatedRecord> {
        self.append_event(SessionEvent::Audit {
            execution_id: None,
            event: kind,
        })
        .await
    }

    /// Append only when the durable journal tail still matches `expected`.
    /// Holding the writer lock across the check and append closes the gap for
    /// dispatches that passed their pre-freeze check before handoff admission.
    pub async fn append_if_tail(
        &self,
        expected: &str,
        kind: AuditEvent,
    ) -> Result<Option<ValidatedRecord>> {
        let mut writer = self.inner.writer.lock().await;
        let matches = writer
            .replay()?
            .last()
            .map(|record| record.id().to_string())
            .as_deref()
            == (!expected.is_empty()).then_some(expected);
        if !matches {
            return Ok(None);
        }
        let record = writer.append(SessionEvent::Audit {
            execution_id: None,
            event: kind,
        })?;
        self.inner
            .renders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .on_record(&record);
        drop(writer);
        let _ = self.inner.records.send(record.clone());
        Ok(Some(record))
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
        use crate::fs::session_log::{CellEnvelope, CellStatus, ResultValue};
        use crate::kernel::proto::{CellStatusWire, KernelCommand, KernelEnvelope};
        use tokio::sync::broadcast::error::RecvError;

        // Append the cell_started entry up front. The kernel will also emit
        // its own `Started` envelope, but the journal truth is the entry.
        self.append(AuditEvent::CellStarted {
            cell_id: cell_id.clone(),
            language: language.clone(),
            code: code.clone(),
        })
        .await?;

        // Capture the kernel generation for the whole cell. A reset/switch
        // mid-cell swaps `inner.kernel`, but this run keeps talking to the
        // process it started on — which then emits `Exited` (below) so we
        // finalize promptly rather than waiting out the timeout.
        let kernel = self.kernel();
        let mut sub = kernel.subscribe();
        kernel
            .send(KernelCommand::Run {
                cell_id: cell_id.clone(),
                code: code.clone(),
            })
            .await?;

        let stdout_cap = self.inner.cfg.agent.stdout_cap_bytes();
        let cell_timeout = Duration::from_secs(self.inner.cfg.agent.cell_timeout_s());
        let mut stdout_acc = BoundedAccumulator::new(stdout_cap);
        let mut stderr_acc = BoundedAccumulator::new(stdout_cap);
        let mut stdout_live = LiveCoalescer::new();
        let mut stderr_live = LiveCoalescer::new();
        let mut result: Option<ResultValue> = None;
        let mut introspection: Option<serde_json::Value> = None;
        let mut displays: Vec<crate::fs::session_log::Display> = Vec::new();
        let mut error_text: Option<String> = None;
        let cell_deadline = Instant::now() + cell_timeout;

        loop {
            // Pick the soonest pending live-flush deadline across both
            // streams, so we wake up to flush before the broadcast
            // channel can lag. Defaults to the cell-run timeout so a
            // wedged kernel can't pin the in-flight slot forever.
            let live_deadline = match (stdout_live.deadline(), stderr_live.deadline()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let next_deadline = match live_deadline {
                Some(d) => d.min(cell_deadline),
                None => cell_deadline,
            };
            let recv = sub.recv();
            tokio::pin!(recv);
            let ev = tokio::select! {
                biased;
                res = &mut recv => res,
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    if Instant::now() >= cell_deadline {
                        // Hard timeout. Tell the kernel to abandon the
                        // cell, flush any pending live bytes, append
                        // CellAborted, and free the slot. The kernel
                        // may or may not honor Cancel cleanly; that's
                        // a kernel concern, not ours.
                        warn!(cell_id = %cell_id, "cell_run timed out");
                        let _ = kernel
                            .send(KernelCommand::Cancel {
                                cell_id: cell_id.clone(),
                            })
                            .await;
                        if let Some(chunk) = stdout_live.take() {
                            self.emit_live(LiveEvent::CellStdout {
                                cell_id: cell_id.clone(),
                                chunk,
                            });
                        }
                        if let Some(chunk) = stderr_live.take() {
                            self.emit_live(LiveEvent::CellStderr {
                                cell_id: cell_id.clone(),
                                chunk,
                            });
                        }
                        self.append(AuditEvent::CellAborted {
                            cell_id: cell_id.clone(),
                            reason: format!(
                                "timeout after {}s",
                                cell_timeout.as_secs()
                            ),
                        })
                        .await?;
                        return Ok(None);
                    }
                    // Live-flush wake; loop to re-evaluate.
                    if let Some(chunk) = stdout_live.take() {
                        self.emit_live(LiveEvent::CellStdout {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    if let Some(chunk) = stderr_live.take() {
                        self.emit_live(LiveEvent::CellStderr {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    continue;
                }
            };
            let ev = match ev {
                Ok(ev) => ev,
                Err(RecvError::Lagged(n)) => {
                    warn!(skipped = n, "session lagged on kernel envelopes");
                    continue;
                }
                Err(RecvError::Closed) => {
                    // Kernel died mid-cell. Flush any pending live
                    // chunks so the UI shows the last bytes before the
                    // cell_aborted entry lands.
                    if let Some(chunk) = stdout_live.take() {
                        self.emit_live(LiveEvent::CellStdout {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    if let Some(chunk) = stderr_live.take() {
                        self.emit_live(LiveEvent::CellStderr {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    self.append(AuditEvent::CellAborted {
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
                    stdout_acc.push(&data);
                    stdout_live.push(&data);
                    if stdout_live.should_flush_by_size() {
                        if let Some(chunk) = stdout_live.take() {
                            self.emit_live(LiveEvent::CellStdout {
                                cell_id: cell_id.clone(),
                                chunk,
                            });
                        }
                    }
                }
                KernelEnvelope::Stderr { data, .. } => {
                    stderr_acc.push(&data);
                    stderr_live.push(&data);
                    if stderr_live.should_flush_by_size() {
                        if let Some(chunk) = stderr_live.take() {
                            self.emit_live(LiveEvent::CellStderr {
                                cell_id: cell_id.clone(),
                                chunk,
                            });
                        }
                    }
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
                    displays.push(crate::fs::session_log::Display {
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
                KernelEnvelope::Exited => {
                    // The kernel process is gone (reset/switch/crash). Same
                    // finalization as the `Closed` arm: flush live bytes and
                    // record an abort so the in-flight slot is freed at once
                    // instead of waiting out the cell timeout.
                    if let Some(chunk) = stdout_live.take() {
                        self.emit_live(LiveEvent::CellStdout {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    if let Some(chunk) = stderr_live.take() {
                        self.emit_live(LiveEvent::CellStderr {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    self.append(AuditEvent::CellAborted {
                        cell_id: cell_id.clone(),
                        reason: "kernel exited".into(),
                    })
                    .await?;
                    return Ok(None);
                }
                KernelEnvelope::Done {
                    status,
                    duration_ms,
                    ..
                } => {
                    // Flush any remaining live chunks BEFORE the
                    // journal_entry event so subscribers see the last
                    // bytes streamed before the finalized cell card.
                    if let Some(chunk) = stdout_live.take() {
                        self.emit_live(LiveEvent::CellStdout {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    if let Some(chunk) = stderr_live.take() {
                        self.emit_live(LiveEvent::CellStderr {
                            cell_id: cell_id.clone(),
                            chunk,
                        });
                    }
                    let status = match status {
                        CellStatusWire::Ok => CellStatus::Ok,
                        CellStatusWire::Error => CellStatus::Error,
                        CellStatusWire::Aborted => CellStatus::Aborted,
                    };
                    let stdout = stdout_acc.finalize();
                    let stderr = stderr_acc.finalize();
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
                        .append(AuditEvent::CellExec {
                            cell_id,
                            language,
                            code,
                            envelope: Box::new(envelope.clone()),
                        })
                        .await?;
                    return Ok(Some(CellRunResult {
                        envelope,
                        entry_id: entry.id().to_string(),
                    }));
                }
                _ => {}
            }
        }
    }

    /// Find and interrupt the currently-running script, if any.
    /// Targets the child's process group (SIGINT → SIGTERM → SIGKILL).
    pub async fn cancel_script(&self) {
        let handle = { self.inner.current_script.lock().await.clone() };
        if let Some(h) = handle {
            if let Err(e) = h.shutdown().await {
                warn!(error = %e, "script shutdown failed");
            }
        }
    }

    /// Run a standalone Python script end to end. Mirrors `cell_run`:
    /// 1. Append `script_started`.
    /// 2. Spawn the subprocess via `ScriptHandle::spawn` (which boots
    ///    the broadcast).
    /// 3. Pipe stdout/stderr through `BoundedAccumulator` (32 KiB cap)
    ///    and `LiveCoalescer` (8 KiB / 25 ms), emitting
    ///    `LiveEvent::Script{Stdout,Stderr}` events.
    /// 4. Enforce wall-clock `timeout`; on expiry, escalate
    ///    `SIGINT → SIGTERM → SIGKILL` and finalize as `TimedOut`.
    /// 5. Honour `cancel_agent`: same cancellation path; finalize as
    ///    `Aborted`.
    /// 6. On the script's `Done` envelope, finalize, append
    ///    `script_exec`, return.
    ///
    /// Returns `None` only when the supervisor died before emitting a
    /// terminal envelope; in that case a `script_aborted` entry is
    /// appended.
    pub async fn script_run(
        &self,
        path: std::path::PathBuf,
        path_relative: String,
        args: Vec<String>,
        timeout: Duration,
    ) -> Result<Option<ScriptRunResult>> {
        use crate::fs::session_log::{ScriptEnvelopeRecord, ScriptStatus};
        use crate::scripts::{ScriptHandle, ScriptStatusWire};
        use tokio::sync::broadcast::error::RecvError;

        // Resolve the interpreter the same way the kernel was started.
        // We re-discover here rather than caching on the handle because
        // `find_python` is cheap and lets a `script_run` succeed even if
        // the user reorders their PATH mid-session.
        let python = crate::kernel::process::find_python()
            .map_err(|e| anyhow::anyhow!("find python: {e}"))?;
        let workspace_root = self.inner.workspace.root().to_path_buf();

        let (handle, mut sub) =
            ScriptHandle::spawn(&python, &workspace_root, path.clone(), args.clone()).await?;
        let script_id = handle.script_id().to_string();

        self.append(AuditEvent::ScriptStarted {
            script_id: script_id.clone(),
            path: path_relative.clone(),
            args: args.clone(),
        })
        .await?;

        {
            let mut slot = self.inner.current_script.lock().await;
            *slot = Some(handle.clone());
        }
        // Cancel signal: piggyback on the agent's cancel notify so that
        // an `agent_cancel` op also stops in-flight scripts (matches the
        // existing cell semantics).
        let cancel_notify = self.inner.agent_cancel.lock().await.clone();

        let stdout_cap = self.inner.cfg.agent.stdout_cap_bytes();
        let mut stdout_acc = BoundedAccumulator::new(stdout_cap);
        let mut stderr_acc = BoundedAccumulator::new(stdout_cap);
        let mut stdout_live = LiveCoalescer::new();
        let mut stderr_live = LiveCoalescer::new();

        let start = Instant::now();
        let timeout_at = start + timeout;
        let mut timed_out = false;
        let mut aborted = false;

        let outcome: (ScriptStatusWire, Option<i32>, u64) = loop {
            let next_deadline = match (stdout_live.deadline(), stderr_live.deadline()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };

            let recv = sub.recv();
            tokio::pin!(recv);

            // Convert the optional flush-deadline into a future we can
            // race against alongside the wall-clock timeout and the
            // cancel notify.
            let flush_fut = async {
                if let Some(d) = next_deadline {
                    tokio::time::sleep_until(d.into()).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            // One-shot arms: after the timeout (or cancel) has fired
            // once and shutdown escalation has run, go pending instead
            // of re-firing on every loop iteration. The `Done` envelope
            // from the wait driver — or `Closed` once the drivers exit —
            // terminates the loop.
            let timeout_fut = async {
                if timed_out {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep_until(timeout_at.into()).await;
            };
            let cancel_fut = async {
                match &cancel_notify {
                    Some(n) if !aborted => n.notified().await,
                    _ => std::future::pending::<()>().await,
                }
            };

            let event = tokio::select! {
                biased;
                res = &mut recv => res,
                _ = flush_fut => {
                    self.flush_script_live(&script_id, &mut stdout_live, &mut stderr_live);
                    continue;
                }
                _ = timeout_fut => {
                    timed_out = true;
                    if let Err(e) = handle.shutdown().await {
                        warn!(error = %e, "script shutdown on timeout failed");
                    }
                    continue;
                }
                _ = cancel_fut => {
                    aborted = true;
                    if let Err(e) = handle.shutdown().await {
                        warn!(error = %e, "script shutdown on cancel failed");
                    }
                    continue;
                }
            };

            match event {
                Ok(ev) => {
                    if let Some(terminal) = self.handle_script_envelope(
                        ev,
                        &script_id,
                        &mut stdout_acc,
                        &mut stderr_acc,
                        &mut stdout_live,
                        &mut stderr_live,
                    ) {
                        break terminal;
                    }
                }
                Err(RecvError::Lagged(n)) => {
                    warn!(skipped = n, "session lagged on script envelopes");
                    continue;
                }
                Err(RecvError::Closed) => {
                    // Supervisor died before emitting Done. Clear the
                    // cancel slot before the fallible append so an
                    // append error can't leave a stale handle for
                    // cancel_script to signal at a dead pid.
                    {
                        let mut slot = self.inner.current_script.lock().await;
                        *slot = None;
                    }
                    // Flush pending live chunks and record an abort.
                    self.flush_script_live(&script_id, &mut stdout_live, &mut stderr_live);
                    self.append(AuditEvent::ScriptAborted {
                        script_id: script_id.clone(),
                        reason: "supervisor channel closed".into(),
                    })
                    .await?;
                    return Ok(None);
                }
            }
        };

        // Terminal envelope received: the script can no longer be
        // cancelled. Clear the slot before the fallible work below so
        // an error path can't leave a stale handle behind.
        {
            let mut slot = self.inner.current_script.lock().await;
            *slot = None;
        }

        // Drain remaining coalescer buffers post-Done so the UI sees the
        // last bytes before the finalized script_exec card.
        self.flush_script_live(&script_id, &mut stdout_live, &mut stderr_live);
        // And wait for the readers to finish so no late stderr is lost.
        handle.join().await;
        // Re-drain in case the join produced more events after Done
        // (rare but possible; the readers and the wait driver are
        // independent).
        while let Ok(ev) = sub.try_recv() {
            let _ = self.handle_script_envelope(
                ev,
                &script_id,
                &mut stdout_acc,
                &mut stderr_acc,
                &mut stdout_live,
                &mut stderr_live,
            );
        }
        self.flush_script_live(&script_id, &mut stdout_live, &mut stderr_live);

        let (status_wire, exit_code, duration_ms) = outcome;
        let status = if timed_out {
            ScriptStatus::TimedOut
        } else if aborted {
            ScriptStatus::Aborted
        } else {
            match status_wire {
                ScriptStatusWire::Ok => ScriptStatus::Ok,
                ScriptStatusWire::Error => ScriptStatus::Error,
                ScriptStatusWire::TimedOut => ScriptStatus::TimedOut,
                ScriptStatusWire::Aborted => ScriptStatus::Aborted,
            }
        };
        let stdout = stdout_acc.finalize();
        let stderr = stderr_acc.finalize();
        let envelope = ScriptEnvelopeRecord {
            status,
            exit_code,
            stdout,
            stderr,
            duration_ms,
        };

        let entry = self
            .append(AuditEvent::ScriptExec {
                script_id: script_id.clone(),
                path: path_relative,
                args,
                envelope: Box::new(envelope.clone()),
            })
            .await?;
        Ok(Some(ScriptRunResult {
            envelope,
            entry_id: entry.id().to_string(),
        }))
    }

    /// Helper: dispatch one envelope from the script supervisor.
    /// Returns `Some((status, exit_code, duration_ms))` when the envelope
    /// terminates the run (i.e. `Done`); `None` otherwise.
    fn handle_script_envelope(
        &self,
        ev: crate::scripts::ScriptEnvelope,
        script_id: &str,
        stdout_acc: &mut BoundedAccumulator,
        stderr_acc: &mut BoundedAccumulator,
        stdout_live: &mut LiveCoalescer,
        stderr_live: &mut LiveCoalescer,
    ) -> Option<(crate::scripts::ScriptStatusWire, Option<i32>, u64)> {
        use crate::scripts::ScriptEnvelope;
        match ev {
            ScriptEnvelope::Started { .. } => None,
            ScriptEnvelope::Stdout { data, .. } => {
                stdout_acc.push(&data);
                stdout_live.push(&data);
                if stdout_live.should_flush_by_size() {
                    if let Some(chunk) = stdout_live.take() {
                        self.emit_live(LiveEvent::ScriptStdout {
                            script_id: script_id.to_string(),
                            chunk,
                        });
                    }
                }
                None
            }
            ScriptEnvelope::Stderr { data, .. } => {
                stderr_acc.push(&data);
                stderr_live.push(&data);
                if stderr_live.should_flush_by_size() {
                    if let Some(chunk) = stderr_live.take() {
                        self.emit_live(LiveEvent::ScriptStderr {
                            script_id: script_id.to_string(),
                            chunk,
                        });
                    }
                }
                None
            }
            ScriptEnvelope::Done {
                status,
                exit_code,
                duration_ms,
                ..
            } => Some((status, exit_code, duration_ms)),
        }
    }

    fn flush_script_live(
        &self,
        script_id: &str,
        stdout_live: &mut LiveCoalescer,
        stderr_live: &mut LiveCoalescer,
    ) {
        if let Some(chunk) = stdout_live.take() {
            self.emit_live(LiveEvent::ScriptStdout {
                script_id: script_id.to_string(),
                chunk,
            });
        }
        if let Some(chunk) = stderr_live.take() {
            self.emit_live(LiveEvent::ScriptStderr {
                script_id: script_id.to_string(),
                chunk,
            });
        }
    }
}

/// Embedded agent system prompt — the build-time fallback for sessions
/// that have no `system_prompt_path` configured.
const EMBEDDED_SYSTEM_PROMPT: &str = include_str!("../agent/system.md");

/// Resolve the system prompt for a session: `cfg.system_prompt_path`
/// when set and readable, else the embedded build-time prompt. A
/// configured-but-unreadable path is logged and falls back to the
/// embedded prompt — we don't want a session to refuse to start because
/// a user's config points at a stale path.
fn resolve_system_prompt(cfg: &SkopeConfig) -> Arc<str> {
    if let Some(path) = cfg.system_prompt_path.as_deref() {
        match std::fs::read_to_string(path) {
            Ok(s) => {
                tracing::info!(path = %path.display(), bytes = s.len(), "using custom system prompt");
                return Arc::from(s);
            }
            Err(e) => {
                warn!(path = %path.display(), error = %e, "system_prompt_path unreadable; falling back to embedded prompt");
            }
        }
    }
    Arc::from(EMBEDDED_SYSTEM_PROMPT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_accumulator_passes_through_when_under_cap() {
        let mut acc = BoundedAccumulator::new(1024);
        acc.push("hello ");
        acc.push("world\n");
        assert_eq!(acc.finalize(), "hello world\n");
    }

    #[test]
    fn bounded_accumulator_elides_middle_when_over_cap() {
        // 1000 line "progress bar"; cap of 256 bytes forces elision.
        let mut acc = BoundedAccumulator::new(256);
        for i in 0..1000 {
            acc.push(&format!("line {i:04}\n"));
        }
        let out = acc.finalize();
        // Head must contain the first line.
        assert!(out.contains("line 0000\n"), "missing head: {out}");
        // Tail must contain the last line.
        assert!(out.contains("line 0999\n"), "missing tail: {out}");
        // Marker.
        assert!(out.contains("elided"), "missing marker: {out}");
        // Bounded: not the entire 10 KB of input.
        assert!(
            out.len() < 1024,
            "output should be small after elision: len={}",
            out.len()
        );
    }

    #[test]
    fn bounded_accumulator_preserves_line_boundaries_on_elision() {
        let mut acc = BoundedAccumulator::new(64);
        // Long line + many short ones so head fills mid-line and tail
        // must align to the next newline.
        acc.push("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n");
        for i in 0..200 {
            acc.push(&format!("z{i}\n"));
        }
        let out = acc.finalize();
        // Marker should be on its own line (preceded by \n).
        let marker_pos = out.find("[\u{2026}").expect("marker present");
        assert!(
            out.as_bytes()[marker_pos - 1] == b'\n',
            "marker not at line start: {out}"
        );
        // No mid-line fragments after the marker (the byte after the
        // marker line's `\n` should start a complete "zNNN\n" line).
        let after = &out[marker_pos..];
        let nl_after_marker = after.find('\n').unwrap();
        let body_after = &after[nl_after_marker + 1..];
        // The first non-empty line after the marker must be the start of
        // a "zNN\n" entry, not a mid-line continuation.
        assert!(
            body_after.starts_with('z') || body_after.is_empty(),
            "tail starts mid-line: {body_after:?}"
        );
    }

    #[test]
    fn bounded_accumulator_marker_records_elided_counts() {
        let mut acc = BoundedAccumulator::new(64);
        for i in 0..100 {
            acc.push(&format!("ln{i}\n"));
        }
        let out = acc.finalize();
        assert!(
            out.contains("bytes /") && out.contains("lines elided"),
            "marker should report both counts: {out}"
        );
    }

    #[test]
    fn bounded_accumulator_tail_is_stable_after_first_elision() {
        // Regression: a sticky "ever elided" check made every push after
        // the first overflow re-align the tail to the next newline, even
        // when that push trimmed nothing — eroding the tail one line per
        // push and inflating the elided counters.
        let mut acc = BoundedAccumulator::new(20); // half = 10
        acc.push("0123456789"); // fills the head exactly
        acc.push("AAAA\nBBBB\n"); // tail at capacity, no elision yet
        acc.push("CCCC\n"); // overflow: trims "AAAA\n", ends on `\n`
        assert_eq!(acc.elided_bytes, 5);
        acc.push("x\n"); // overflow: trims "BB" mid-line, aligns "BB\n"
        assert_eq!(acc.elided_bytes, 10);
        // This push fits in the tail budget; nothing may be elided.
        acc.push("yz\n");
        assert_eq!(
            acc.elided_bytes, 10,
            "in-budget push after elision must not erode the tail"
        );
        let out = acc.finalize();
        assert!(out.ends_with("CCCC\nx\nyz\n"), "tail eroded: {out:?}");
    }

    #[test]
    fn live_coalescer_batches_and_resets() {
        let mut c = LiveCoalescer::new();
        assert!(c.deadline().is_none());
        c.push("a");
        c.push("b");
        assert!(c.deadline().is_some());
        assert!(!c.should_flush_by_size());
        let taken = c.take().unwrap();
        assert_eq!(taken, "ab");
        assert!(c.deadline().is_none());
        assert!(c.take().is_none());
    }

    #[test]
    fn live_coalescer_flushes_by_size() {
        let mut c = LiveCoalescer::new();
        let chunk = "x".repeat(LIVE_COALESCE_BYTES);
        c.push(&chunk);
        assert!(c.should_flush_by_size());
    }
}
