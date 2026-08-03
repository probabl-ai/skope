//! Wire types for the daemon's WebSocket protocol.
//!
//! Subset of `design/03-transport.md` sufficient for the v0 daemon:
//! `hello`, `subscribe`, `append`, `ping`, `status`.

use serde::{Deserialize, Serialize};

use crate::fs::session_log::Record;
use crate::fs::session_log::{AuditEvent, PermissionDecision};

impl Op {
    /// Stable wire-name for the variant.
    pub fn name(&self) -> &'static str {
        match self {
            Op::Hello { .. } => "hello",
            Op::Subscribe { .. } => "subscribe",
            Op::Append { .. } => "append",
            Op::Ping => "ping",
            Op::Status => "status",
            Op::CellRun { .. } => "cell_run",
            Op::CellCancel { .. } => "cell_cancel",
            Op::ScriptCancel { .. } => "script_cancel",
            Op::AgentRun { .. } => "agent_run",
            Op::AgentCancel => "agent_cancel",
            Op::ApprovePermission { .. } => "approve_permission",
            Op::ApprovePlan { .. } => "approve_plan",
            Op::EditPlan { .. } => "edit_plan",
            Op::SetAutonomy { .. } => "set_autonomy",
            Op::KernelReset => "kernel_reset",
            Op::SessionList => "session_list",
            Op::SessionSwitch { .. } => "session_switch",
        }
    }
}

/// Client → server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    /// Optional handshake; server replies with `Event::Welcome`.
    Hello {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
    },
    /// Replay the session journal after an optional durable sequence and
    /// subscribe to future records. `after_seq` is exclusive.
    Subscribe {
        session_id: String,
        #[serde(default)]
        after_seq: Option<u64>,
    },
    /// Append a developer-supplied entry. Dev/debug escape hatch while the
    /// agent is not yet emitting entries on the user's behalf.
    Append { entry: Box<AuditEvent> },
    /// Liveness probe.
    Ping,
    /// Request server status.
    Status,
    /// Run a Python cell on the session's kernel. `cell_id` is optional;
    /// the server assigns a ULID if omitted.
    CellRun {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cell_id: Option<String>,
        #[serde(default = "default_language")]
        language: String,
        code: String,
    },
    /// Cancel a running cell. Sends SIGINT to the kernel.
    CellCancel { cell_id: String },
    /// Cancel the in-flight `script_run` (if any). Targets the script
    /// subprocess group with SIGINT → SIGTERM → SIGKILL. The
    /// `script_id` is informational; the daemon only ever runs a
    /// single script at a time so the lone in-flight handle is
    /// addressed.
    ScriptCancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script_id: Option<String>,
    },
    /// Ask the agent to handle a user prompt. The agent may call tools
    /// (cell_run) in a loop until it stops.
    AgentRun { prompt: String },
    /// Cancel the in-flight agent run.
    AgentCancel,
    /// Respond to a pending permission prompt. First response wins.
    ApprovePermission {
        request_id: String,
        decision: PermissionDecision,
    },
    /// Resolve a pending *plan* approval (`plan.create` / `plan.finish`).
    /// Distinct from `ApprovePermission` because plan approvals are a
    /// per-plan Approve / Deny decision, not the once/session/always
    /// matrix (see `design/16-planning.md`). First response wins.
    ApprovePlan {
        request_id: String,
        action: PlanApprovalAction,
    },
    /// Replace `plan.md` with user-edited markdown while a plan approval is
    /// pending. **Non-terminal**: the plan is rewritten and re-broadcast,
    /// but the approval stays open so the user re-reviews and then
    /// Approves / Denies via `ApprovePlan`.
    EditPlan { request_id: String, content: String },
    /// Change the session autonomy level (`"L2"` or `"L3"`).
    SetAutonomy { level: String },
    /// Replace the Python kernel with a fresh process, same session. All
    /// in-memory state is lost. Refused while an agent run is in flight; a
    /// running cell is interrupted first. See `design/25`.
    KernelReset,
    /// Enumerate sessions on disk (most recently active first) with picker
    /// metadata. The daemon replies with `Event::SessionList`.
    SessionList,
    /// Switch the daemon's active session in place. `session: null` (or
    /// omitted) creates a fresh session. On success the daemon broadcasts
    /// `Event::SessionChanged` to every client. Refused while a cell or
    /// agent run is in flight. See `design/25`.
    SessionSwitch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
}

