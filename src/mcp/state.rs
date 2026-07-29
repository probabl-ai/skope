//! The bridge's shared state: what the daemon is doing, folded from the
//! `Event` stream by the pump and read by every tool.
//!
//! One owner (the pump) writes; tool calls read and wait for changes. The
//! journal is the source of truth, so this is a projection that any replay
//! rebuilds — never a second copy of the truth. See `design/29-mcp-simple.md`
//! § *What this costs in the bridge*.

use crate::fs::journal::{CellStatus, Entry, EntryKind, ScriptStatus};
use crate::plans::Plan;

use super::envelope::{
    plan_view, truncate, CellChange, Envelope, ErrorInfo, FileChange, Gate, Since, State,
};

/// Lines of a failed execution's output attached to `since.errors[]`.
const FAILURE_TAIL_LINES: usize = 20;
/// Cap on a narration line.
const NOTE_CHARS: usize = 200;

/// Where the run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Run {
    #[default]
    Idle,
    /// A run is in flight. Set optimistically by the advancing tools and
    /// cleared by the pump when a terminal entry lands.
    Running,
    /// Parked on a gate; `gate` holds it.
    Gated,
}

#[derive(Debug, Default)]
pub struct Shared {
    pub session_id: String,
    pub cursor: Option<String>,
    pub plan: Option<Plan>,
    pub autonomy: String,
    pub provider_disabled: bool,
    pub run: Run,
    pub gate: Option<Gate>,
    pub since: Since,
    pub note: Option<String>,
    /// The agent's last text, promoted to `summary` when the run ends.
    pub last_text: Option<String>,
    /// Set when a run ends; delivered once, in the next envelope.
    pub summary: Option<String>,
    /// A daemon refusal of an op we sent (`Event::Error` with an `op`).
    /// Delivered once, as a tool error.
    pub op_error: Option<String>,
    /// How many tool calls are currently waiting. The pump only raises an
    /// elicitation when nobody is waiting — otherwise the waiting call
    /// already delivers the gate and a dialog would double-ask.
    pub waiters: usize,
    /// Bumped on every plan the daemon broadcasts. `skope_resolve edit` waits
    /// for this to move rather than comparing rendered text, which round-trips
    /// through the markdown writer and need not come back byte-identical.
    pub plan_updates: u64,
}

impl Shared {
    /// The reply to a waiting call: no `plan.markdown`, because a wait may
    /// return many times over a run and the text does not change per call.
    pub fn checkpoint(&mut self) -> Envelope {
        self.envelope(false)
    }

    /// The reply to `skope_status`: everything readable, including the full
    /// `plan.md`.
    pub fn snapshot(&mut self) -> Envelope {
        self.envelope(true)
    }

    /// Consumes the one-shot fields (`since`, `summary`) so each is delivered
    /// exactly once, which is what makes `since` a delta.
    fn envelope(&mut self, markdown: bool) -> Envelope {
        Envelope {
            state: match self.run {
                Run::Idle => State::Idle,
                Run::Running => State::Running,
                Run::Gated => State::Gate,
            },
            cursor: self.cursor.clone().unwrap_or_default(),
            note: self.note.clone(),
            summary: self.summary.take(),
            plan: plan_view(self.plan.as_ref(), markdown),
            gate: self.gate.clone(),
            since: std::mem::take(&mut self.since),
        }
    }

    /// Record a fresh plan from the daemon.
    pub fn set_plan(&mut self, plan: Plan) {
        self.plan = Some(plan);
        self.plan_updates += 1;
    }

    /// Reset everything the journal owns. Used on a session switch, where
    /// the daemon tells us the whole transcript changed underneath us.
    pub fn reset_for_new_session(&mut self) {
        self.cursor = None;
        self.plan = None;
        self.gate = None;
        self.since = Since::default();
        self.note = None;
        self.last_text = None;
        self.summary = None;
        self.run = Run::Idle;
    }

    /// Fold an entry that just happened: its work counts toward the delta the
    /// next envelope reports.
    pub fn fold_live(&mut self, entry: &Entry) {
        self.fold(entry, true)
    }

    /// Fold an entry from the replay that rebuilds state on (re)connect. It is
    /// history, not news, so it must not become a delta.
    pub fn fold_replay(&mut self, entry: &Entry) {
        self.fold(entry, false)
    }

