//! Closed V1 audit payloads.

use serde::{Deserialize, Serialize};

/// Audit payload persisted in a V1 session record.
///
/// This closed catalog owns the V1 audit schema and its payload types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuditEvent {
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
    ScriptStarted {
        script_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
    },
    ScriptExec {
        script_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        envelope: Box<ScriptEnvelopeRecord>,
    },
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<u32>,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_errors: Option<u32>,
    },
    PermissionRequested {
        request_id: String,
        tool: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    PermissionDecided {
        request_id: String,
        tool: String,
        scope: String,
        decision: PermissionDecision,
        actor: PermissionActor,
    },
    AutonomyChanged {
        from: String,
        to: String,
    },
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
    Glob {
        pattern: String,
        matches: usize,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    Grep {
        pattern: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        matches: usize,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    FileCreated {
        path: String,
        bytes_written: u64,
        snapshot_step: String,
        #[serde(default)]
        lines_added: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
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
    FileDeleted {
        path: String,
        bytes_removed: u64,
        snapshot_step: String,
        #[serde(default)]
        lines_removed: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    FileMoved {
        from: String,
        to: String,
        bytes: u64,
        snapshot_step: String,
        dest_snapshot_step: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    PlanCreated {
        goal: String,
        step_count: usize,
        version: u32,
        #[serde(default, skip_serializing_if = "is_false")]
        replaced_previous: bool,
    },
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
    PlanFinished {
        summary: String,
    },
    BacklogAdded {
        id: String,
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    BacklogDropped {
        id: String,
        reason: String,
    },
    BacklogRead {
        open: usize,
        dropped: usize,
    },
    GitCommit {
        kind: GitCommitKind,
        step_id: String,
        outcome: GitCommitOutcome,
    },
    GitCommitFailed {
        kind: GitCommitKind,
        step_id: String,
        reason: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        details: String,
    },
    TurnBudgetReset {
        iterations_used: u32,
        resets_remaining: u32,
    },
    TurnBudgetExhausted {
        total_iterations: u32,
        resets_used: u32,
    },
    KernelRestarted {
        reason: KernelRestartReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_pid: Option<u32>,
        new_pid: u32,
    },
    ContextReduced {
        mode: ContextReductionMode,
        handoff_id: String,
        boundary_entry_id: String,
        artifact: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        successor_session_id: Option<String>,
    },
    SessionHandoff {
        source_session_id: String,
        handoff_id: String,
        artifact: String,
        summary: String,
    },
    RolloverPending {
        observed_tokens: u32,
        effective_limit: u32,
        #[serde(default)]
        estimated: bool,
    },
    RolloverCheckpoint {
        boundary_entry_id: String,
        source: String,
    },
}

/// Durable result of a permission prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowSession,
    AllowAlways,
    Deny,
}

/// Actor that produced a durable permission decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionActor {
    User,
    Auto,
}

/// Reason that a fresh kernel replaced the previous kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelRestartReason {
    UserRequested,
    SessionResumed,
}

/// Sub-kind of a plan-driven git commit attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitCommitKind {
    Sync,
    Step,
}

/// Outcome of a plan-driven git commit attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum GitCommitOutcome {
    Committed {
        sha: String,
        short_sha: String,
        message: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<String>,
    },
    Clean,
}

/// Context reduction mode recorded in an audit event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextReductionMode {
    Rollover,
    EmergencyCompaction,
}

/// One step in a proposed audit plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// Final result of a cell execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<Display>,
}

/// Rich display emitted during cell execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    pub mime: String,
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

/// Cell execution status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    Ok,
    Error,
    Aborted,
}

/// Script execution status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptStatus {
    Ok,
    Error,
    TimedOut,
    Aborted,
}

/// Final stdout, stderr, and exit metadata for a script execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptEnvelopeRecord {
    pub status: ScriptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    pub duration_ms: u64,
}

/// Human-facing cell return value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// User decision for a legacy-style approval audit event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    AllowAlways,
    Deny,
    DenyAlways,
}

impl AuditEvent {
    /// Stable V1 wire name for this payload.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::UserIntent { .. } => "user_intent",
            Self::PlanProposed { .. } => "plan_proposed",
            Self::PlanApproved { .. } => "plan_approved",
            Self::AgentText { .. } => "agent_text",
            Self::AgentReasoning { .. } => "agent_reasoning",
            Self::CellStarted { .. } => "cell_started",
            Self::CellExec { .. } => "cell_exec",
            Self::CellAborted { .. } => "cell_aborted",
            Self::ScriptStarted { .. } => "script_started",
            Self::ScriptExec { .. } => "script_exec",
            Self::ScriptAborted { .. } => "script_aborted",
            Self::FileAuthored { .. } => "file_authored",
            Self::SkillLoaded { .. } => "skill_loaded",
            Self::Approval { .. } => "approval",
            Self::DoomLoop { .. } => "doom_loop",
            Self::ToolCall { .. } => "tool_call",
            Self::Error { .. } => "error",
            Self::AgentTurn { .. } => "agent_turn",
            Self::PermissionRequested { .. } => "permission_requested",
            Self::PermissionDecided { .. } => "permission_decided",
            Self::AutonomyChanged { .. } => "autonomy_changed",
            Self::FileRead { .. } => "file_read",
            Self::Glob { .. } => "glob",
            Self::Grep { .. } => "grep",
            Self::FileCreated { .. } => "file_created",
            Self::FileEdited { .. } => "file_edited",
            Self::FileDeleted { .. } => "file_deleted",
            Self::FileMoved { .. } => "file_moved",
            Self::PlanCreated { .. } => "plan_created",
            Self::PlanUpdated { .. } => "plan_updated",
            Self::PlanFinished { .. } => "plan_finished",
            Self::BacklogAdded { .. } => "backlog_added",
            Self::BacklogDropped { .. } => "backlog_dropped",
            Self::BacklogRead { .. } => "backlog_read",
            Self::GitCommit { .. } => "git_commit",
            Self::GitCommitFailed { .. } => "git_commit_failed",
            Self::TurnBudgetReset { .. } => "turn_budget_reset",
            Self::TurnBudgetExhausted { .. } => "turn_budget_exhausted",
            Self::KernelRestarted { .. } => "kernel_restarted",
            Self::ContextReduced { .. } => "context_reduced",
            Self::SessionHandoff { .. } => "session_handoff",
            Self::RolloverPending { .. } => "rollover_pending",
            Self::RolloverCheckpoint { .. } => "rollover_checkpoint",
        }
    }
}

fn is_false(value: &bool) -> bool {
    !value
}
