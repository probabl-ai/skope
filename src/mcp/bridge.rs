//! The bridge: a long-lived client that speaks skope's `Op`/`Event`
//! protocol on one side and exposes MCP tool methods on the other.
//!
//! It holds the WebSocket plus a live `Op::Subscribe`, mirrors the
//! journal in memory (the read tools serve from it), and implements the
//! one primitive every advancing tool is built on — *advance to next
//! checkpoint*: send one `Op`, fold the `Event` stream until a terminal
//! condition, return one [`Outcome`]. See `design/26-mcp-bridge.md`.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use crate::fs::journal::{
    CellStatus, Entry, EntryKind, GitCommitOutcome, PermissionDecisionKind, ScriptStatus,
};
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::plans::Plan;
use crate::snapshots::Snapshots;
use crate::transport::proto::{Event, Op, PlanApprovalAction};
use crate::tui::{connect, ConnectTarget, Connection};

use super::envelope::{
    plan_progress_line, CellChange, ChangedIndex, CommitRef, FileChange, GateInfo, Outcome,
};

/// Where the run is, as the bridge tracks it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunState {
    /// No run in flight, no gate pending.
    Idle,
    /// Suspended at a gate awaiting `skope_resolve`.
    Gated,
}

pub struct Bridge {
    conn: Connection,
    target: ConnectTarget,
    workspace: PathBuf,

    /// Filled from `Welcome`. Needed to resolve snapshots for diffs.
    session_id: String,
    /// Full in-memory mirror of the journal — the read tools serve from
    /// this. Rebuilt by replay on every (re)connect.
    entries: Vec<Entry>,
    /// Subscribe cursor: id of the last journal entry we folded.
    since_id: Option<String>,
    /// Latest full plan (from `Welcome` / `PlanUpdated`).
    plan: Option<Plan>,
    autonomy: String,
    provider_disabled: bool,

    run_state: RunState,
    pending_gate: Option<GateInfo>,
}

impl Bridge {
    /// Wrap a freshly-connected socket. Call [`prime`](Self::prime) next
    /// to drain the replay and rebuild state before serving tools.
    pub fn new(conn: Connection, target: ConnectTarget, workspace: PathBuf) -> Self {
        Self {
            conn,
            target,
            workspace,
            session_id: String::new(),
            entries: Vec::new(),
            since_id: None,
            plan: None,
            autonomy: "L2".into(),
            provider_disabled: false,
            run_state: RunState::Idle,
            pending_gate: None,
        }
    }

    /// Send `Hello` + `Subscribe { from: None }` and fold the full replay
    /// until the `Subscribed` ack, rebuilding the mirror, plan, autonomy,
    /// and any gate left pending by an earlier bridge that died mid-gate.
    pub async fn prime(&mut self) -> Result<()> {
        self.send(&Op::Hello {
            client: Some("claude-code".into()),
        })
        .await?;
        self.send(&Op::Subscribe { from: None }).await?;

        loop {
            match self.next_event().await? {
                Event::Welcome {
                    session_id, plan, ..
                } => {
                    self.session_id = session_id;
                    if plan.is_some() {
                        self.plan = plan;
                    }
                }
                Event::Subscribed { .. } => break,
                Event::JournalEntry { entry } => self.absorb_replay(*entry),
                Event::PlanUpdated { plan, .. } => self.plan = Some(plan),
                Event::AgentProviderStatus { disabled, .. } => self.provider_disabled = disabled,
                _ => {}
            }
        }

        // A `PermissionRequest` with no matching `PermissionDecision` in
        // the replay means a gate was pending when the previous bridge
        // (or browser) left. Re-surface it so the host can resolve it.
        self.recover_pending_gate();
        debug!(
            entries = self.entries.len(),
            session = %self.session_id,
            gated = self.pending_gate.is_some(),
            "primed"
        );
        Ok(())
    }

    // --- loop tools ----------------------------------------------------

    /// Start a run: `Op::AgentRun { prompt }`, then drain to the next
    /// checkpoint.
    pub async fn task(&mut self, prompt: String) -> Result<Outcome> {
        if self.run_state == RunState::Gated {
            bail!("a gate is pending — resolve it with skope_resolve before starting a new task");
        }
        if self.provider_disabled {
            bail!("the agent provider is disabled (no/invalid credentials); cannot start a run");
        }
        self.send(&Op::AgentRun { prompt }).await?;
        self.drain().await
    }