/// A user's terminal response to a pending plan approval.
///
/// Serializes as a bare string (`"approve"` / `"deny"`) so the `action`
/// field of `Op::ApprovePlan` is flat on the wire, matching the clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PlanApprovalAction {
    /// Accept the plan as drafted (or as last edited).
    Approve,
    /// Reject the plan.
    Deny,
}

fn default_language() -> String {
    "python".into()
}

impl Event {
    /// Stable wire-name for the variant.
    pub fn name(&self) -> &'static str {
        match self {
            Event::Welcome { .. } => "welcome",
            Event::ContextStatus { .. } => "context_status",
            Event::SessionLogHeader { .. } => "session_log_header",
            Event::SessionRecord { .. } => "session_record",
            Event::SessionReplayComplete { .. } => "session_replay_complete",
            Event::SessionReplayRejected { .. } => "session_replay_rejected",
            Event::Pong => "pong",
            Event::Status { .. } => "status",
            Event::Error { .. } => "error",
            Event::CellStdout { .. } => "cell_stdout",
            Event::CellStderr { .. } => "cell_stderr",
            Event::ScriptStdout { .. } => "script_stdout",
            Event::ScriptStderr { .. } => "script_stderr",
            Event::AgentToken { .. } => "agent_token",
            Event::AgentProviderRequest { .. } => "agent_provider_request",
            Event::AgentProviderResponse { .. } => "agent_provider_response",
            Event::PermissionPending { .. } => "permission_pending",
            Event::PermissionResolved { .. } => "permission_resolved",
            Event::AutonomyChanged { .. } => "autonomy_changed",
            Event::PlanUpdated { .. } => "plan_updated",
            Event::BacklogUpdated { .. } => "backlog_updated",
            Event::AgentProviderStatus { .. } => "agent_provider_status",
            Event::AgentRateLimited { .. } => "agent_rate_limited",
            Event::AgentTurnBudgetReset { .. } => "agent_turn_budget_reset",
            Event::AgentTurnBudgetExhausted { .. } => "agent_turn_budget_exhausted",
            Event::Lagged { .. } => "lagged",
            Event::SessionList { .. } => "session_list",
            Event::SessionChanged { .. } => "session_changed",
        }
    }
}

