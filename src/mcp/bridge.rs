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
use tokio::time::Instant;

use crate::transport::proto::Op;

use super::envelope::Envelope;
use super::host::Host;
use super::pump::{decision_op, Handle};
use super::state::Run;

/// Longest a waiting call blocks. Sits inside Claude Code's 30-minute idle
/// abort for stdio servers, so a wait never dies of silence, and progress
/// notifications stay optional (`design/29` § *Callbacks*).
const WAIT_CEILING: Duration = Duration::from_secs(1500);
/// How often a waiting call emits progress, when the host asked for it.
const PROGRESS_EVERY: Duration = Duration::from_secs(30);
/// Bound on the daemon applying a plan edit before we give up and report.
const EDIT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `skope_stop` waits for the loop to unwind, so the envelope it
/// returns is honest rather than optimistic.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Everything a tool call needs: the pump handle, the host (for progress),
/// and this call's progress token if it carried one.
pub struct Call {
    pub pump: Handle,
    pub host: Arc<Host>,
    pub progress_token: Option<Value>,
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
        self.pump.send(Op::AgentRun { prompt }).await?;
        self.wait().await
    }

    /// Everything readable, right now.
    pub async fn status(&self) -> Result<Envelope> {
        Ok(self.pump.state.lock().await.envelope(true))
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
            self.pump
                .send(Op::EditPlan {
                    request_id: gate.request_id.clone(),
                    content: content.clone(),
                })
                .await?;
            return self.await_edit(content).await;
        }

        let approve = match decision {
            "approve" => true,
            "deny" => false,
            other => bail!("unknown decision `{other}`; use approve, deny, or edit"),
        };
        {
            let mut s = self.pump.state.lock().await;
            s.gate = None;
            s.run = Run::Running;
            s.op_error = None;
        }
        self.pump.send(decision_op(&gate, approve)).await?;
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
        loop {
            if self.pump.state.lock().await.run != Run::Running {
                break;
            }
            if tokio::time::timeout_at(deadline, version.changed())
                .await
                .is_err()
            {
                break;
            }
        }
        let mut s = self.pump.state.lock().await;
        s.run = Run::Idle;
        Ok(s.envelope(false))
    }

    // --- the wait primitive --------------------------------------------

    /// Block until the run leaves `running`, then describe where it landed.
    /// On the ceiling, return `state: running` — not an error: the run is
    /// alive and the host can look again.
    async fn wait(&self) -> Result<Envelope> {
        let started = Instant::now();
        let deadline = started + WAIT_CEILING;
        let mut version = self.pump.version.clone();

        // Counted so the pump knows a call is already delivering state, and
        // skips the elicitation that would otherwise double-ask.
        self.pump.state.lock().await.waiters += 1;
        let result = self.wait_inner(&mut version, started, deadline).await;
        self.pump.state.lock().await.waiters -= 1;
        result
    }

    async fn wait_inner(
        &self,
        version: &mut tokio::sync::watch::Receiver<u64>,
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
                    return Ok(s.envelope(false));
                }
            }

            let tick = Instant::now() + PROGRESS_EVERY;
            let wake = tokio::time::timeout_at(tick.min(deadline), version.changed()).await;
            if wake.is_err() {
                if Instant::now() >= deadline {
                    // Ceiling: still running, and that is the answer.
                    return Ok(self.pump.state.lock().await.envelope(false));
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
                WAIT_CEILING.as_secs(),
                &note,
            )
            .await;
    }

    /// After `EditPlan` the daemon rewrites `plan.md` and re-broadcasts it,
    /// but keeps the approval open. Wait for that echo (bounded), then return
    /// the same gate carrying the new text.
    async fn await_edit(&self, content: String) -> Result<Envelope> {
        let deadline = Instant::now() + EDIT_TIMEOUT;
        let mut version = self.pump.version.clone();
        loop {
            {
                let mut s = self.pump.state.lock().await;
                if let Some(err) = s.op_error.take() {
                    bail!("{err}");
                }
                // The pump replaced the plan: the edit landed.
                if s.plan
                    .as_ref()
                    .map(|p| crate::plans::render(p) == content)
                    .unwrap_or(false)
                {
                    if let Some(gate) = s.gate.as_mut() {
                        gate.plan_markdown = Some(content);
                    }
                    return Ok(s.envelope(false));
                }
            }
            if tokio::time::timeout_at(deadline, version.changed())
                .await
                .is_err()
            {
                // The daemon never echoed. Report the gate as it stands; the
                // host can read the plan and decide.
                let mut s = self.pump.state.lock().await;
                s.note = Some("plan edit not confirmed by the daemon".into());
                return Ok(s.envelope(true));
            }
        }
    }
}