    /// Decide the pending gate and continue. The heart of the loop.
    pub async fn resolve(
        &mut self,
        request_id: String,
        decision: &str,
        content: Option<String>,
    ) -> Result<Outcome> {
        let gate = match &self.pending_gate {
            Some(g) => g.clone(),
            None => bail!("no gate is pending"),
        };
        if gate.request_id != request_id {
            bail!(
                "request_id `{request_id}` does not match the pending gate `{}`",
                gate.request_id
            );
        }
        if !gate.allowed_decisions.contains(&decision) {
            bail!(
                "decision `{decision}` not allowed for this {} gate; allowed: {}",
                gate.kind,
                gate.allowed_decisions.join(", ")
            );
        }

        // `edit` is non-terminal: rewrite the plan, keep the approval
        // open, and re-return the same gate with refreshed markdown.
        if decision == "edit" {
            let content = content
                .context("decision `edit` requires `content` (the edited plan.md markdown)")?;
            self.send(&Op::EditPlan {
                request_id: request_id.clone(),
                content: content.clone(),
            })
            .await?;
            self.await_plan_updated().await?;
            let mut refreshed = gate;
            refreshed.plan_markdown = Some(content);
            self.pending_gate = Some(refreshed.clone());
            return Ok(Outcome::gate(
                refreshed,
                self.since_id.clone(),
                ChangedIndex::default().with_plan(self.plan.as_ref()),
            ));
        }

        let op = self.decision_to_op(&gate, &request_id, decision)?;
        self.run_state = RunState::Idle;
        self.pending_gate = None;
        self.send(&op).await?;
        self.drain().await
    }

    /// Cancel the in-flight run; drain to the closing terminal.
    pub async fn cancel(&mut self) -> Result<Outcome> {
        self.send(&Op::AgentCancel).await?;
        self.pending_gate = None;
        self.run_state = RunState::Idle;
        // The cancel unwinds the loop to a closing `AgentTurn`; if that
        // never arrives (e.g. nothing was running) report it cleanly.
        match self.drain().await {
            Ok(mut o) => {
                if o.status != "stopped" {
                    o.reason = Some("cancelled");
                }
                Ok(o)
            }
            Err(e) => Err(e),
        }
    }

    // --- read tools (non-advancing) ------------------------------------

    /// Full cell record: code + stdout + stderr + status. Also resolves
    /// script ids.
    pub fn read_cell(&self, cell_id: &str) -> Result<Value> {
        for entry in self.entries.iter().rev() {
            match &entry.kind {
                EntryKind::CellExec {
                    cell_id: id,
                    language,
                    code,
                    envelope,
                } if id == cell_id => {
                    return Ok(json!({
                        "cell_id": id,
                        "kind": "cell",
                        "language": language,
                        "code": code,
                        "status": cell_status_str(envelope.status),
                        "ok": envelope.status == CellStatus::Ok,
                        "stdout": envelope.stdout,
                        "stderr": envelope.stderr,
                        "duration_ms": envelope.duration_ms,
                        "result": envelope.result,
                    }));
                }
                EntryKind::ScriptExec {
                    script_id,
                    path,
                    envelope,
                    ..
                } if script_id == cell_id => {
                    return Ok(json!({
                        "cell_id": script_id,
                        "kind": "script",
                        "path": path,
                        "status": script_status_str(envelope.status),
                        "ok": envelope.status == ScriptStatus::Ok,
                        "exit_code": envelope.exit_code,
                        "stdout": envelope.stdout,
                        "stderr": envelope.stderr,
                        "duration_ms": envelope.duration_ms,
                    }));
                }
                _ => {}
            }
        }
        bail!("no cell or script with id `{cell_id}` in the journal")
    }

