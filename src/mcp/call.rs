//! The four tools, implemented over the pump's shared state.
//!
//! `skope_start` and `skope_resolve` **wait** for the next checkpoint — a
//! gate to answer or the run finishing — so their reply is news rather than a
//! receipt. `skope_status` and `skope_stop` answer at once. The ceiling on a
//! wait is a constant, not a parameter: nobody can pick a better number than
//! "tell me when there is something to tell". See `design/29-mcp-simple.md`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::transport::proto::Op;

use super::envelope::Envelope;
use super::host::{Cancel, Host};
use super::pump::{decision_op, Handle};
use super::state::Run;

/// Longest a waiting call blocks. Sits inside Claude Code's 30-minute idle
/// abort for stdio servers, so a wait never dies of silence, and progress
/// notifications stay optional (`design/29` § *Callbacks*).
pub const WAIT_CEILING: Duration = Duration::from_secs(1500);
/// How often a waiting call emits progress, when the host asked for it.
const PROGRESS_EVERY: Duration = Duration::from_secs(30);
/// Bound on the daemon applying a plan edit before we give up and report.
const EDIT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `skope_stop` waits for the loop to unwind, so the envelope it
/// returns is honest rather than optimistic.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Everything one tool call needs: the pump handle, the host (for progress),
/// this call's progress token, and its cancellation signal.
pub struct Call {
    pub pump: Handle,
    pub host: Arc<Host>,
    pub progress_token: Option<Value>,
    pub cancel: Arc<Cancel>,
    /// Ceiling on a wait. A field rather than a bare constant so the wait path
    /// is testable without burning the real 25 minutes.
    pub ceiling: Duration,
}

impl Call {
    /// Give skope work. Waits for the next checkpoint.
    pub async fn start(&self, prompt: String) -> Result<Envelope> {
        if prompt.trim().is_empty() {
            bail!("prompt is empty — say what skope should do");
        }
        {
            let mut s = self.pump.state.lock().await;
            match s.run {
                Run::Gated => bail!(
                    "busy: state=gate — answer the pending gate with skope_resolve, \
                     or skope_stop to cancel the run"
                ),
                Run::Running => bail!(
                    "busy: state=running — call skope_status, or skope_stop to cancel the run"
                ),
                Run::Idle => {}
            }
            if s.provider_disabled {
                bail!("the agent provider is disabled (no or invalid credentials); cannot start");
            }
            // Optimistic: the daemon has not seen the op yet, so without this
            // the wait below would return `idle` immediately.
            s.run = Run::Running;
            s.op_error = None;
        }
        // A failed send would otherwise leave that optimistic state behind and
        // every later call would be refused as busy.
        if let Err(e) = self.pump.send(Op::AgentRun { prompt }).await {
            self.pump.state.lock().await.run = Run::Idle;
            return Err(e);
        }
        self.wait().await
    }

    /// Everything readable, right now.
    pub async fn status(&self) -> Result<Envelope> {
        Ok(self.pump.state.lock().await.snapshot())
    }

    /// Answer the pending gate. `edit` is non-terminal: it rewrites the plan
    /// and re-returns the same gate, still pending.
    pub async fn resolve(&self, decision: &str, plan: Option<String>) -> Result<Envelope> {
        let gate = match self.pump.state.lock().await.gate.clone() {
            Some(g) => g,
            None => bail!("no gate pending (state=idle)"),
        };

        if decision == "edit" {
            if !gate.is_plan() {
                bail!(
                    "edit applies to plan gates only; this is a {} gate",
                    gate.tool
                );
            }
            let Some(content) = plan else {
                bail!("decision=edit requires plan (the replacement plan.md text)");
            };
            let seen = self.pump.state.lock().await.plan_updates;
            self.pump
                .send(Op::EditPlan {
                    request_id: gate.request_id.clone(),
                    content: content.clone(),
                })
                .await?;
            return self.await_edit(content, seen).await;
        }

        let approve = match decision {
            "approve" => true,
            "deny" => false,
            other => bail!("unknown decision `{other}`; use approve, deny, or edit"),
        };
        // Send before clearing our copy of the gate. A failed send that had
        // already cleared it would strand the run: the gate's journal entry
        // sits behind our cursor, so no replay brings it back.
        self.pump.send(decision_op(&gate, approve)).await?;
        {
            let mut s = self.pump.state.lock().await;
            s.gate = None;
            s.run = Run::Running;
            s.op_error = None;
        }
        self.wait().await
    }

