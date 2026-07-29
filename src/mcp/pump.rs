//! The pump: one always-on task that owns the WebSocket.
//!
//! It folds every `Event` into [`Shared`], bumps a version so waiting tool
//! calls wake, sends the `Op`s tools hand it, and raises an elicitation when
//! a gate opens with nobody waiting. Owning the socket in one place is what
//! lets the bridge notice a gate while idle — and it removes the old hazard
//! of events piling up between tool calls.
//!
//! Reconnect and `Lagged` replay live here too: the daemon is durable, so
//! re-subscribing from the cursor rebuilds anything missed.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, watch, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::transport::proto::{Event, Op, PlanApprovalAction};
use crate::tui::{connect, ConnectTarget, Connection};

use super::host::{answered_decision, decision_schema, Answer, Host};
use super::state::{Run, Shared};

/// How long to wait for the daemon on a reconnect before giving up.
const RECONNECT_ATTEMPTS: u32 = 40;

/// Handle the tools hold: shared state, a change signal, and a way to send
/// `Op`s to the daemon.
#[derive(Clone)]
pub struct Handle {
    pub state: Arc<Mutex<Shared>>,
    pub version: watch::Receiver<u64>,
    ops: mpsc::Sender<Op>,
}

impl Handle {
    /// Build a handle without a pump behind it. Tests use this to drive the
    /// wait path directly; nothing in the binary does.
    #[cfg(test)]
    pub fn for_test(
        state: Arc<Mutex<Shared>>,
        version: watch::Receiver<u64>,
        ops: mpsc::Sender<Op>,
    ) -> Self {
        Self {
            state,
            version,
            ops,
        }
    }

    /// Queue one `Op` for the daemon.
    pub async fn send(&self, op: Op) -> Result<()> {
        self.ops
            .send(op)
            .await
            .map_err(|_| anyhow::anyhow!("skope bridge lost its daemon connection"))
    }
}

/// Connect, replay, and start pumping. Returns once the initial replay has
/// rebuilt state, so the first tool call already sees the truth.
pub async fn start(
    target: ConnectTarget,
    host: Arc<Host>,
    workspace_name: String,
) -> Result<Handle> {
    let mut conn = connect(target.clone())
        .await
        .context("connect to skope daemon (auto-spawn may have failed; check daemon.log)")?;

    let state = Arc::new(Mutex::new(Shared::default()));
    let (version_tx, version_rx) = watch::channel(0u64);
    let (ops_tx, ops_rx) = mpsc::channel(16);

    prime(&mut conn, &state).await?;

    let pump = Pump {
        conn,
        target,
        state: state.clone(),
        version: version_tx,
        host,
        workspace_name,
        ops: ops_tx.clone(),
    };
    tokio::spawn(pump.run(ops_rx));

    Ok(Handle {
        state,
        version: version_rx,
        ops: ops_tx,
    })
}

/// `Hello` + full `Subscribe`, folded until the `Subscribed` ack. Rebuilds
/// the plan, the autonomy level, a gate left pending by an earlier bridge,
/// and whether a run was in flight.
async fn prime(conn: &mut Connection, state: &Arc<Mutex<Shared>>) -> Result<()> {
    send(conn, &hello()).await?;
    send(conn, &Op::Subscribe { from: None }).await?;

    loop {
        let text = match conn.next().await {
            Some(Ok(Message::Text(t))) => t,
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e).context("ws read during replay"),
            None => anyhow::bail!("daemon closed the socket during replay"),
        };
        let ev: Event = match serde_json::from_str(&text) {
            Ok(ev) => ev,
            Err(e) => {
                warn!(error = %e, "skip unparseable event during replay");
                continue;
            }
        };
        let mut s = state.lock().await;
        match ev {
            Event::Welcome {
                session_id, plan, ..
            } => {
                s.session_id = session_id;
                if plan.is_some() {
                    s.plan = plan;
                }
            }
            Event::JournalEntry { entry } => s.fold_replay(&entry),
            Event::PlanUpdated { plan, .. } => s.set_plan(plan),
            Event::AgentProviderStatus { disabled, .. } => s.provider_disabled = disabled,
            Event::AutonomyChanged { level } => s.autonomy = level,
            Event::Subscribed { .. } => {
                debug!(
                    session = %s.session_id,
                    run = ?s.run,
                    gated = s.gate.is_some(),
                    "primed"
                );
                return Ok(());
            }
            _ => {}
        }
    }
}