    fn fold(&mut self, entry: &Entry, live: bool) {
        self.cursor = Some(entry.id.clone());
        match &entry.kind {
            EntryKind::UserIntent { .. } => {
                // A run opened. On replay this is how we learn a run was in
                // flight when the previous bridge died.
                self.run = Run::Running;
            }
            EntryKind::AgentText { text } => {
                self.last_text = Some(text.clone());
                self.note = Some(truncate(text, NOTE_CHARS));
            }
            EntryKind::AgentTurn { .. } => {
                // Appended exactly once per run, on every termination path.
                self.run = Run::Idle;
                self.gate = None;
                self.summary = self.last_text.take();
                self.note = Some("run finished".into());
            }
            EntryKind::AutonomyChanged { to, .. } => self.autonomy = to.clone(),
            EntryKind::PermissionRequest {
                request_id,
                tool,
                scope,
                rationale,
            } => {
                // The durable twin of `Event::PermissionPending`, folded on
                // both paths: on replay it is how a gate left pending by an
                // earlier bridge comes back, and live it is the fallback if
                // the live event was dropped (live events are never replayed
                // — only journal entries are). Whichever arrives first wins;
                // the other is the same gate.
                self.gate = Some(Gate::new(
                    request_id.clone(),
                    tool.clone(),
                    scope.clone(),
                    rationale.clone(),
                    self.plan.as_ref().map(crate::plans::render),
                ));
                self.run = Run::Gated;
            }
            EntryKind::PermissionDecision { request_id, .. } => {
                if self.gate.as_ref().map(|g| g.request_id.as_str()) == Some(request_id.as_str()) {
                    self.gate = None;
                    self.run = Run::Running;
                }
            }
            EntryKind::CellExec {
                cell_id, envelope, ..
            } => {
                let ok = envelope.status == CellStatus::Ok;
                if live {
                    self.since.cells.push(CellChange {
                        id: cell_id.clone(),
                        ok,
                    });
                    if !ok {
                        self.since.errors.push(ErrorInfo::with_tail(
                            format!("cell {cell_id} failed"),
                            cell_id,
                            failure_tail(&envelope.stderr, &envelope.stdout),
                        ));
                    }
                }
            }
            EntryKind::ScriptExec {
                script_id,
                path,
                envelope,
                ..
            } => {
                let ok = envelope.status == ScriptStatus::Ok;
                if live {
                    self.since.cells.push(CellChange {
                        id: script_id.clone(),
                        ok,
                    });
                    if !ok {
                        self.since.errors.push(ErrorInfo::with_tail(
                            format!("{path} failed (exit {:?})", envelope.exit_code),
                            script_id,
                            failure_tail(&envelope.stderr, &envelope.stdout),
                        ));
                    }
                }
            }
            EntryKind::Error { message, source } => {
                if source.as_deref() == Some("agent") {
                    self.run = Run::Idle;
                    self.gate = None;
                    self.note = Some(truncate(message, NOTE_CHARS));
                }
                if live {
                    self.since.errors.push(ErrorInfo::message(message.clone()));
                }
            }
            EntryKind::DoomLoop { tool, repeats, .. } if live => {
                self.since.errors.push(ErrorInfo::message(format!(
                    "doom loop: {tool} repeated {repeats}×"
                )));
            }
            EntryKind::GitCommitFailed { reason, .. } if live => {
                self.since
                    .errors
                    .push(ErrorInfo::message(format!("commit failed: {reason}")));
            }
            kind @ (EntryKind::FileCreated { .. }
            | EntryKind::FileEdited { .. }
            | EntryKind::FileDeleted { .. }
            | EntryKind::FileMoved { .. }
            | EntryKind::FileAuthored { .. })
                if live =>
            {
                if let Some(change) = file_change(kind) {
                    self.since.files.push(change);
                }
            }
            // Everything else is journal detail the host has no decision to
            // make about: reads, globs, greps, plan bookkeeping, kernel
            // restarts, token accounting.
            _ => {}
        }
    }
}

/// Stderr if it has anything, else stdout — the tail a human would look at
/// first.
fn failure_tail(stderr: &str, stdout: &str) -> String {
    let src = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    super::envelope::tail_lines(src, FAILURE_TAIL_LINES)
}