    /// The diff / new-file head for a changed path. Reconstructs the diff
    /// from the pre-state snapshot and the current on-disk bytes.
    pub fn read_change(&self, path: &str) -> Result<Value> {
        for entry in self.entries.iter().rev() {
            match &entry.kind {
                EntryKind::FileAuthored {
                    path: p,
                    diff,
                    rationale,
                } if p == path => {
                    return Ok(json!({
                        "path": p, "op": "author", "diff": diff, "rationale": rationale,
                    }));
                }
                EntryKind::FileCreated {
                    path: p,
                    snapshot_step,
                    lines_added,
                    rationale,
                    ..
                } if p == path => {
                    let diff = self.diff_for(snapshot_step, p, p)?;
                    return Ok(json!({
                        "path": p, "op": "create", "diff": diff,
                        "lines_added": lines_added, "rationale": rationale,
                    }));
                }
                EntryKind::FileEdited {
                    path: p,
                    snapshot_step,
                    lines_added,
                    lines_removed,
                    rationale,
                    ..
                } if p == path => {
                    let diff = self.diff_for(snapshot_step, p, p)?;
                    return Ok(json!({
                        "path": p, "op": "edit", "diff": diff,
                        "lines_added": lines_added, "lines_removed": lines_removed,
                        "rationale": rationale,
                    }));
                }
                EntryKind::FileDeleted {
                    path: p,
                    snapshot_step,
                    lines_removed,
                    rationale,
                    ..
                } if p == path => {
                    let diff = self.diff_for(snapshot_step, p, p)?;
                    return Ok(json!({
                        "path": p, "op": "delete", "diff": diff,
                        "lines_removed": lines_removed, "rationale": rationale,
                    }));
                }
                EntryKind::FileMoved {
                    from,
                    to,
                    dest_snapshot_step,
                    rationale,
                    ..
                } if from == path || to == path => {
                    let diff = self.diff_for(dest_snapshot_step, to, to)?;
                    return Ok(json!({
                        "path": from, "op": "move", "to": to, "diff": diff,
                        "rationale": rationale,
                    }));
                }
                _ => {}
            }
        }
        bail!("no file change for `{path}` in the journal")
    }

    /// Full `plan.md` markdown + parsed steps.
    pub fn get_plan(&self) -> Value {
        match &self.plan {
            Some(plan) => json!({
                "plan": plan,
                "markdown": crate::plans::render(plan),
                "progress": plan_progress_line(plan),
            }),
            None => json!({ "plan": null, "markdown": "", "progress": null }),
        }
    }

    /// The compact index over a wider window (everything after `since`,
    /// exclusive; the whole session if `since` is `None`). Includes git
    /// commit SHAs, which the per-drain index omits.
    pub fn changes(&self, since: Option<&str>) -> Value {
        let start = match since {
            Some(id) => self
                .entries
                .iter()
                .position(|e| e.id == id)
                .map(|p| p + 1)
                .unwrap_or(0),
            None => 0,
        };
        let mut changed = ChangedIndex::default();
        for entry in &self.entries[start..] {
            fold_entry(&entry.kind, &mut changed);
        }
        changed.plan_progress = self.plan.as_ref().map(plan_progress_line);
        json!(changed)
    }

    /// Run state, pending gate, provider/autonomy, plan summary.
    pub fn status(&self) -> Value {
        let state = if self.pending_gate.is_some() {
            "gated"
        } else {
            "idle"
        };
        json!({
            "state": state,
            "session_id": self.session_id,
            "autonomy": self.autonomy,
            "provider_disabled": self.provider_disabled,
            "pending_gate": self.pending_gate,
            "plan_progress": self.plan.as_ref().map(plan_progress_line),
            "journal_entries": self.entries.len(),
            "since_id": self.since_id,
        })
    }

    // --- optional (off the plan loop) ----------------------------------

    /// Run a cell directly on the live kernel and return its envelope.
    pub async fn run_cell(&mut self, code: String) -> Result<Value> {
        if self.run_state == RunState::Gated {
            bail!("a gate is pending — resolve it before running a cell");
        }
        let cell_id = ulid::Ulid::new().to_string();
        self.send(&Op::CellRun {
            cell_id: Some(cell_id.clone()),
            language: "python".into(),
            code,
        })
        .await?;
        // Drain until our cell's `CellExec` lands, folding the mirror.
        loop {
            match self.next_event().await? {
                Event::JournalEntry { entry } => {
                    let is_ours = matches!(&entry.kind, EntryKind::CellExec { cell_id: id, .. } if *id == cell_id);
                    self.absorb(*entry);
                    if is_ours {
                        return self.read_cell(&cell_id);
                    }
                }
                Event::PlanUpdated { plan, .. } => self.plan = Some(plan),
                _ => {}
            }
        }
    }

    pub async fn set_autonomy(&mut self, level: String) -> Result<Value> {
        self.send(&Op::SetAutonomy {
            level: level.clone(),
        })
        .await?;
        Ok(json!({ "ok": true, "level": level }))
    }