struct Pump {
    conn: Connection,
    target: ConnectTarget,
    state: Arc<Mutex<Shared>>,
    version: watch::Sender<u64>,
    host: Arc<Host>,
    /// Workspace directory name, so an elicitation says *which* skope asks.
    workspace_name: String,
    /// A clone of the tools' op channel, so an answered elicitation can act.
    ops: mpsc::Sender<Op>,
}

impl Pump {
    async fn run(mut self, mut ops: mpsc::Receiver<Op>) {
        loop {
            tokio::select! {
                op = ops.recv() => match op {
                    Some(op) => {
                        if let Err(e) = send(&mut self.conn, &op).await {
                            warn!(error = %e, "op send failed; reconnecting");
                            // Tell whoever is waiting. Silence here would
                            // block a waiting call to the ceiling for an op
                            // the daemon never saw — and a blind resend after
                            // reconnecting could instead apply it twice, since
                            // we cannot know whether the bytes landed.
                            self.state.lock().await.op_error =
                                Some(format!("could not reach the skope daemon: {e}"));
                            self.bump();
                            if self.reconnect().await.is_err() {
                                break;
                            }
                        }
                    }
                    // Every tool handle dropped: the process is going away.
                    None => break,
                },
                msg = self.conn.next() => match msg {
                    Some(Ok(Message::Text(text))) => self.on_text(&text).await,
                    Some(Ok(Message::Close(_))) | None => {
                        if self.reconnect().await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        warn!(error = %e, "ws read error; reconnecting");
                        if self.reconnect().await.is_err() {
                            break;
                        }
                    }
                },
            }
        }
        info!("pump stopped");
    }

    async fn on_text(&mut self, text: &str) {
        let ev: Event = match serde_json::from_str(text) {
            Ok(ev) => ev,
            Err(e) => {
                warn!(error = %e, "skip unparseable event");
                return;
            }
        };

        // Re-subscribing needs the socket, so handle the two connection-level
        // events before touching state.
        match &ev {
            Event::Lagged { stream, .. } if stream == "journal" => {
                let from = self.state.lock().await.cursor.clone();
                if let Err(e) = send(&mut self.conn, &Op::Subscribe { from }).await {
                    warn!(error = %e, "re-subscribe after lag failed");
                }
                return;
            }
            Event::SessionChanged { session_id } => {
                info!(session = %session_id, "daemon switched session; re-bootstrapping");
                {
                    let mut s = self.state.lock().await;
                    s.reset_for_new_session();
                    s.session_id = session_id.clone();
                }
                let _ = send(&mut self.conn, &hello()).await;
                let _ = send(&mut self.conn, &Op::Subscribe { from: None }).await;
                self.bump();
                return;
            }
            _ => {}
        }

        let mut gate_opened = None;
        {
            let mut s = self.state.lock().await;
            match ev {
                Event::JournalEntry { entry } => s.fold_live(&entry),
                Event::PermissionPending {
                    request_id,
                    tool,
                    scope,
                    rationale,
                    plan,
                    plan_markdown,
                } => {
                    let markdown = match (plan_markdown, plan) {
                        (Some(md), _) => Some(md),
                        // Plan gate with no inlined text: render what we have.
                        (None, true) => s.plan.as_ref().map(crate::plans::render),
                        (None, false) => None,
                    };
                    let gate =
                        super::envelope::Gate::new(request_id, tool, scope, rationale, markdown);
                    s.run = Run::Gated;
                    s.gate = Some(gate.clone());
                    // Only ask when no tool call is waiting: a waiting call
                    // already delivers this gate to the host, and a dialog on
                    // top of it would double-ask.
                    if s.waiters == 0 {
                        gate_opened = Some(gate);
                    }
                }
                Event::PlanUpdated { plan, .. } => s.set_plan(plan),
                Event::AutonomyChanged { level } => s.autonomy = level,
                Event::AgentProviderStatus { disabled, .. } => s.provider_disabled = disabled,
                Event::AgentRateLimited { message, .. } => {
                    s.run = Run::Idle;
                    s.note = Some(format!("rate limited: {message}"));
                    s.since
                        .errors
                        .push(super::envelope::ErrorInfo::message(format!(
                            "rate limited: {message}"
                        )));
                }
                Event::AgentTurnBudgetExhausted { .. } => {
                    s.run = Run::Idle;
                    s.note = Some("turn budget exhausted".into());
                }
                Event::Error { message, op } => {
                    // A refusal of something we sent (`op` names it) is the
                    // tool's error; anything else is just noise on the wire.
                    if op.is_some() {
                        s.op_error = Some(message);
                    }
                }
                _ => return,
            }
        }

        self.bump();
        if let Some(gate) = gate_opened {
            self.ask_about(gate);
        }
    }