/// The file-mutation entries, projected into the delta.
fn file_change(kind: &EntryKind) -> Option<FileChange> {
    Some(match kind {
        EntryKind::FileCreated {
            path, lines_added, ..
        } => FileChange {
            path: path.clone(),
            op: "create",
            to: None,
            added: *lines_added,
            removed: 0,
        },
        EntryKind::FileEdited {
            path,
            lines_added,
            lines_removed,
            ..
        } => FileChange {
            path: path.clone(),
            op: "edit",
            to: None,
            added: *lines_added,
            removed: *lines_removed,
        },
        EntryKind::FileDeleted {
            path,
            lines_removed,
            ..
        } => FileChange {
            path: path.clone(),
            op: "delete",
            to: None,
            added: 0,
            removed: *lines_removed,
        },
        EntryKind::FileMoved { from, to, .. } => FileChange {
            path: from.clone(),
            op: "move",
            to: Some(to.clone()),
            added: 0,
            removed: 0,
        },
        EntryKind::FileAuthored { path, .. } => FileChange {
            path: path.clone(),
            op: "author",
            to: None,
            added: 0,
            removed: 0,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::journal::{CellEnvelope, Entry};

    fn entry(kind: EntryKind) -> Entry {
        Entry::new(kind).expect("build entry")
    }

    fn agent_turn() -> EntryKind {
        EntryKind::AgentTurn {
            model: "test".into(),
            input_tokens: None,
            output_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            duration_ms: 10,
            stop_reason: Some("end_turn".into()),
            tool_calls: Some(2),
            tool_errors: None,
        }
    }

    fn cell(id: &str, status: CellStatus, stderr: &str) -> EntryKind {
        EntryKind::CellExec {
            cell_id: id.into(),
            language: "python".into(),
            code: "1/0".into(),
            envelope: Box::new(CellEnvelope {
                status,
                stdout: "loading data\n".into(),
                stderr: stderr.into(),
                duration_ms: Some(3),
                result: None,
                introspection: None,
                displays: Vec::new(),
            }),
        }
    }

    #[test]
    fn a_run_opens_on_intent_and_closes_on_agent_turn() {
        let mut s = Shared::default();
        s.fold(&entry(EntryKind::UserIntent { text: "go".into() }), true);
        assert_eq!(s.run, Run::Running);

        s.fold(
            &entry(EntryKind::AgentText {
                text: "found it".into(),
            }),
            true,
        );
        s.fold(&entry(agent_turn()), true);
        assert_eq!(s.run, Run::Idle);
        // The agent's last text becomes the run summary, exactly once.
        let mut e = s.envelope(false);
        assert_eq!(e.summary.as_deref(), Some("found it"));
        e = s.envelope(false);
        assert!(e.summary.is_none(), "summary must not repeat");
    }

    #[test]
    fn a_failing_cell_brings_its_own_tail() {
        let mut s = Shared::default();
        s.fold(
            &entry(cell(
                "01JB",
                CellStatus::Error,
                "Traceback\nZeroDivisionError\n",
            )),
            true,
        );

        let e = s.envelope(false);
        assert_eq!(e.since.cells.len(), 1);
        assert!(!e.since.cells[0].ok);
        assert_eq!(e.since.errors.len(), 1);
        let err = &e.since.errors[0];
        assert_eq!(err.id.as_deref(), Some("01JB"));
        assert!(err
            .tail
            .as_deref()
            .unwrap_or_default()
            .contains("ZeroDivisionError"));
    }

    #[test]
    fn a_passing_cell_carries_no_error_and_no_body() {
        let mut s = Shared::default();
        s.fold(&entry(cell("01JC", CellStatus::Ok, "")), true);
        let e = s.envelope(false);
        assert!(e.since.cells[0].ok);
        assert!(e.since.errors.is_empty());
    }

    #[test]
    fn since_is_a_delta_and_drains_on_delivery() {
        let mut s = Shared::default();
        s.fold(
            &entry(EntryKind::FileCreated {
                path: "experiments/01.py".into(),
                bytes_written: 10,
                snapshot_step: "s".into(),
                lines_added: 40,
                rationale: None,
            }),
            true,
        );
        let first = s.envelope(false);
        assert_eq!(first.since.files.len(), 1);
        assert_eq!(first.since.files[0].added, 40);

        let second = s.envelope(false);
        assert!(second.since.is_empty(), "delta must not repeat");
    }

    #[test]
    fn replay_recovers_a_gate_left_pending() {
        let mut s = Shared::default();
        s.fold(&entry(EntryKind::UserIntent { text: "go".into() }), false);
        s.fold(
            &entry(EntryKind::PermissionRequest {
                request_id: "r1".into(),
                tool: "plan.create".into(),
                scope: String::new(),
                rationale: Some("4 steps".into()),
            }),
            false,
        );
        assert_eq!(s.run, Run::Gated);
        assert_eq!(
            s.gate.as_ref().map(|g| g.tool.as_str()),
            Some("plan.create")
        );

        // …and forgets it once the decision is in the journal.
        s.fold(
            &entry(EntryKind::PermissionDecision {
                request_id: "r1".into(),
                tool: "plan.create".into(),
                scope: String::new(),
                decision: crate::fs::journal::PermissionDecisionKind::AllowOnce,
                actor: "user".into(),
            }),
            false,
        );
        assert!(s.gate.is_none());
        assert_eq!(s.run, Run::Running);
    }

    #[test]
    fn replay_does_not_report_history_as_a_delta() {
        let mut s = Shared::default();
        s.fold(&entry(cell("01JB", CellStatus::Error, "boom")), false);
        assert!(s.since.is_empty(), "replay must not fabricate a delta");
    }

    #[test]
    fn an_agent_error_ends_the_run() {
        let mut s = Shared::default();
        s.fold(&entry(EntryKind::UserIntent { text: "go".into() }), true);
        s.fold(
            &entry(EntryKind::Error {
                message: "provider 500".into(),
                source: Some("agent".into()),
            }),
            true,
        );
        assert_eq!(s.run, Run::Idle);
        let e = s.envelope(false);
        assert_eq!(e.since.errors.len(), 1);
        assert_eq!(e.note.as_deref(), Some("provider 500"));
    }
}
