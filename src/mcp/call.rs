//! The four tools, implemented over the pump's shared state.
//!
//! **Nothing blocks.** Every tool answers at once and describes what is true
//! now; the host learns about later changes by asking again, or by whatever
//! push its client supports (`design/29-mcp-simple.md` § *Callbacks*).
//!
//! That is a deliberate reversal of the first cut, which held a call open
//! until the run reached a checkpoint. A held call blocks the whole turn on a
//! client without auto-backgrounding, and the MCP spec is moving the other way
//! — server-initiated interaction is being replaced by "return, and let the
//! client come back" (`resultType: input_required`, the tasks extension). So
//! the reply is a snapshot, never a promise to wait.

use anyhow::{bail, Result};

use crate::transport::proto::Op;

use super::envelope::Envelope;
use super::pump::{decision_op, Handle};
use super::state::Run;

/// Everything one tool call needs. No timeouts, no tokens, no host handle:
/// nothing here waits and nothing here pushes.
pub struct Call {
    pub pump: Handle,
}

impl Call {
    /// Give skope work. Returns as soon as the op is on its way.
    pub async fn start(&self, prompt: String) -> Result<Envelope> {
        if prompt.trim().is_empty() {
            bail!("prompt is empty — say what skope should do");
        }
        {
            let s = self.pump.state.lock().await;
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
        }
        self.pump.send(Op::AgentRun { prompt }).await?;
        // Optimistic, and only after the op is queued: the daemon has not
        // journalled anything yet, so without this the reply would say `idle`
        // about a run that is starting. A refusal lands in `op_error` and the
        // next envelope reports it.
        let mut s = self.pump.state.lock().await;
        s.run = Run::Running;
        s.note = Some("run starting".into());
        Ok(s.checkpoint())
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
            self.pump
                .send(Op::EditPlan {
                    request_id: gate.request_id.clone(),
                    content: content.clone(),
                })
                .await?;
            // The gate stays open by design. Echo back the text just sent so
            // the host reads what it wrote; the daemon's re-render arrives on
            // the next envelope.
            let mut s = self.pump.state.lock().await;
            if let Some(gate) = s.gate.as_mut() {
                gate.plan_markdown = Some(content);
            }
            s.note = Some("plan edited; still awaiting your decision".into());
            return Ok(s.checkpoint());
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
        let mut s = self.pump.state.lock().await;
        s.gate = None;
        s.run = Run::Running;
        s.note = Some(if approve { "approved" } else { "denied" }.into());
        Ok(s.checkpoint())
    }