    /// Raise the gate with the other side, out of band. Spawned so the pump
    /// keeps folding events while a dialog is open.
    fn ask_about(&self, gate: super::envelope::Gate) {
        if !self.host.supports_elicitation() {
            return;
        }
        let host = self.host.clone();
        let state = self.state.clone();
        let version = self.version.clone();
        let workspace = self.workspace_name.clone();
        let ops = self.ops.clone();
        tokio::spawn(async move {
            let mut message = format!("skope · {workspace} — {}", gate.headline());
            if let Some(md) = &gate.plan_markdown {
                message.push_str("\n\n");
                message.push_str(md);
            } else if let Some(why) = &gate.why {
                message.push_str("\n\n");
                message.push_str(why);
            }
            let answer = host
                .elicit(message, decision_schema())
                .await
                .map(|r| answered_decision(&r))
                .unwrap_or(Answer::None);

            let op = match answer {
                Answer::Approve => decision_op(&gate, true),
                Answer::Deny => decision_op(&gate, false),
                // Cancelled or unanswered: the gate stays pending, which the
                // host still sees in its next envelope.
                Answer::None => return,
            };
            {
                let mut s = state.lock().await;
                // Another client may have answered first; only act if this
                // gate is still the pending one.
                if s.gate.as_ref().map(|g| g.request_id.as_str()) != Some(gate.request_id.as_str())
                {
                    return;
                }
                s.gate = None;
                s.run = Run::Running;
            }
            let _ = ops.send(op).await;
            version.send_modify(|v| *v += 1);
        });
    }

    /// Wake every waiting tool call.
    fn bump(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    async fn reconnect(&mut self) -> Result<()> {
        let mut backoff = Duration::from_millis(250);
        for attempt in 1..=RECONNECT_ATTEMPTS {
            match connect(self.target.clone()).await {
                Ok(conn) => {
                    self.conn = conn;
                    let from = self.state.lock().await.cursor.clone();
                    send(&mut self.conn, &hello()).await?;
                    send(&mut self.conn, &Op::Subscribe { from }).await?;
                    debug!(attempt, "reconnected to daemon");
                    return Ok(());
                }
                Err(e) => {
                    if attempt == RECONNECT_ATTEMPTS {
                        warn!(error = %e, "daemon unreachable after repeated reconnects");
                        return Err(e);
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(3));
                }
            }
        }
        Ok(())
    }
}

/// Map a gate decision onto the daemon op. `approve` on a write gate means
/// *allow this tool+scope for the session* — unattended runs write the same
/// paths repeatedly, and per-write round trips are what make remote use
/// unusable (`design/29` § *Gates*).
pub fn decision_op(gate: &super::envelope::Gate, approve: bool) -> Op {
    use crate::fs::journal::PermissionDecisionKind as D;
    if gate.is_plan() {
        Op::ApprovePlan {
            request_id: gate.request_id.clone(),
            action: if approve {
                PlanApprovalAction::Approve
            } else {
                PlanApprovalAction::Deny
            },
        }
    } else {
        Op::ApprovePermission {
            request_id: gate.request_id.clone(),
            decision: if approve { D::AllowSession } else { D::Deny },
        }
    }
}

fn hello() -> Op {
    Op::Hello {
        client: Some("claude-code".into()),
    }
}

async fn send(conn: &mut Connection, op: &Op) -> Result<()> {
    let text = serde_json::to_string(op).context("serialize op")?;
    conn.send(Message::Text(text)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::journal::PermissionDecisionKind;
    use crate::mcp::envelope::Gate;

    #[test]
    fn plan_gates_use_the_plan_op() {
        let gate = Gate::new("r1".into(), "plan.create".into(), String::new(), None, None);
        match decision_op(&gate, true) {
            Op::ApprovePlan { request_id, action } => {
                assert_eq!(request_id, "r1");
                assert_eq!(action, PlanApprovalAction::Approve);
            }
            other => panic!("expected approve_plan, got {other:?}"),
        }
    }

    #[test]
    fn approving_a_write_allows_the_scope_for_the_session() {
        let gate = Gate::new(
            "r2".into(),
            "file_edit".into(),
            "src/model.py".into(),
            None,
            None,
        );
        match decision_op(&gate, true) {
            Op::ApprovePermission { decision, .. } => {
                assert_eq!(decision, PermissionDecisionKind::AllowSession);
            }
            other => panic!("expected approve_permission, got {other:?}"),
        }
        match decision_op(&gate, false) {
            Op::ApprovePermission { decision, .. } => {
                assert_eq!(decision, PermissionDecisionKind::Deny);
            }
            other => panic!("expected approve_permission, got {other:?}"),
        }
    }
}