/// Server → client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Welcome {
        session_id: String,
        pid: u32,
        version: String,
        /// Current session plan (if any). Sent on welcome so a fresh
        /// client paints the plan tab without a round-trip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<crate::plans::Plan>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        plan_warnings: Vec<crate::plans::PlanWarning>,
        /// Current workspace backlog (if any).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backlog: Option<crate::backlog::Backlog>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backlog_warnings: Vec<crate::backlog::BacklogWarning>,
        /// Latest prompt occupancy and context rollover policy.
        #[serde(default)]
        context: crate::agent::reducer::ContextStatus,
    },
    /// Header for an accepted V1 session-log replay.
    SessionLogHeader {
        header: crate::fs::session_log::LogHeader,
    },
    SessionRecord {
        session_id: String,
        record: Box<Record>,
    },
    /// Accepted replay boundary. Live records follow this event.
    SessionReplayComplete {
        session_id: String,
        through_seq: u64,
        replayed: usize,
    },
    /// Subscription was rejected before replaying any records.
    SessionReplayRejected {
        session_id: String,
        after_seq: Option<u64>,
        reason: String,
    },
    Pong,
    Status {
        pid: u32,
        session_id: String,
        uptime_ms: u64,
        clients: usize,
        entries_in_session: usize,
        #[serde(default)]
        context: crate::agent::reducer::ContextStatus,
    },
    /// Latest prompt occupancy and context rollover policy.
    ContextStatus {
        context: crate::agent::reducer::ContextStatus,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op: Option<String>,
    },
    /// Live stdout chunk from a running cell. Not persisted; the on-disk
    /// envelope on `cell_exec` carries the fully-joined stdout.
    CellStdout {
        cell_id: String,
        chunk: String,
    },
    /// Live stderr chunk. Same persistence semantics as `CellStdout`.
    CellStderr {
        cell_id: String,
        chunk: String,
    },
    /// Live stdout chunk from a running `script_run`. Not persisted;
    /// the `script_exec` journal entry carries the (capped) joined
    /// stdout.
    ScriptStdout {
        script_id: String,
        chunk: String,
    },
    /// Live stderr chunk from a `script_run`. Same persistence
    /// semantics as `ScriptStdout`.
    ScriptStderr {
        script_id: String,
        chunk: String,
    },
    /// Live token delta from the agent. Not persisted; the on-disk
    /// `agent_text` entry carries the joined text.
    AgentToken {
        delta: String,
    },
    /// Debug: the full provider request about to be sent. Not persisted.
    AgentProviderRequest {
        turn: u32,
        attempt: u32,
        model: String,
        system: String,
        messages: serde_json::Value,
        tools: serde_json::Value,
    },
    /// Debug: the provider's response (joined text + tool uses + usage).
    AgentProviderResponse {
        turn: u32,
        attempt: u32,
        duration_ms: u64,
        text: String,
        tool_uses: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation_input_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A tool wants to do something requiring approval. The UI should
    /// surface a card with the request and post `Op::ApprovePermission`
    /// when the user decides. Not persisted (the `permission_request`
    /// journal entry is the durable record).
    PermissionPending {
        request_id: String,
        tool: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
        /// True for plan approvals (`plan.create` / `plan.finish`). Clients
        /// render the plan modal with Approve / Deny / Edit and reply with
        /// `Op::ApprovePlan` instead of the generic permission card.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        plan: bool,
        /// Raw `plan.md` markdown to seed the editor, present only when
        /// `plan` is true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_markdown: Option<String>,
    },
    /// A pending permission was resolved (by any client). UIs use this to
    /// drop their pending card.
    PermissionResolved {
        request_id: String,
        decision: PermissionDecision,
    },
    /// Broadcast after `Op::SetAutonomy` updates the session level.
    AutonomyChanged {
        level: String,
    },
    /// The session plan was (re)written. The full `Plan` is broadcast so
    /// new clients (or a refreshed UI) can render without re-reading the
    /// file. Warnings come from the lenient parser.
    PlanUpdated {
        plan: crate::plans::Plan,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<crate::plans::PlanWarning>,
    },
    /// The workspace backlog was (re)written. Full snapshot broadcast.
    BacklogUpdated {
        backlog: crate::backlog::Backlog,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<crate::backlog::BacklogWarning>,
    },
    /// Result of the startup credential/model probe (see
    /// `design/19-provider-validation.md`). `configured=false` means
    /// no provider credentials were set at boot. `ok=false` means the
    /// probe didn't return `Ok`; this covers both Permanent failures
    /// (where the agent is genuinely disabled) and Transient failures
    /// (timeout / 5xx / 429 — the provider stays alive and `AgentRun`
    /// still works). UIs that want a hard "agent disabled" indicator
    /// must key off `disabled`, not `!ok`.
    AgentProviderStatus {
        configured: bool,
        ok: bool,
        #[serde(default)]
        disabled: bool,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The agent run stopped on a provider rate/usage limit that won't
    /// lift soon. Ephemeral banner material; the durable record arrives
    /// as an agent-sourced journal `error` entry.
    AgentRateLimited {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
    /// The agent's per-window iteration budget was exhausted and the
    /// loop soft-reset. See `design/22-turn-budget.md`. Not an error;
    /// UIs should render it as a neutral status badge.
    AgentTurnBudgetReset {
        iterations_used: u32,
        resets_remaining: u32,
    },
    /// The agent loop ran out of budget windows and stopped. Not an
    /// error; the run terminated cleanly because the configured budget
    /// was fully spent.
    AgentTurnBudgetExhausted {
        total_iterations: u32,
        resets_used: u32,
    },
    /// The client fell behind the server's broadcast and dropped frames.
    /// `stream` is `"journal"` for missed journal entries (caller should
    /// re-`Subscribe { after_seq: last_seen_seq }`) or `"live"` for missed
    /// non-persisted live events (no replay available — journal entries
    /// will follow with the durable record). `skipped` is how many
    /// frames were lost.
    Lagged {
        stream: String,
        skipped: u64,
    },
    /// Reply to `Op::SessionList`: every session on disk, most recently
    /// active first, plus which one is currently active. See `design/25`.
    SessionList {
        current: String,
        sessions: Vec<crate::fs::session::SessionMeta>,
    },
    /// The daemon swapped its active session (via `Op::SessionSwitch`).
    /// Broadcast to every client — each must clear local transcript state
    /// and re-bootstrap (`hello` + `subscribe`). See `design/25`.
    SessionChanged {
        session_id: String,
    },
}

/// Transcribe an in-process [`LiveEvent`](crate::core::session::LiveEvent)
/// into its wire [`Event`]. The two enums are intentionally structurally
/// identical for the live-event subset; this is the single point that maps
/// between them so the transport loop stays a one-liner.
impl From<crate::core::session::LiveEvent> for Event {
    fn from(ev: crate::core::session::LiveEvent) -> Self {
        use crate::core::session::LiveEvent as L;
        match ev {
            L::ContextStatus { context } => Event::ContextStatus { context },
            L::CellStdout { cell_id, chunk } => Event::CellStdout { cell_id, chunk },
            L::CellStderr { cell_id, chunk } => Event::CellStderr { cell_id, chunk },
            L::ScriptStdout { script_id, chunk } => Event::ScriptStdout { script_id, chunk },
            L::ScriptStderr { script_id, chunk } => Event::ScriptStderr { script_id, chunk },
            L::AgentToken { delta } => Event::AgentToken { delta },
            L::AgentProviderRequest {
                turn,
                attempt,
                model,
                system,
                messages,
                tools,
            } => Event::AgentProviderRequest {
                turn,
                attempt,
                model,
                system,
                messages,
                tools,
            },
            L::AgentProviderResponse {
                turn,
                attempt,
                duration_ms,
                text,
                tool_uses,
                input_tokens,
                output_tokens,
                cache_creation_input_tokens,
                cache_read_input_tokens,
                stop_reason,
                error,
            } => Event::AgentProviderResponse {
                turn,
                attempt,
                duration_ms,
                text,
                tool_uses,
                input_tokens,
                output_tokens,
                cache_creation_input_tokens,
                cache_read_input_tokens,
                stop_reason,
                error,
            },
            L::PermissionPending {
                request_id,
                tool,
                scope,
                rationale,
                plan,
                plan_markdown,
            } => Event::PermissionPending {
                request_id,
                tool,
                scope,
                rationale,
                plan,
                plan_markdown,
            },
            L::PermissionResolved {
                request_id,
                decision,
            } => Event::PermissionResolved {
                request_id,
                decision,
            },
            L::AutonomyChanged { level } => Event::AutonomyChanged { level },
            L::PlanUpdated { plan, warnings } => Event::PlanUpdated { plan, warnings },
            L::BacklogUpdated { backlog, warnings } => Event::BacklogUpdated { backlog, warnings },
            L::AgentProviderStatus {
                configured,
                ok,
                disabled,
                model,
                error,
            } => Event::AgentProviderStatus {
                configured,
                ok,
                disabled,
                model,
                error,
            },
            L::AgentRateLimited {
                message,
                resets_at,
                retry_after_secs,
            } => Event::AgentRateLimited {
                message,
                resets_at,
                retry_after_secs,
            },
            L::AgentTurnBudgetReset {
                iterations_used,
                resets_remaining,
            } => Event::AgentTurnBudgetReset {
                iterations_used,
                resets_remaining,
            },
            L::AgentTurnBudgetExhausted {
                total_iterations,
                resets_used,
            } => Event::AgentTurnBudgetExhausted {
                total_iterations,
                resets_used,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_roundtrip() {
        let cases: Vec<Op> = vec![
            Op::Hello {
                client: Some("cli".into()),
            },
            Op::Subscribe {
                session_id: "019...".into(),
                after_seq: None,
            },
            Op::Subscribe {
                session_id: "019...".into(),
                after_seq: Some(41),
            },
            Op::Append {
                entry: Box::new(AuditEvent::UserIntent { text: "hi".into() }),
            },
            Op::Ping,
            Op::Status,
            Op::ApprovePlan {
                request_id: "r1".into(),
                action: PlanApprovalAction::Approve,
            },
            Op::ApprovePlan {
                request_id: "r2".into(),
                action: PlanApprovalAction::Deny,
            },
            Op::EditPlan {
                request_id: "r3".into(),
                content: "# Plan\n".into(),
            },
            Op::KernelReset,
            Op::SessionList,
            Op::SessionSwitch { session: None },
            Op::SessionSwitch {
                session: Some("2026-06-10-091422-calm-river".into()),
            },
        ];
        for op in cases {
            let s = serde_json::to_string(&op).unwrap();
            let parsed: Op = serde_json::from_str(&s).unwrap();
            assert_eq!(parsed, op);
        }
    }

    #[test]
    fn session_switch_none_omits_field_on_wire() {
        let s = serde_json::to_string(&Op::SessionSwitch { session: None }).unwrap();
        assert_eq!(s, r#"{"op":"session_switch"}"#, "got {s}");
        // And a payload without the field parses back to None.
        let parsed: Op = serde_json::from_str(r#"{"op":"session_switch"}"#).unwrap();
        assert_eq!(parsed, Op::SessionSwitch { session: None });
    }

    #[test]
    fn session_events_roundtrip() {
        let cases: Vec<Event> = vec![
            Event::SessionChanged {
                session_id: "2026-06-10-091422-calm-river".into(),
            },
            Event::SessionList {
                current: "2026-06-10-091422-calm-river".into(),
                sessions: vec![crate::fs::session::SessionMeta {
                    id: "2026-06-10-091422-calm-river".into(),
                    last_active: Some("2026-06-10T09:14:22Z".into()),
                    entries: 87,
                    title: Some("fit a baseline".into()),
                }],
            },
        ];
        for ev in cases {
            let s = serde_json::to_string(&ev).unwrap();
            let parsed: Event = serde_json::from_str(&s).unwrap();
            assert_eq!(parsed, ev);
        }
    }

    #[test]
    fn agent_rate_limited_wire_shape() {
        let ev = Event::AgentRateLimited {
            message: "usage limit reached — resets 2026-07-09 13:33 UTC (in 29d 11h)".into(),
            resets_at: Some(1_783_589_599),
            retry_after_secs: None,
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(s.contains(r#""event":"agent_rate_limited""#), "{s}");
        assert!(s.contains(r#""resets_at":1783589599"#), "{s}");
        // Absent options stay off the wire.
        assert!(!s.contains("retry_after_secs"), "{s}");
        let parsed: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, ev);
    }

    #[test]
    fn approve_plan_accepts_flat_action_string() {
        // The wire shape clients send: `action` is a bare string, not a
        // nested object. Guards against re-introducing an internal tag.
        let json = r#"{"op":"approve_plan","request_id":"r1","action":"approve"}"#;
        let op: Op = serde_json::from_str(json).unwrap();
        assert_eq!(
            op,
            Op::ApprovePlan {
                request_id: "r1".into(),
                action: PlanApprovalAction::Approve,
            }
        );

        let denied = r#"{"op":"approve_plan","request_id":"r2","action":"deny"}"#;
        let op: Op = serde_json::from_str(denied).unwrap();
        assert_eq!(
            op,
            Op::ApprovePlan {
                request_id: "r2".into(),
                action: PlanApprovalAction::Deny,
            }
        );

        // And serialization stays flat.
        let s = serde_json::to_string(&Op::ApprovePlan {
            request_id: "r1".into(),
            action: PlanApprovalAction::Approve,
        })
        .unwrap();
        assert!(s.contains("\"action\":\"approve\""), "got {s}");
    }

    #[test]
    fn permission_pending_plan_fields_roundtrip() {
        let ev = Event::PermissionPending {
            request_id: "r1".into(),
            tool: "plan.create".into(),
            scope: "goal".into(),
            rationale: None,
            plan: true,
            plan_markdown: Some("# Plan\n".into()),
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(s.contains("\"plan\":true"), "got {s}");
        let parsed: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, ev);
    }

    #[test]
    fn permission_pending_omits_plan_fields_for_tools() {
        // Non-plan approvals skip the plan-only fields entirely.
        let ev = Event::PermissionPending {
            request_id: "r1".into(),
            tool: "file_delete".into(),
            scope: "x.py".into(),
            rationale: None,
            plan: false,
            plan_markdown: None,
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(!s.contains("plan_markdown"), "got {s}");
        assert!(!s.contains("\"plan\""), "got {s}");
    }

    #[test]
    fn event_roundtrip() {
        let cases: Vec<Event> = vec![
            Event::Welcome {
                session_id: "s".into(),
                pid: 1,
                version: "0.0.1".into(),
                plan: None,
                plan_warnings: Vec::new(),
                backlog: None,
                backlog_warnings: Vec::new(),
                context: crate::agent::reducer::ContextStatus::default(),
            },
            Event::SessionReplayComplete {
                session_id: "s".into(),
                through_seq: 0,
                replayed: 0,
            },
            Event::Pong,
            Event::Status {
                pid: 2,
                session_id: "s".into(),
                uptime_ms: 1234,
                clients: 1,
                entries_in_session: 0,
                context: crate::agent::reducer::ContextStatus::default(),
            },
            Event::Error {
                message: "x".into(),
                op: Some("append".into()),
            },
        ];
        for ev in cases {
            let s = serde_json::to_string(&ev).unwrap();
            let parsed: Event = serde_json::from_str(&s).unwrap();
            assert_eq!(parsed, ev);
        }
    }

    #[test]
    fn op_uses_op_discriminator() {
        let s = serde_json::to_string(&Op::Ping).unwrap();
        assert!(s.contains("\"op\":\"ping\""), "got {s}");
    }

    #[test]
    fn subscribe_uses_sequence_cursor_and_rejects_legacy_from() {
        let op: Op =
            serde_json::from_str(r#"{"op":"subscribe","session_id":"s","after_seq":41}"#).unwrap();
        assert_eq!(
            op,
            Op::Subscribe {
                session_id: "s".into(),
                after_seq: Some(41),
            }
        );

        assert!(serde_json::from_str::<Op>(
            r#"{"op":"subscribe","session_id":"s","from":"01J..."}"#
        )
        .is_err());
    }

    #[test]
    fn event_uses_event_discriminator() {
        let s = serde_json::to_string(&Event::Pong).unwrap();
        assert!(s.contains("\"event\":\"pong\""), "got {s}");
    }

    #[test]
    fn context_status_roundtrips_and_old_welcome_defaults_it() {
        let context = crate::agent::reducer::ContextStatus::new(
            "openrouter/openai/gpt-5.6",
            Some(crate::agent::reducer::ContextUsage {
                observed_tokens: 12_000,
                effective_limit: 1_031_568,
                estimated: true,
            }),
            true,
        );
        let event = Event::ContextStatus {
            context: context.clone(),
        };
        let wire = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&wire).unwrap(), event);

        let old = r#"{"event":"welcome","session_id":"s","pid":1,"version":"0.0.1"}"#;
        let parsed: Event = serde_json::from_str(old).unwrap();
        assert!(
            matches!(parsed, Event::Welcome { context: parsed_context, .. } if parsed_context == crate::agent::reducer::ContextStatus::default())
        );
    }

    #[test]
    fn lagged_event_roundtrips() {
        let ev = Event::Lagged {
            stream: "journal".into(),
            skipped: 17,
        };
        let s = serde_json::to_string(&ev).unwrap();
        assert!(s.contains("\"event\":\"lagged\""), "got {s}");
        assert!(s.contains("\"stream\":\"journal\""), "got {s}");
        assert!(s.contains("\"skipped\":17"), "got {s}");
        let parsed: Event = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, ev);
    }
}
