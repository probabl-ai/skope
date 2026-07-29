//! Append-only JSONL journal: write entries, replay from disk.
//!
//! Each entry is a single JSON object on its own line. See
//! `design/02-journal-format.md` for the canonical schema.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use ulid::Ulid;

use crate::fs::session::{SessionId, WorkspacePaths};

/// A single journal entry.
///
/// `id` is a ULID. `ts` is RFC3339. `kind` carries the variant-specific
/// payload as a tagged sum nested under its own key — the outer
/// envelope and inner payload sit in separate JSON objects so inner
/// field names can never collide with the envelope's `id` / `ts`.
/// See design/02 for the on-wire schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub id: String,
    pub ts: String,
    pub kind: EntryKind,
}

impl Entry {
    /// Build a new entry stamped with a fresh ULID and the current UTC time.
    pub fn new(kind: EntryKind) -> Result<Self> {
        let id = Ulid::new().to_string();
        let ts = OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .context("format entry timestamp")?;
        Ok(Self { id, ts, kind })
    }
}

impl EntryKind {
    /// Stable wire-name for the variant, matching the JSON discriminator.
    pub fn type_name(&self) -> &'static str {
        match self {
            EntryKind::UserIntent { .. } => "user_intent",
            EntryKind::PlanProposed { .. } => "plan_proposed",
            EntryKind::PlanApproved { .. } => "plan_approved",
            EntryKind::AgentText { .. } => "agent_text",
            EntryKind::AgentReasoning { .. } => "agent_reasoning",
            EntryKind::CellStarted { .. } => "cell_started",
            EntryKind::CellExec { .. } => "cell_exec",
            EntryKind::CellAborted { .. } => "cell_aborted",
            EntryKind::ScriptStarted { .. } => "script_started",
            EntryKind::ScriptExec { .. } => "script_exec",
            EntryKind::ScriptAborted { .. } => "script_aborted",
            EntryKind::FileAuthored { .. } => "file_authored",
            EntryKind::SkillLoaded { .. } => "skill_loaded",
            EntryKind::Approval { .. } => "approval",
            EntryKind::DoomLoop { .. } => "doom_loop",
            EntryKind::ToolCall { .. } => "tool_call",
            EntryKind::Error { .. } => "error",
            EntryKind::AgentTurn { .. } => "agent_turn",
            EntryKind::PermissionRequest { .. } => "permission_request",
            EntryKind::PermissionDecision { .. } => "permission_decision",
            EntryKind::AutonomyChanged { .. } => "autonomy_changed",
            EntryKind::FileRead { .. } => "file_read",
            EntryKind::Glob { .. } => "glob",
            EntryKind::Grep { .. } => "grep",
            EntryKind::FileCreated { .. } => "file_created",
            EntryKind::FileEdited { .. } => "file_edited",
            EntryKind::FileDeleted { .. } => "file_deleted",
            EntryKind::FileMoved { .. } => "file_moved",
            EntryKind::PlanCreated { .. } => "plan_created",
            EntryKind::PlanUpdated { .. } => "plan_updated",
            EntryKind::PlanFinished { .. } => "plan_finished",
            EntryKind::BacklogAdded { .. } => "backlog_added",
            EntryKind::BacklogDropped { .. } => "backlog_dropped",
            EntryKind::GitCommit { .. } => "git_commit",
            EntryKind::GitCommitFailed { .. } => "git_commit_failed",
            EntryKind::TurnBudgetReset { .. } => "turn_budget_reset",
            EntryKind::TurnBudgetExhausted { .. } => "turn_budget_exhausted",
            EntryKind::BacklogRead { .. } => "backlog_read",
            EntryKind::KernelRestarted { .. } => "kernel_restarted",
            EntryKind::ContextReduced { .. } => "context_reduced",
            EntryKind::SessionHandoff { .. } => "session_handoff",
            EntryKind::RolloverPending { .. } => "rollover_pending",
            EntryKind::RolloverCheckpoint { .. } => "rollover_checkpoint",
        }
    }
}

/// Why the session's kernel was replaced. See `design/25`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KernelRestartReason {
    /// `Op::KernelReset` — the user asked for a fresh interpreter.
    UserRequested,
    /// A session switch resumed this session: its journal shows old cells
    /// whose in-memory values no longer exist.
    SessionResumed,
}