    /// Cancel the run, or one job. Answers at once.
    pub async fn stop(&self, job: Option<String>) -> Result<Envelope> {
        if let Some(job) = job {
            // Detached jobs land with `design/28` § Gap 2; until then there is
            // no id that could match, and saying so is better than pretending.
            bail!("no job with id `{job}` (detached jobs are not implemented yet)");
        }
        self.pump.send(Op::AgentCancel).await?;
        {
            let mut s = self.pump.state.lock().await;
            s.gate = None;
            s.note = Some("cancelled".into());
        }
        // Give the loop a moment to unwind so we report what is, not what we
        // asked for.
        let deadline = Instant::now() + CANCEL_GRACE;
        let mut version = self.pump.version.clone();
        while self.pump.state.lock().await.run == Run::Running {
            if tokio::time::timeout_at(deadline, version.changed())
                .await
                .is_err()
            {
                break;
            }
        }
        // No forcing of `idle`: if the loop is still unwinding, say so. A
        // later `skope_start` is then refused by us, with the state named,
        // instead of being bounced by the daemon.
        Ok(self.pump.state.lock().await.checkpoint())
    }

    // --- the wait primitive --------------------------------------------

    /// Block until the run leaves `running`, then describe where it landed.
    /// On the ceiling, return `state: running` — not an error: the run is
    /// alive and the host can look again.
    async fn wait(&self) -> Result<Envelope> {
        let started = Instant::now();
        let deadline = started + self.ceiling;
        let mut version = self.pump.version.clone();

        // Counted so the pump knows a call is already delivering state and
        // skips the elicitation that would double-ask. Released on every exit
        // path, including a cancelled call.
        self.pump.state.lock().await.waiters += 1;
        let result = self.wait_inner(&mut version, started, deadline).await;
        self.pump.state.lock().await.waiters -= 1;
        result
    }

    async fn wait_inner(
        &self,
        version: &mut watch::Receiver<u64>,
        started: Instant,
        deadline: Instant,
    ) -> Result<Envelope> {
        loop {
            {
                let mut s = self.pump.state.lock().await;
                if let Some(err) = s.op_error.take() {
                    s.run = Run::Idle;
                    bail!("{err}");
                }
                if s.run != Run::Running {
                    return Ok(s.checkpoint());
                }
            }

            let tick = (Instant::now() + PROGRESS_EVERY).min(deadline);
            let woke = tokio::select! {
                changed = tokio::time::timeout_at(tick, version.changed()) => changed.is_ok(),
                // The host dropped this call (its background task was
                // stopped). Stop waiting, so the waiter slot is freed and the
                // pump can reach the other side about a gate again.
                _ = self.cancel.wait() => {
                    return Ok(self.pump.state.lock().await.checkpoint());
                }
            };
            if !woke {
                if Instant::now() >= deadline {
                    // Ceiling: still running, and that is the answer.
                    return Ok(self.pump.state.lock().await.checkpoint());
                }
                self.tick(started).await;
            }
        }
    }

    /// One progress notification, if this call carried a token.
    async fn tick(&self, started: Instant) {
        let Some(token) = &self.progress_token else {
            return;
        };
        let note = self
            .pump
            .state
            .lock()
            .await
            .note
            .clone()
            .unwrap_or_else(|| "working".into());
        self.host
            .progress(
                token,
                started.elapsed().as_secs(),
                self.ceiling.as_secs(),
                &note,
            )
            .await;
    }