    pub async fn reset_kernel(&mut self) -> Result<Value> {
        self.send(&Op::KernelReset).await?;
        Ok(json!({ "ok": true }))
    }

    // --- the drain primitive -------------------------------------------

    /// Read events, folding narration and the changeset, until a terminal
    /// condition, then return one [`Outcome`]. See the terminal table in
    /// `design/26-mcp-bridge.md`.
    async fn drain(&mut self) -> Result<Outcome> {
        let mut changed = ChangedIndex::default();
        let mut last_text: Option<String> = None;

        loop {
            match self.next_event().await? {
                Event::JournalEntry { entry } => {
                    // Classify before moving the entry into the mirror.
                    let terminal = match &entry.kind {
                        EntryKind::AgentTurn { .. } => Some(Terminal::Done),
                        EntryKind::Error { source, message }
                            if source.as_deref() == Some("agent") =>
                        {
                            Some(Terminal::Stopped("agent_error", Some(message.clone())))
                        }
                        EntryKind::AgentText { text } => {
                            last_text = Some(text.clone());
                            None
                        }
                        _ => None,
                    };
                    fold_entry(&entry.kind, &mut changed);
                    self.absorb(*entry);

                    match terminal {
                        Some(Terminal::Done) => {
                            self.run_state = RunState::Idle;
                            self.pending_gate = None;
                            changed.plan_progress = self.plan.as_ref().map(plan_progress_line);
                            let summary = last_text.clone();
                            return Ok(Outcome::done(summary, self.since_id.clone(), changed)
                                .with_narration(last_text.map(|t| truncate(&t, 200))));
                        }
                        Some(Terminal::Stopped(reason, detail)) => {
                            return Ok(self.stopped(reason, detail, changed, last_text));
                        }
                        None => {}
                    }
                }
                Event::PermissionPending {
                    request_id,
                    tool,
                    scope,
                    rationale,
                    plan,
                    plan_markdown,
                } => {
                    // Plan gates carry the markdown; fall back to the
                    // current plan if the daemon didn't inline it.
                    let plan_markdown = plan_markdown.or_else(|| {
                        if plan {
                            self.plan.as_ref().map(crate::plans::render)
                        } else {
                            None
                        }
                    });
                    let gate = GateInfo::from_pending(
                        request_id,
                        tool,
                        scope,
                        rationale,
                        plan,
                        plan_markdown,
                    );
                    self.pending_gate = Some(gate.clone());
                    self.run_state = RunState::Gated;
                    changed.plan_progress = self.plan.as_ref().map(plan_progress_line);
                    return Ok(Outcome::gate(gate, self.since_id.clone(), changed)
                        .with_narration(last_text.map(|t| truncate(&t, 200))));
                }
                Event::AgentRateLimited { message, .. } => {
                    return Ok(self.stopped("rate_limited", Some(message), changed, last_text));
                }
                Event::AgentTurnBudgetExhausted { .. } => {
                    return Ok(self.stopped("turn_budget_exhausted", None, changed, last_text));
                }
                Event::PlanUpdated { plan, .. } => self.plan = Some(plan),
                Event::AutonomyChanged { level } => self.autonomy = level,
                Event::AgentProviderStatus { disabled, .. } => self.provider_disabled = disabled,
                _ => {}
            }
        }
    }

    fn stopped(
        &mut self,
        reason: &'static str,
        detail: Option<String>,
        mut changed: ChangedIndex,
        last_text: Option<String>,
    ) -> Outcome {
        self.run_state = RunState::Idle;
        self.pending_gate = None;
        changed.plan_progress = self.plan.as_ref().map(plan_progress_line);
        Outcome::stopped(reason, detail, self.since_id.clone(), changed)
            .with_narration(last_text.map(|t| truncate(&t, 200)))
    }

    /// After `EditPlan`, the daemon re-broadcasts the plan but keeps the
    /// approval open (no fresh `PermissionPending`). Read up to the
    /// `PlanUpdated` confirmation, bounded so a silent daemon can't hang
    /// the tool call.
    async fn await_plan_updated(&mut self) -> Result<()> {
        let deadline = Duration::from_secs(15);
        loop {
            let ev = tokio::time::timeout(deadline, self.next_event())
                .await
                .context("timed out waiting for plan edit to apply")??;
            match ev {
                Event::PlanUpdated { plan, .. } => {
                    self.plan = Some(plan);
                    return Ok(());
                }
                Event::JournalEntry { entry } => self.absorb(*entry),
                _ => {}
            }
        }
    }

