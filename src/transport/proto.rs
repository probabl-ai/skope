//! Wire types for the daemon's WebSocket protocol.
//!
//! Subset of `design/03-transport.md` sufficient for the v0 daemon:
//! `hello`, `subscribe`, `append`, `ping`, `status`.

use serde::{Deserialize, Serialize};

use crate::fs::notebook::{Entry, EntryKind, PermissionDecisionKind};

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
            Op::SetAutonomy { .. } => "set_autonomy",
        }
    }
}

/// Client → server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Optional handshake; server replies with `Event::Welcome`.
    Hello {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
    },
    /// Replay the notebook (optionally from a known entry id) and subscribe
    /// to future entries. `from` is exclusive: replay starts after that id.
    Subscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Append a developer-supplied entry. Dev/debug escape hatch while the
    /// agent is not yet emitting entries on the user's behalf.
    Append { entry: Box<EntryKind> },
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
        decision: PermissionDecisionKind,
    },
    /// Change the session autonomy level (`"L2"` or `"L3"`).
    SetAutonomy { level: String },
}

fn default_language() -> String {
    "python".into()
}

impl Event {
    /// Stable wire-name for the variant.
    pub fn name(&self) -> &'static str {
        match self {
            Event::Welcome { .. } => "welcome",
            Event::NotebookEntry { .. } => "notebook_entry",
            Event::Subscribed { .. } => "subscribed",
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
            Event::AgentTurnBudgetReset { .. } => "agent_turn_budget_reset",
            Event::AgentTurnBudgetExhausted { .. } => "agent_turn_budget_exhausted",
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
    },
    NotebookEntry {
        entry: Box<Entry>,
    },
    Subscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        replayed: usize,
    },
    Pong,
    Status {
        pid: u32,
        session_id: String,
        uptime_ms: u64,
        clients: usize,
        entries_in_session: usize,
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
    /// the `script_exec` notebook entry carries the (capped) joined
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
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A tool wants to do something requiring approval. The UI should
    /// surface a card with the request and post `Op::ApprovePermission`
    /// when the user decides. Not persisted (the `permission_request`
    /// notebook entry is the durable record).
    PermissionPending {
        request_id: String,
        tool: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    /// A pending permission was resolved (by any client). UIs use this to
    /// drop their pending card.
    PermissionResolved {
        request_id: String,
        decision: PermissionDecisionKind,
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
    /// no `ANTHROPIC_API_KEY` was set at boot. When `configured=true`,
    /// `ok=false` means the probe failed and the agent has been
    /// disabled for this session; the `error` string carries the
    /// reason for the UI to display.
    AgentProviderStatus {
        configured: bool,
        ok: bool,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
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
            Op::Subscribe { from: None },
            Op::Subscribe {
                from: Some("01J...".into()),
            },
            Op::Append {
                entry: Box::new(EntryKind::UserIntent { text: "hi".into() }),
            },
            Op::Ping,
            Op::Status,
        ];
        for op in cases {
            let s = serde_json::to_string(&op).unwrap();
            let parsed: Op = serde_json::from_str(&s).unwrap();
            assert_eq!(parsed, op);
        }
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
            },
            Event::Subscribed {
                from: None,
                replayed: 0,
            },
            Event::Pong,
            Event::Status {
                pid: 2,
                session_id: "s".into(),
                uptime_ms: 1234,
                clients: 1,
                entries_in_session: 0,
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
    fn event_uses_event_discriminator() {
        let s = serde_json::to_string(&Event::Pong).unwrap();
        assert!(s.contains("\"event\":\"pong\""), "got {s}");
    }
}