    /// After `EditPlan` the daemon rewrites `plan.md` and re-broadcasts it but
    /// keeps the approval open. Wait for that broadcast (bounded), then return
    /// the same gate carrying the new text.
    ///
    /// `seen` is the plan-update count from before the op. Waiting for it to
    /// move is exact, where comparing rendered markdown against what we sent
    /// is not: the daemon parses and re-renders, so byte equality is never
    /// promised.
    async fn await_edit(&self, content: String, seen: u64) -> Result<Envelope> {
        let deadline = Instant::now() + EDIT_TIMEOUT;
        let mut version = self.pump.version.clone();
        loop {
            {
                let mut s = self.pump.state.lock().await;
                if let Some(err) = s.op_error.take() {
                    bail!("{err}");
                }
                if s.plan_updates > seen {
                    // Echo back the text the host sent, so what it reads is
                    // what it wrote, whatever the writer normalised.
                    if let Some(gate) = s.gate.as_mut() {
                        gate.plan_markdown = Some(content);
                    }
                    return Ok(s.checkpoint());
                }
            }
            if tokio::time::timeout_at(deadline, version.changed())
                .await
                .is_err()
            {
                // The daemon never broadcast a plan. Report the gate as it
                // stands, with the plan text, and let the host decide.
                let mut s = self.pump.state.lock().await;
                s.note = Some("plan edit not confirmed by the daemon".into());
                return Ok(s.snapshot());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::envelope::State;
    use crate::mcp::state::Shared;
    use tokio::sync::{mpsc, Mutex};

    struct Detached {
        call: Call,
        state: Arc<Mutex<Shared>>,
        version: watch::Sender<u64>,
        ops: mpsc::Receiver<Op>,
    }

    /// A `Call` wired to nothing — no daemon, no pump task. Enough to drive
    /// the wait path, which is the one piece an integration test cannot reach
    /// without burning the real ceiling.
    fn detached(ceiling: Duration) -> Detached {
        let state = Arc::new(Mutex::new(Shared::default()));
        let (version_tx, version_rx) = watch::channel(0u64);
        let (ops_tx, ops_rx) = mpsc::channel(4);
        Detached {
            call: Call {
                pump: Handle::for_test(state.clone(), version_rx, ops_tx),
                host: Arc::new(Host::new(tokio::io::stdout())),
                progress_token: None,
                cancel: Arc::new(Cancel::default()),
                ceiling,
            },
            state,
            version: version_tx,
            ops: ops_rx,
        }
    }

    #[tokio::test]
    async fn a_wait_returns_running_at_the_ceiling() {
        let d = detached(Duration::from_millis(50));
        d.state.lock().await.run = Run::Running;

        let envelope = d.call.wait().await.expect("wait");
        // Not an error: the run is alive, and saying so is the answer.
        assert_eq!(envelope.state, State::Running);
        // The slot is released, so the pump can ask about a gate again.
        assert_eq!(d.state.lock().await.waiters, 0);
    }

    #[tokio::test]
    async fn a_wait_returns_as_soon_as_the_run_ends() {
        let d = detached(Duration::from_secs(30));
        d.state.lock().await.run = Run::Running;

        let state = d.state.clone();
        let version = d.version;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            state.lock().await.run = Run::Idle;
            version.send_modify(|v| *v += 1);
        });

        let envelope = tokio::time::timeout(Duration::from_secs(5), d.call.wait())
            .await
            .expect("a state change must end the wait")
            .expect("wait");
        assert_eq!(envelope.state, State::Idle);
    }

    #[tokio::test]
    async fn a_cancelled_call_stops_waiting_and_frees_the_slot() {
        let d = detached(Duration::from_secs(300));
        d.state.lock().await.run = Run::Running;

        let cancel = d.call.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
        });

        let envelope = tokio::time::timeout(Duration::from_secs(5), d.call.wait())
            .await
            .expect("cancellation must end the wait")
            .expect("wait");
        assert_eq!(envelope.state, State::Running);
        assert_eq!(d.state.lock().await.waiters, 0);
    }

    #[tokio::test]
    async fn a_daemon_refusal_becomes_the_tool_error() {
        let d = detached(Duration::from_secs(30));
        {
            let mut s = d.state.lock().await;
            s.run = Run::Running;
            s.op_error = Some("an agent run is already in flight".into());
        }

        let err = d.call.wait().await.expect_err("must surface the refusal");
        assert!(err.to_string().contains("already in flight"), "{err}");
        // …and the run stops being reported as live, so the next call is not
        // wrongly refused as busy.
        assert_eq!(d.state.lock().await.run, Run::Idle);
    }

    #[tokio::test]
    async fn start_puts_the_state_back_when_the_daemon_is_gone() {
        let mut d = detached(Duration::from_millis(50));
        d.ops.close(); // the pump is gone: every send fails

        let err = d.call.start("go".into()).await.expect_err("send must fail");
        assert!(err.to_string().contains("lost its daemon"), "{err}");
        // Without the rollback this stays `running` and refuses every later
        // call as busy.
        assert_eq!(d.state.lock().await.run, Run::Idle);
    }

    #[tokio::test]
    async fn a_blank_prompt_never_reaches_the_daemon() {
        let mut d = detached(Duration::from_millis(50));
        let err = d.call.start("   ".into()).await.expect_err("blank prompt");
        assert!(err.to_string().contains("empty"), "{err}");
        assert!(d.ops.try_recv().is_err(), "nothing should have been sent");
    }

    #[tokio::test]
    async fn resolve_keeps_the_gate_when_the_send_fails() {
        let mut d = detached(Duration::from_millis(50));
        {
            let mut s = d.state.lock().await;
            s.gate = Some(crate::mcp::envelope::Gate::new(
                "r1".into(),
                "plan.create".into(),
                String::new(),
                None,
                None,
            ));
            s.run = Run::Gated;
        }
        d.ops.close();

        let err = d
            .call
            .resolve("approve", None)
            .await
            .expect_err("send must fail");
        assert!(err.to_string().contains("lost its daemon"), "{err}");
        // The gate is still ours to resolve: clearing it before a failed send
        // would strand the run, since its journal entry is behind our cursor.
        let s = d.state.lock().await;
        assert!(s.gate.is_some());
        assert_eq!(s.run, Run::Gated);
    }
}