    // --- event plumbing ------------------------------------------------

    /// One parsed `Event`, transparently reconnecting on drop and
    /// re-subscribing on `Lagged`.
    async fn next_event(&mut self) -> Result<Event> {
        loop {
            match self.conn.next().await {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<Event>(&text) {
                    Ok(Event::Lagged { stream, .. }) if stream == "journal" => {
                        // We fell behind the journal broadcast — re-subscribe
                        // from our cursor to replay the gap.
                        self.send(&Op::Subscribe {
                            from: self.since_id.clone(),
                        })
                        .await?;
                    }
                    Ok(ev) => return Ok(ev),
                    Err(e) => warn!(error = %e, "skip unparseable event"),
                },
                Some(Ok(Message::Close(_))) | None => self.reconnect().await?,
                Some(Ok(_)) => {} // ping/pong/binary — ignore
                Some(Err(e)) => {
                    warn!(error = %e, "ws read error; reconnecting");
                    self.reconnect().await?;
                }
            }
        }
    }

    /// Reconnect with bounded backoff and re-subscribe from our cursor.
    /// The daemon is durable, so replay rebuilds anything missed.
    async fn reconnect(&mut self) -> Result<()> {
        let mut backoff = Duration::from_millis(250);
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            match connect(self.target.clone()).await {
                Ok(conn) => {
                    self.conn = conn;
                    self.send(&Op::Hello {
                        client: Some("claude-code".into()),
                    })
                    .await?;
                    self.send(&Op::Subscribe {
                        from: self.since_id.clone(),
                    })
                    .await?;
                    debug!(attempts, "reconnected to daemon");
                    return Ok(());
                }
                Err(e) => {
                    if attempts >= 40 {
                        return Err(e).context("daemon unreachable after repeated reconnects");
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(3));
                }
            }
        }
    }

    async fn send(&mut self, op: &Op) -> Result<()> {
        let text = serde_json::to_string(op).context("serialize op")?;
        self.conn.send(Message::Text(text)).await
    }

    // --- mirror & state helpers ----------------------------------------

    /// Append a replayed entry while priming: advance the cursor and
    /// track autonomy, but don't treat anything as a live terminal.
    fn absorb_replay(&mut self, entry: Entry) {
        if let EntryKind::AutonomyChanged { to, .. } = &entry.kind {
            self.autonomy = to.clone();
        }
        self.absorb(entry);
    }

    /// Append to the mirror and advance the subscribe cursor.
    fn absorb(&mut self, entry: Entry) {
        self.since_id = Some(entry.id.clone());
        if let EntryKind::AutonomyChanged { to, .. } = &entry.kind {
            self.autonomy = to.clone();
        }
        self.entries.push(entry);
    }

    /// Rebuild a pending gate from the replay: an unresolved
    /// `PermissionRequest` (no matching `PermissionDecision`).
    fn recover_pending_gate(&mut self) {
        let mut pending: Option<GateInfo> = None;
        for entry in &self.entries {
            match &entry.kind {
                EntryKind::PermissionRequest {
                    request_id,
                    tool,
                    scope,
                    rationale,
                } => {
                    let is_plan = tool.starts_with("plan.");
                    let plan_markdown = if is_plan {
                        self.plan.as_ref().map(crate::plans::render)
                    } else {
                        None
                    };
                    pending = Some(GateInfo::from_pending(
                        request_id.clone(),
                        tool.clone(),
                        scope.clone(),
                        rationale.clone(),
                        is_plan,
                        plan_markdown,
                    ));
                }
                EntryKind::PermissionDecision { request_id, .. } => {
                    if pending.as_ref().map(|g| &g.request_id) == Some(request_id) {
                        pending = None;
                    }
                }
                _ => {}
            }
        }
        if let Some(gate) = pending {
            self.pending_gate = Some(gate);
            self.run_state = RunState::Gated;
        }
    }

    fn decision_to_op(&self, gate: &GateInfo, request_id: &str, decision: &str) -> Result<Op> {
        let op = match (gate.kind, decision) {
            ("plan", "approve") => Op::ApprovePlan {
                request_id: request_id.into(),
                action: PlanApprovalAction::Approve,
            },
            ("plan", "deny") => Op::ApprovePlan {
                request_id: request_id.into(),
                action: PlanApprovalAction::Deny,
            },
            ("permission", d) => Op::ApprovePermission {
                request_id: request_id.into(),
                decision: permission_decision(d)?,
            },
            (kind, d) => bail!("decision `{d}` invalid for a {kind} gate"),
        };
        Ok(op)
    }

    /// Reconstruct a unified diff between a pre-state snapshot and the
    /// current on-disk bytes.
    fn diff_for(&self, snapshot_step: &str, snap_rel: &str, current_rel: &str) -> Result<String> {
        let paths = WorkspacePaths::new(self.workspace.clone());
        let session = SessionId::parse(self.session_id.clone())
            .context("session id from welcome is malformed")?;
        let snaps = Snapshots::for_session(&paths, &session);
        let old = snaps
            .read_payload(snapshot_step, snap_rel)
            .unwrap_or(None)
            .unwrap_or_default();
        let new = std::fs::read(paths.root().join(current_rel)).unwrap_or_default();
        Ok(unified_diff(&old, &new, current_rel))
    }
}