    /// Cancel the run, or one job.
    pub async fn stop(&self, job: Option<String>) -> Result<Envelope> {
        if let Some(job) = job {
            // Detached jobs land with `design/28` § Gap 2; until then there is
            // no id that could match, and saying so is better than pretending.
            bail!("no job with id `{job}` (detached jobs are not implemented yet)");
        }
        self.pump.send(Op::AgentCancel).await?;
        let mut s = self.pump.state.lock().await;
        s.gate = None;
        s.note = Some("cancelling".into());
        // The loop unwinds asynchronously and appends its own closing entry;
        // `run` therefore stays as it is until the pump sees that. Reporting
        // `idle` here would be a guess.
        Ok(s.checkpoint())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::envelope::{Gate, State};
    use crate::mcp::state::Shared;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{mpsc, Mutex};

    struct Detached {
        call: Call,
        state: Arc<Mutex<Shared>>,
        ops: mpsc::Receiver<Op>,
    }

    /// A `Call` wired to a channel instead of a daemon.
    fn detached() -> Detached {
        let state = Arc::new(Mutex::new(Shared::default()));
        let (ops_tx, ops_rx) = mpsc::channel(4);
        Detached {
            call: Call {
                pump: Handle::for_test(state.clone(), ops_tx),
            },
            state,
            ops: ops_rx,
        }
    }

    fn plan_gate() -> Gate {
        Gate::new(
            "r1".into(),
            "plan.create".into(),
            String::new(),
            Some("4 steps".into()),
            Some("# Plan\n".into()),
        )
    }

    /// Every tool must answer promptly — the whole point of the surface. A
    /// generous bound still fails loudly if anything starts waiting again.
    async fn quickly<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(2), f)
            .await
            .expect("tools must not block")
    }

    #[tokio::test]
    async fn start_returns_running_without_waiting_for_anything() {
        let mut d = detached();

        let envelope = quickly(d.call.start("compare 3 classifiers".into()))
            .await
            .expect("start");
        assert_eq!(envelope.state, State::Running);
        // The op really was queued, and it is the run op.
        match d.ops.try_recv().expect("an op") {
            Op::AgentRun { prompt } => assert_eq!(prompt, "compare 3 classifiers"),
            other => panic!("expected agent_run, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_is_refused_while_busy_or_gated() {
        let d = detached();
        d.state.lock().await.run = Run::Running;
        let err = quickly(d.call.start("again".into()))
            .await
            .expect_err("busy");
        assert!(err.to_string().contains("state=running"), "{err}");

        {
            let mut s = d.state.lock().await;
            s.run = Run::Gated;
            s.gate = Some(plan_gate());
        }
        let err = quickly(d.call.start("again".into()))
            .await
            .expect_err("gated");
        assert!(err.to_string().contains("state=gate"), "{err}");
        assert!(err.to_string().contains("skope_resolve"), "{err}");
    }

    #[tokio::test]
    async fn a_blank_prompt_never_reaches_the_daemon() {
        let mut d = detached();
        let err = quickly(d.call.start("   ".into()))
            .await
            .expect_err("blank prompt");
        assert!(err.to_string().contains("empty"), "{err}");
        assert!(d.ops.try_recv().is_err(), "nothing should have been sent");
    }

    #[tokio::test]
    async fn approving_clears_the_gate_and_reports_running() {
        let mut d = detached();
        {
            let mut s = d.state.lock().await;
            s.run = Run::Gated;
            s.gate = Some(plan_gate());
        }

        let envelope = quickly(d.call.resolve("approve", None))
            .await
            .expect("resolve");
        assert_eq!(envelope.state, State::Running);
        assert!(envelope.gate.is_none());
        assert!(matches!(d.ops.try_recv(), Ok(Op::ApprovePlan { .. })));
    }

    #[tokio::test]
    async fn editing_keeps_the_gate_open_with_the_new_text() {
        let mut d = detached();
        {
            let mut s = d.state.lock().await;
            s.run = Run::Gated;
            s.gate = Some(plan_gate());
        }

        let envelope = quickly(d.call.resolve("edit", Some("# Plan\n## 01_x\n".into())))
            .await
            .expect("resolve");
        // Non-terminal: still parked, and carrying what the host just wrote.
        assert_eq!(envelope.state, State::Gate);
        let gate = envelope.gate.expect("gate");
        assert_eq!(gate.plan_markdown.as_deref(), Some("# Plan\n## 01_x\n"));
        assert!(matches!(d.ops.try_recv(), Ok(Op::EditPlan { .. })));
    }

    #[tokio::test]
    async fn edit_is_refused_on_a_write_gate_and_without_text() {
        let mut d = detached();
        {
            let mut s = d.state.lock().await;
            s.run = Run::Gated;
            s.gate = Some(Gate::new(
                "r2".into(),
                "file_edit".into(),
                "src/model.py".into(),
                None,
                None,
            ));
        }
        let err = quickly(d.call.resolve("edit", Some("# Plan".into())))
            .await
            .expect_err("write gate");
        assert!(err.to_string().contains("plan gates only"), "{err}");

        d.state.lock().await.gate = Some(plan_gate());
        let err = quickly(d.call.resolve("edit", None))
            .await
            .expect_err("no text");
        assert!(err.to_string().contains("requires plan"), "{err}");
        assert!(d.ops.try_recv().is_err(), "nothing should have been sent");
    }

    #[tokio::test]
    async fn resolve_keeps_the_gate_when_the_send_fails() {
        let mut d = detached();
        {
            let mut s = d.state.lock().await;
            s.run = Run::Gated;
            s.gate = Some(plan_gate());
        }
        d.ops.close();

        let err = quickly(d.call.resolve("approve", None))
            .await
            .expect_err("send must fail");
        assert!(err.to_string().contains("lost its daemon"), "{err}");
        // Still ours to resolve: clearing it before a failed send would strand
        // the run, since the gate's journal entry is behind our cursor.
        let s = d.state.lock().await;
        assert!(s.gate.is_some());
        assert_eq!(s.run, Run::Gated);
    }

    #[tokio::test]
    async fn resolve_without_a_gate_says_so() {
        let d = detached();
        let err = quickly(d.call.resolve("approve", None))
            .await
            .expect_err("no gate");
        assert!(err.to_string().contains("no gate pending"), "{err}");
    }

    #[tokio::test]
    async fn stop_sends_the_cancel_and_does_not_guess_the_outcome() {
        let mut d = detached();
        d.state.lock().await.run = Run::Running;

        let envelope = quickly(d.call.stop(None)).await.expect("stop");
        assert!(matches!(d.ops.try_recv(), Ok(Op::AgentCancel)));
        // The loop unwinds asynchronously, so the state is still `running`
        // rather than an optimistic `idle`.
        assert_eq!(envelope.state, State::Running);
        assert_eq!(envelope.note.as_deref(), Some("cancelling"));
    }

    #[tokio::test]
    async fn stopping_an_unknown_job_is_an_error_not_a_pretence() {
        let d = detached();
        let err = quickly(d.call.stop(Some("j-01JC".into())))
            .await
            .expect_err("no such job");
        assert!(err.to_string().contains("no job with id"), "{err}");
    }

    #[tokio::test]
    async fn a_daemon_refusal_surfaces_in_the_next_envelope() {
        let d = detached();
        // The pump records a refusal of an op we sent; nothing is waiting for
        // it, so the next reply must carry it.
        d.state.lock().await.op_error = Some("an agent run is already in flight".into());

        let envelope = quickly(d.call.status()).await.expect("status");
        assert_eq!(envelope.since.errors.len(), 1, "{:?}", envelope.since);
        assert!(envelope.since.errors[0]
            .message
            .contains("already in flight"));
        // Delivered once, like the rest of the delta.
        let again = quickly(d.call.status()).await.expect("status");
        assert!(again.since.errors.is_empty());
    }
}