/// Sub-kind of `GitCommit` entries, distinguishing the trigger that
/// produced the commit. See `design/18-git-integration.md`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitCommitKind {
    /// Pre-step sync commit (working tree was dirty at
    /// `Approved → InProgress`).
    Sync,
    /// Post-step commit (`InProgress → Done` produced a non-empty diff).
    Step,
}

/// Outcome of a plan-driven commit attempt. Folded into the `GitCommit`
/// journal entry so every step transition records its git result —
/// committed (with the sha) or clean tree (nothing to commit). Failures
/// live in the separate `GitCommitFailed` variant.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum GitCommitOutcome {
    /// A commit was created.
    Committed {
        sha: String,
        short_sha: String,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    /// The working tree was clean — nothing to commit. This is normal
    /// for cell-only/exploration steps and for sync attempts when the
    /// previous step left a clean tree.
    Clean,
}

/// Variant-specific payload. The `type` discriminator on the wire matches the
/// table in `design/02-journal-format.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    UserIntent {
        text: String,
    },
    PlanProposed {
        steps: Vec<PlanStep>,
    },
    PlanApproved {
        plan_id: String,
    },
    AgentText {
        text: String,
    },
    AgentReasoning {
        text: String,
    },
    CellStarted {
        cell_id: String,
        language: String,
        code: String,
    },
    CellExec {
        cell_id: String,
        language: String,
        code: String,
        envelope: Box<CellEnvelope>,
    },
    CellAborted {
        cell_id: String,
        reason: String,
    },
    /// A `script_run` tool call was accepted and the subprocess was
    /// spawned. Mirror of `CellStarted` for the script execution
    /// surface; see `design/23-script-runner.md`.
    ScriptStarted {
        script_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
    },
    /// Finalized record of a `script_run`: full (capped) stdout/stderr,
    /// exit code, and status. The blobs go through the same
    /// `BoundedAccumulator` (32 KiB head+tail) as cells.
    ScriptExec {
        script_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        envelope: Box<ScriptEnvelopeRecord>,
    },
    /// The script subprocess died before producing a `Done` envelope
    /// (e.g. driver task crashed). Distinct from `ScriptExec` with a
    /// non-Ok status, which is a normal exit.
    ScriptAborted {
        script_id: String,
        reason: String,
    },
    FileAuthored {
        path: String,
        diff: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    SkillLoaded {
        name: String,
    },
    Approval {
        permission: String,
        pattern: String,
        decision: ApprovalDecision,
    },
    DoomLoop {
        tool: String,
        repeats: u32,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        key: String,
    },
    ToolCall {
        tool: String,
        #[serde(default)]
        args: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    AgentTurn {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u32>,
        /// Prompt tokens written to the provider's cache this turn
        /// (billed at the cache-write premium). `input_tokens` above is
        /// the uncached remainder only. Omitted when zero so older
        /// journals deserialize unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u32>,
        /// Prompt tokens served from the provider's cache this turn
        /// (billed at the cache-read discount).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<u32>,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<u32>,
        /// Number of tool dispatches in this turn that returned
        /// `is_error = true` — i.e. cells that raised, file ops that
        /// failed, malformed tool input coerced to `{}` that then
        /// missed required fields, plan/permission denials. Omitted
        /// when zero so older journals deserialize unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_errors: Option<u32>,
    },
    /// Recorded when the gate emits `NeedsPrompt`: a tool wants to do
    /// something that requires user approval. The `request_id` is the
    /// key clients use in `Op::ApprovePermission`.
    PermissionRequest {
        request_id: String,
        tool: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    /// The user's response to a `PermissionRequest`. Appended after every
    /// resolved request — including auto-denies on timeout/cancellation.
    PermissionDecision {
        request_id: String,
        tool: String,
        scope: String,
        decision: PermissionDecisionKind,
        /// "user" for a client click, "auto" when the gate resolves itself
        /// (timeout, cancellation, persisted rule short-circuit).
        actor: String,
    },
    /// Result of `Op::SetAutonomy`. Persisted so the journal records
    /// every level change.
    AutonomyChanged {
        from: String,
        to: String,
    },
    /// A file was read by the agent. Records the path and how much was
    /// returned; full content is not stored on the entry (the model gets
    /// it via the tool result XML, the durable copy is the file itself).
    FileRead {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range_start: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range_end: Option<usize>,
        total_lines: usize,
        returned_lines: usize,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    /// A glob walk over the workspace.
    Glob {
        pattern: String,
        matches: usize,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    /// A regex search across the workspace.
    Grep {
        pattern: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        matches: usize,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    /// Output of `file_create`: new file written into the workspace.
    /// `snapshot_step` links to the pre-create snapshot under
    /// `snapshots/<step>/`; revert deletes the file.
    FileCreated {
        path: String,
        bytes_written: u64,
        snapshot_step: String,
        #[serde(default)]
        lines_added: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    /// Output of `file_edit`: existing file modified via SimpleReplacer.
    /// `snapshot_step` carries the pre-edit bytes for revert.
    FileEdited {
        path: String,
        bytes_before: u64,
        bytes_after: u64,
        snapshot_step: String,
        #[serde(default)]
        lines_added: u32,
        #[serde(default)]
        lines_removed: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    /// Output of `file_delete`. Pre-state stored in the snapshot.
    FileDeleted {
        path: String,
        bytes_removed: u64,
        snapshot_step: String,
        #[serde(default)]
        lines_removed: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    /// Output of `file_move`. Two snapshots: pre-delete on source,
    /// pre-create on destination.
    FileMoved {
        from: String,
        to: String,
        bytes: u64,
        snapshot_step: String,
        dest_snapshot_step: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    /// `plan(op="create")` — the agent (re)issued the whole plan. The full
    /// step contents live on disk in `plan.md`; the entry stores a
    /// short summary so the audit log is readable on its own.
    PlanCreated {
        goal: String,
        step_count: usize,
        /// Monotonic per-session version: 1 for first create, 2 for next…
        version: u32,
        #[serde(default, skip_serializing_if = "is_false")]
        replaced_previous: bool,
    },
    /// `plan(op="update")` — one step transitioned.
    PlanUpdated {
        step_id: String,
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refs: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// `plan(op="finish")` — current plan was finished with the agent's
    /// summary. The user confirmed the summary at L2 (or auto at L3).
    PlanFinished {
        summary: String,
    },
    /// `backlog(op="add")` — a workspace-level backlog item was created
    /// during this session. Audit trail of which session added it.
    BacklogAdded {
        id: String,
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// `backlog(op="drop")` — a backlog item was tombstoned (moved from
    /// Open to Dropped) during this session.
    BacklogDropped {
        id: String,
        reason: String,
    },
    /// `backlog(op="read")` — audit row for a backlog read. The backlog
    /// file itself is the durable record; this entry exists so every
    /// tool call has a primary journal entry (see
    /// `design/22-turn-budget.md`). Stores counts only.
    BacklogRead {
        open: usize,
        dropped: usize,
    },
    /// A plan-driven git commit *attempt*. `step_id` is the plan step
    /// that triggered it (always set in v0 because all commits are
    /// plan-driven). `outcome` is `Committed { sha, … }` on success or
    /// `Clean` when the working tree was clean and there was nothing
    /// to commit. Failures live in [`EntryKind::GitCommitFailed`].
    GitCommit {
        kind: GitCommitKind,
        step_id: String,
        outcome: GitCommitOutcome,
    },
    /// A plan-driven commit failed (typically because pre-commit hooks
    /// rejected the change after restage-once). The step transition is
    /// abandoned by the plan tool; this entry surfaces the failure to
    /// the agent on its next turn.
    GitCommitFailed {
        kind: GitCommitKind,
        step_id: String,
        /// Short reason (e.g. "pre-commit hooks failed").
        reason: String,
        /// Captured stdout/stderr from the hook run, when available.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        details: String,
    },
    /// The agent loop hit its per-budget iteration cap and was soft-reset.
    /// The model is told (via the rendered XML on the next turn) so it
    /// can adjust strategy. See `design/22-turn-budget.md`.
    TurnBudgetReset {
        /// Tool iterations consumed during this budget window (always
        /// equal to the per-window cap at the moment the entry is
        /// written).
        iterations_used: u32,
        /// Resets still available after this one is consumed.
        resets_remaining: u32,
    },
    /// The agent loop hit its iteration cap with no resets left and was
    /// terminated. **Not** an error — the run stopped because the
    /// configured budget was fully spent. UI surfaces this as an
    /// informational stop, not a failure.
    TurnBudgetExhausted {
        /// Total iterations consumed across all budget windows
        /// (resets * cap + current_window_used).
        total_iterations: u32,
        /// Number of soft resets that happened before the final stop.
        resets_used: u32,
    },
    /// The session's Python kernel was replaced by a fresh process. All
    /// in-memory state is gone (design/14, design/25). A journal entry —
    /// not a live event — so it replays on subscribe and the restart
    /// banner sits durably between the stale cells and what runs next.
    KernelRestarted {
        reason: KernelRestartReason,
        /// Absent when the previous kernel belonged to an earlier daemon
        /// run (session resume).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_pid: Option<u32>,
        new_pid: u32,
    },
    /// A validated context reduction. The journal remains append-only; the
    /// artifact retains the exact source context and both model outputs.
    ContextReduced {
        mode: ContextReductionMode,
        handoff_id: String,
        boundary_entry_id: String,
        artifact: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        successor_session_id: Option<String>,
    },
    /// Seed entry for a session created by a validated rollover.
    SessionHandoff {
        source_session_id: String,
        handoff_id: String,
        artifact: String,
        summary: String,
    },
    /// Durable sticky marker set after a normal prompt crosses the rollover
    /// threshold. It is intentionally not provider-visible context.
    RolloverPending {
        observed_tokens: u32,
        effective_limit: u32,
        #[serde(default)]
        estimated: bool,
    },
    /// Exact provider-neutral context retained while a rollover is pending.
    /// Newer checkpoints supersede older ones; the journal remains append-only.
    RolloverCheckpoint {
        boundary_entry_id: String,
        source: String,
    },
}

/// Context reduction mode recorded in journal entries and artifacts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextReductionMode {
    Rollover,
    EmergencyCompaction,
}

/// Wire form of the user's decision on a permission prompt. Mirrors
/// `permissions::Decision` but lives in the journal layer so the schema
/// stays self-contained.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionKind {
    AllowOnce,
    AllowSession,
    AllowAlways,
    Deny,
}

/// One step in a proposed plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanStep {
    Cell {
        code: String,
    },
    FileAuthor {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    ToolCall {
        tool: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    Note {
        text: String,
    },
}

/// Result of running a cell. Big payloads live under `values/<handle>`.
///
/// Two return-shaped fields, with different consumers:
/// - `result`: the raw cell value, formatted for humans/UI. Capped preview.
/// - `introspection`: structured, machine-readable summary for the agent.
///   Opaque JSON; the kind field on each summary selects the schema.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CellEnvelope {
    pub status: CellStatus,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ResultValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introspection: Option<serde_json::Value>,
    /// Rich displays emitted during cell execution (matplotlib figures,
    /// rich-repr outputs, etc.). v0 stores PNG bytes inline as base64;
    /// `values/<handle>` storage is a follow-up milestone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<Display>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Display {
    pub mime: String,
    /// Base64-encoded payload. `None` when `truncated` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    Ok,
    Error,
    Aborted,
}

/// Outcome of a `script_run`. Wider than `CellStatus` because scripts
/// have a wall-clock timeout that cells do not.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScriptStatus {
    /// Exited with code 0.
    Ok,
    /// Exited with a non-zero code.
    Error,
    /// Killed by the daemon's wall-clock deadline.
    TimedOut,
    /// Killed by a user/agent cancel, or signalled abnormally.
    Aborted,
}

/// Finalized stdout/stderr + exit metadata for a `script_run`. Lives on
/// disk inside `EntryKind::ScriptExec`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScriptEnvelopeRecord {
    pub status: ScriptStatus,
    /// Process exit code, when the child produced one. `None` for
    /// signal-killed runs (timeout, cancel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    pub duration_ms: u64,
}

/// Human-facing cell return value. The `preview` is a stringified form
/// suitable for direct display; the agent's structured view lives on the
/// sibling `introspection` field of `CellEnvelope`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResultValue {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub preview_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_estimate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !b
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    AllowAlways,
    Deny,
    DenyAlways,
}

/// Append-only writer scoped to one session's journal file.
///
/// The writer opens the file in append mode on each call; this keeps
/// crash-recovery simple at the cost of one extra `open` per append. For v0
/// journal volume is low; we revisit if profiling demands it.
pub struct JournalWriter {
    path: PathBuf,
}

impl JournalWriter {
    /// Create (or attach to) the journal file at `path`, ensuring parents
    /// exist. Does not truncate.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create parent {}", parent.display()))?;
        }
        // Touch the file so callers can rely on it existing.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open journal {}", path.display()))?;
        Ok(Self { path })
    }

    /// Convenience: open the journal for `session` inside `workspace`.
    pub fn for_session(workspace: &WorkspacePaths, session: &SessionId) -> Result<Self> {
        Self::open(workspace.journal_file(session))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append a single entry. Serialization errors abort without writing.
    ///
    /// The write is flushed to disk with `sync_data` before returning so the
    /// append-only journal — the session's source of truth — does not lose
    /// its most recent entries on a crash.
    pub fn append(&self, entry: &Entry) -> Result<()> {
        let mut line = serde_json::to_string(entry).context("serialize entry")?;
        // Serialize the trailing newline into the same buffer so the
        // entry hits the kernel in a single `write_all`. Two separate
        // writes leave a window where a crash between the line and the
        // newline corrupts the journal: `read_all` would then fail at
        // the torn row and the rest of the session becomes invisible.
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("open journal for append {}", self.path.display()))?;
        file.write_all(line.as_bytes())?;
        file.sync_data()
            .with_context(|| format!("sync journal {}", self.path.display()))?;
        Ok(())
    }
}

/// Read every entry from a journal file.
///
/// Returns entries in file order. Malformed lines produce an error annotated
/// with the line number. Blank lines are skipped.
pub fn read_all(path: impl AsRef<Path>) -> Result<Vec<Entry>> {
    let path = path.as_ref();
    let file = File::open(path).with_context(|| format!("open journal {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("read line {} of {}", idx + 1, path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Entry = serde_json::from_str(&line)
            .with_context(|| format!("parse line {} of {}", idx + 1, path.display()))?;
        out.push(entry);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    fn tmpdir() -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-test-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn roundtrip_user_intent() {
        let dir = tmpdir();
        let path = dir.join("journal.jsonl");
        let writer = JournalWriter::open(&path).unwrap();
        let entry = Entry::new(EntryKind::UserIntent {
            text: "Build a baseline".into(),
        })
        .unwrap();
        writer.append(&entry).unwrap();

        let read = read_all(&path).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0], entry);
    }

    #[test]
    fn roundtrip_full_set() {
        let dir = tmpdir();
        let path = dir.join("journal.jsonl");
        let writer = JournalWriter::open(&path).unwrap();

        let entries = vec![
            Entry::new(EntryKind::UserIntent { text: "go".into() }).unwrap(),
            Entry::new(EntryKind::PlanProposed {
                steps: vec![
                    PlanStep::Cell {
                        code: "df.shape".into(),
                    },
                    PlanStep::FileAuthor {
                        path: "src/x.py".into(),
                        rationale: Some("codify".into()),
                    },
                ],
            })
            .unwrap(),
            Entry::new(EntryKind::PlanApproved {
                plan_id: "p1".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::AgentText { text: "ok".into() }).unwrap(),
            Entry::new(EntryKind::AgentReasoning {
                text: "thinking".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::CellStarted {
                cell_id: "c1".into(),
                language: "python".into(),
                code: "1+1".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::CellExec {
                cell_id: "c1".into(),
                language: "python".into(),
                code: "1+1".into(),
                envelope: Box::new(CellEnvelope {
                    status: CellStatus::Ok,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: Some(3),
                    result: Some(ResultValue {
                        ty: "int".into(),
                        title: None,
                        preview: Some("2".into()),
                        preview_truncated: false,
                        bytes_estimate: None,
                        handle: None,
                    }),
                    introspection: Some(serde_json::json!({"kind": "scalar", "value": 2})),
                    displays: Vec::new(),
                }),
            })
            .unwrap(),
            Entry::new(EntryKind::FileAuthored {
                path: "src/x.py".into(),
                diff: "@@ -0,0 +1 @@\n+x = 1\n".into(),
                rationale: None,
            })
            .unwrap(),
            Entry::new(EntryKind::SkillLoaded {
                name: "audit-data".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::Approval {
                permission: "file.author".into(),
                pattern: "src/**".into(),
                decision: ApprovalDecision::AllowAlways,
            })
            .unwrap(),
            Entry::new(EntryKind::DoomLoop {
                tool: "read".into(),
                repeats: 3,
                key: "read::/tmp/x::ok".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::ToolCall {
                tool: "grep".into(),
                args: serde_json::json!({"pattern": "TODO"}),
                result: Some(serde_json::json!({"matches": 4})),
            })
            .unwrap(),
            Entry::new(EntryKind::Error {
                message: "boom".into(),
                source: Some("kernel".into()),
            })
            .unwrap(),
            Entry::new(EntryKind::AgentTurn {
                model: "claude-opus-4-7".into(),
                input_tokens: Some(123),
                output_tokens: Some(45),
                cache_creation_input_tokens: Some(800),
                cache_read_input_tokens: Some(11000),
                duration_ms: 678,
                stop_reason: Some("end_turn".into()),
                tool_calls: Some(2),
                tool_errors: Some(1),
            })
            .unwrap(),
            Entry::new(EntryKind::PermissionRequest {
                request_id: "req_01".into(),
                tool: "file_edit".into(),
                scope: "src/x.py".into(),
                rationale: Some("L2 needs prompt".into()),
            })
            .unwrap(),
            Entry::new(EntryKind::PermissionDecision {
                request_id: "req_01".into(),
                tool: "file_edit".into(),
                scope: "src/x.py".into(),
                decision: PermissionDecisionKind::AllowOnce,
                actor: "user".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::AutonomyChanged {
                from: "L2".into(),
                to: "L3".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::FileRead {
                path: "src/x.py".into(),
                range_start: Some(1),
                range_end: Some(50),
                total_lines: 200,
                returned_lines: 50,
                truncated: true,
            })
            .unwrap(),
            Entry::new(EntryKind::Glob {
                pattern: "**/*.rs".into(),
                matches: 17,
                truncated: false,
            })
            .unwrap(),
            Entry::new(EntryKind::Grep {
                pattern: "TODO".into(),
                path: Some("src".into()),
                matches: 4,
                truncated: false,
            })
            .unwrap(),
            Entry::new(EntryKind::FileCreated {
                path: "src/new.py".into(),
                bytes_written: 256,
                snapshot_step: "01_a".into(),
                lines_added: 10,
                rationale: Some("scaffold".into()),
            })
            .unwrap(),
            Entry::new(EntryKind::FileEdited {
                path: "src/x.py".into(),
                bytes_before: 100,
                bytes_after: 120,
                snapshot_step: "01_b".into(),
                lines_added: 5,
                lines_removed: 2,
                rationale: None,
            })
            .unwrap(),
            Entry::new(EntryKind::FileDeleted {
                path: "src/old.py".into(),
                bytes_removed: 50,
                snapshot_step: "01_c".into(),
                lines_removed: 4,
                rationale: None,
            })
            .unwrap(),
            Entry::new(EntryKind::FileMoved {
                from: "src/a.py".into(),
                to: "src/b.py".into(),
                bytes: 80,
                snapshot_step: "01_d".into(),
                dest_snapshot_step: "01_d_dst".into(),
                rationale: Some("rename".into()),
            })
            .unwrap(),
            Entry::new(EntryKind::PlanCreated {
                goal: "build baseline".into(),
                step_count: 3,
                version: 1,
                replaced_previous: false,
            })
            .unwrap(),
            Entry::new(EntryKind::PlanUpdated {
                step_id: "01_a".into(),
                from: "approved".into(),
                to: "done".into(),
                result: Some("baseline auc=0.82".into()),
                refs: vec!["01KS...".into()],
                reason: None,
            })
            .unwrap(),
            Entry::new(EntryKind::PlanFinished {
                summary: "all done".into(),
            })
            .unwrap(),
            // The variant that motivated this fix: its inner `id` field
            // would have collided with the outer `Entry.id` under the
            // old `#[serde(flatten)]` encoding.
            Entry::new(EntryKind::BacklogAdded {
                id: "B1".into(),
                item: "investigate spike".into(),
                source: Some("diagnostic from 01_eda".into()),
            })
            .unwrap(),
            Entry::new(EntryKind::BacklogDropped {
                id: "B1".into(),
                reason: "folded into plan 02".into(),
            })
            .unwrap(),
            Entry::new(EntryKind::BacklogRead {
                open: 2,
                dropped: 1,
            })
            .unwrap(),
            Entry::new(EntryKind::KernelRestarted {
                reason: KernelRestartReason::UserRequested,
                old_pid: Some(4242),
                new_pid: 4321,
            })
            .unwrap(),
            // Session resume: old_pid unknown, must stay off the wire.
            Entry::new(EntryKind::KernelRestarted {
                reason: KernelRestartReason::SessionResumed,
                old_pid: None,
                new_pid: 4321,
            })
            .unwrap(),
        ];

        for e in &entries {
            writer.append(e).unwrap();
        }

        let read = read_all(&path).unwrap();
        assert_eq!(read, entries);
    }

    /// Direct regression test for the field-collision bug. With the old
    /// `#[serde(flatten)]` Entry, this case wrote two `"id"` keys to the
    /// wire and round-trip-deserialized into a different struct. The
    /// nested `kind` form keeps the inner `id` cleanly separated.
    #[test]
    fn backlog_added_roundtrip_preserves_both_ids() {
        let original = Entry {
            id: "01KSHT317KFQT7M90SY3K769N8".into(),
            ts: "2026-05-26T09:33:10.259722Z".into(),
            kind: EntryKind::BacklogAdded {
                id: "B1".into(),
                item: "x".into(),
                source: None,
            },
        };
        let json = serde_json::to_string(&original).unwrap();
        let parsed: Entry = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, original);
        // Wire must carry both ids without collision: the outer at the
        // top level, the inner under `kind`.
        assert!(
            json.contains("\"id\":\"01KSHT317KFQT7M90SY3K769N8\""),
            "json: {json}"
        );
        assert!(json.contains("\"kind\":"), "json: {json}");
        assert!(json.contains("\"id\":\"B1\""), "json: {json}");
    }

    #[test]
    fn kernel_restarted_wire_shape() {
        let e = Entry::new(EntryKind::KernelRestarted {
            reason: KernelRestartReason::SessionResumed,
            old_pid: None,
            new_pid: 7,
        })
        .unwrap();
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"type\":\"kernel_restarted\""), "{json}");
        assert!(json.contains("\"reason\":\"session_resumed\""), "{json}");
        // Absent old_pid stays off the wire.
        assert!(!json.contains("old_pid"), "{json}");
    }

    #[test]
    fn append_is_persistent_across_writers() {
        let dir = tmpdir();
        let path = dir.join("journal.jsonl");
        {
            let w = JournalWriter::open(&path).unwrap();
            w.append(&Entry::new(EntryKind::AgentText { text: "a".into() }).unwrap())
                .unwrap();
        }
        {
            let w = JournalWriter::open(&path).unwrap();
            w.append(&Entry::new(EntryKind::AgentText { text: "b".into() }).unwrap())
                .unwrap();
        }
        let read = read_all(&path).unwrap();
        assert_eq!(read.len(), 2);
    }

    #[test]
    fn append_writes_line_and_newline_in_one_syscall() {
        // Regression: the old implementation issued two `write_all` calls
        // (line, then `b"\n"`). A crash between them left a JSON line
        // without its trailing newline, and `read_all` would then choke
        // on the joined-with-next-line bytes. The fix is to buffer the
        // newline into the line before writing.
        let dir = tmpdir();
        let path = dir.join("journal.jsonl");
        let w = JournalWriter::open(&path).unwrap();
        w.append(
            &Entry::new(EntryKind::AgentText {
                text: "first".into(),
            })
            .unwrap(),
        )
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.ends_with('\n'),
            "journal line must end with newline; got {raw:?}"
        );
        assert_eq!(raw.matches('\n').count(), 1, "exactly one line written");
    }

    #[test]
    fn read_skips_blank_lines() {
        let dir = tmpdir();
        let path = dir.join("journal.jsonl");
        std::fs::write(
            &path,
            "{\"id\":\"01\",\"ts\":\"2026-01-01T00:00:00Z\",\"kind\":{\"type\":\"agent_text\",\"text\":\"hi\"}}\n\n",
        )
        .unwrap();
        let read = read_all(&path).unwrap();
        assert_eq!(read.len(), 1);
    }

    #[test]
    fn read_reports_line_number_on_parse_error() {
        let dir = tmpdir();
        let path = dir.join("journal.jsonl");
        // First line is a valid entry; second line is garbage so we can assert
        // the error message points at line 2.
        let valid = "{\"id\":\"01\",\"ts\":\"2026-01-01T00:00:00Z\",\"kind\":{\"type\":\"agent_text\",\"text\":\"hi\"}}\n";
        std::fs::write(&path, format!("{valid}not-json\n")).unwrap();
        let err = read_all(&path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("line 2"), "got {msg}");
    }
}