enum Terminal {
    Done,
    Stopped(&'static str, Option<String>),
}

/// Fold one journal entry's payload into the compact index.
fn fold_entry(kind: &EntryKind, changed: &mut ChangedIndex) {
    match kind {
        EntryKind::FileCreated {
            path, lines_added, ..
        } => changed.files.push(FileChange {
            path: path.clone(),
            op: "create",
            to: None,
            lines_added: *lines_added,
            lines_removed: 0,
        }),
        EntryKind::FileEdited {
            path,
            lines_added,
            lines_removed,
            ..
        } => changed.files.push(FileChange {
            path: path.clone(),
            op: "edit",
            to: None,
            lines_added: *lines_added,
            lines_removed: *lines_removed,
        }),
        EntryKind::FileDeleted {
            path,
            lines_removed,
            ..
        } => changed.files.push(FileChange {
            path: path.clone(),
            op: "delete",
            to: None,
            lines_added: 0,
            lines_removed: *lines_removed,
        }),
        EntryKind::FileMoved { from, to, .. } => changed.files.push(FileChange {
            path: from.clone(),
            op: "move",
            to: Some(to.clone()),
            lines_added: 0,
            lines_removed: 0,
        }),
        EntryKind::FileAuthored { path, .. } => changed.files.push(FileChange {
            path: path.clone(),
            op: "author",
            to: None,
            lines_added: 0,
            lines_removed: 0,
        }),
        EntryKind::CellExec {
            cell_id, envelope, ..
        } => changed.cells.push(CellChange {
            id: cell_id.clone(),
            ok: envelope.status == CellStatus::Ok,
            status: cell_status_str(envelope.status),
            exit_code: None,
            kind: "cell",
        }),
        EntryKind::ScriptExec {
            script_id,
            envelope,
            ..
        } => changed.cells.push(CellChange {
            id: script_id.clone(),
            ok: envelope.status == ScriptStatus::Ok,
            status: script_status_str(envelope.status),
            exit_code: envelope.exit_code,
            kind: "script",
        }),
        EntryKind::GitCommit {
            step_id,
            outcome:
                GitCommitOutcome::Committed {
                    short_sha,
                    message,
                    files,
                    ..
                },
            ..
        } => {
            changed.commits.push(CommitRef {
                step_id: step_id.clone(),
                short_sha: short_sha.clone(),
                message: message.clone(),
                files: files.clone(),
            });
        }
        EntryKind::Error { .. }
        | EntryKind::GitCommitFailed { .. }
        | EntryKind::DoomLoop { .. } => {
            changed.errors += 1;
        }
        _ => {}
    }
}

fn permission_decision(d: &str) -> Result<PermissionDecisionKind> {
    Ok(match d {
        "allow_once" => PermissionDecisionKind::AllowOnce,
        "allow_session" => PermissionDecisionKind::AllowSession,
        "allow_always" => PermissionDecisionKind::AllowAlways,
        "deny" => PermissionDecisionKind::Deny,
        other => bail!("unknown permission decision `{other}`"),
    })
}

fn cell_status_str(s: CellStatus) -> &'static str {
    match s {
        CellStatus::Ok => "ok",
        CellStatus::Error => "error",
        CellStatus::Aborted => "aborted",
    }
}

fn script_status_str(s: ScriptStatus) -> &'static str {
    match s {
        ScriptStatus::Ok => "ok",
        ScriptStatus::Error => "error",
        ScriptStatus::TimedOut => "timed_out",
        ScriptStatus::Aborted => "aborted",
    }
}

/// Unified diff between two byte buffers, via libgit2's patch engine
/// (already a dependency). Falls back to a plain marker on binary or
/// error so the read tool never fails outright.
fn unified_diff(old: &[u8], new: &[u8], path: &str) -> String {
    use std::path::Path;
    let p = Path::new(path);
    match git2::Patch::from_buffers(old, Some(p), new, Some(p), None) {
        Ok(mut patch) => match patch.to_buf() {
            Ok(buf) => buf.as_str().unwrap_or("<binary diff>").to_string(),
            Err(_) => "<diff unavailable>".to_string(),
        },
        Err(_) => "<diff unavailable>".to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::journal::{CellEnvelope, CellStatus};

    fn cell_ok(id: &str) -> EntryKind {
        EntryKind::CellExec {
            cell_id: id.into(),
            language: "python".into(),
            code: "1+1".into(),
            envelope: Box::new(CellEnvelope {
                status: CellStatus::Ok,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: Some(1),
                result: None,
                introspection: None,
                displays: Vec::new(),
            }),
        }
    }

    #[test]
    fn fold_collects_files_cells_and_errors() {
        let mut c = ChangedIndex::default();
        fold_entry(
            &EntryKind::FileCreated {
                path: "experiments/01.py".into(),
                bytes_written: 10,
                snapshot_step: "s".into(),
                lines_added: 40,
                rationale: None,
            },
            &mut c,
        );
        fold_entry(
            &EntryKind::FileMoved {
                from: "a.py".into(),
                to: "b.py".into(),
                bytes: 1,
                snapshot_step: "s".into(),
                dest_snapshot_step: "d".into(),
                rationale: None,
            },
            &mut c,
        );
        fold_entry(&cell_ok("01J"), &mut c);
        fold_entry(
            &EntryKind::Error {
                message: "boom".into(),
                source: Some("agent".into()),
            },
            &mut c,
        );

        assert_eq!(c.files.len(), 2);
        assert_eq!(c.files[0].op, "create");
        assert_eq!(c.files[0].lines_added, 40);
        assert_eq!(c.files[1].op, "move");
        assert_eq!(c.files[1].to.as_deref(), Some("b.py"));
        assert_eq!(c.cells.len(), 1);
        assert!(c.cells[0].ok);
        assert_eq!(c.cells[0].kind, "cell");
        assert_eq!(c.errors, 1);
    }

    #[test]
    fn plan_gate_allows_edit_and_carries_markdown() {
        let g = GateInfo::from_pending(
            "r1".into(),
            "plan.create".into(),
            "goal".into(),
            None,
            true,
            Some("# Plan\n".into()),
        );
        assert_eq!(g.kind, "plan");
        assert_eq!(g.allowed_decisions, vec!["approve", "deny", "edit"]);
        assert_eq!(g.plan_markdown.as_deref(), Some("# Plan\n"));
    }

    #[test]
    fn permission_gate_drops_plan_markdown_and_uses_matrix() {
        let g = GateInfo::from_pending(
            "r2".into(),
            "file_edit".into(),
            "src/model.py".into(),
            Some("add split".into()),
            false,
            Some("ignored".into()),
        );
        assert_eq!(g.kind, "permission");
        assert_eq!(
            g.allowed_decisions,
            vec!["allow_once", "allow_session", "allow_always", "deny"]
        );
        assert!(g.plan_markdown.is_none());
    }

    #[test]
    fn permission_decisions_map_to_wire_kinds() {
        assert_eq!(
            permission_decision("allow_session").unwrap(),
            PermissionDecisionKind::AllowSession
        );
        assert_eq!(
            permission_decision("deny").unwrap(),
            PermissionDecisionKind::Deny
        );
        assert!(permission_decision("nope").is_err());
    }

    #[test]
    fn unified_diff_shows_added_line() {
        let d = unified_diff(b"a\n", b"a\nb\n", "x.py");
        assert!(d.contains("+b"), "diff was: {d}");
    }

    #[test]
    fn truncate_caps_long_text() {
        let t = truncate("  hello world  ", 5);
        assert_eq!(t, "hello…");
        assert_eq!(truncate("short", 50), "short");
    }
}
