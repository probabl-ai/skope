//! Op dispatcher.
//!
//! Translates an incoming `Op` into an `OpOutcome` (events to send, plus an
//! optional subscription installation). The only side effect performed here
//! is `SessionHandle::append`, which writes to the journal and broadcasts
//! to subscribers. WS / IO concerns stay in `transport::ws`.

use tokio::sync::broadcast;
use tracing::{debug, error, info_span, warn, Instrument};
use ulid::Ulid;

use crate::core::session::SessionHandle;
use crate::fs::journal::{Entry, PermissionDecisionKind};
use crate::kernel::proto::KernelCommand;
use crate::permissions::{Autonomy, Decision};
use crate::transport::proto::{Event, Op, PlanApprovalAction};

/// Result of dispatching a single op.
#[allow(clippy::large_enum_variant)] // Subscribe carries replay+ack, fine.
pub enum OpOutcome {
    /// Send these events to the client.
    Send(Vec<Event>),
    /// Install the receiver, then send the replay events followed by `ack`.
    Subscribe {
        receiver: broadcast::Receiver<Entry>,
        replay: Vec<Event>,
        ack: Event,
    },
}

pub async fn dispatch(state: &SessionHandle, op: Op) -> OpOutcome {
    debug!(op = op.name(), "op received");
    match op {
        Op::Hello { client } => {
            if let Some(c) = &client {
                debug!(client = %c, "hello");
            }
            let (plan, plan_warnings) = match state.plan_store().current() {
                Ok((p, w)) if !p.steps.is_empty() || !p.goal.is_empty() || !w.is_empty() => {
                    (Some(p), w)
                }
                _ => (None, Vec::new()),
            };
            let (backlog, backlog_warnings) = match state.backlog_store().current() {
                Ok((b, w)) if !b.items.is_empty() || !w.is_empty() => (Some(b), w),
                _ => (None, Vec::new()),
            };
            OpOutcome::Send(vec![Event::Welcome {
                session_id: state.session_id().to_string(),
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                plan,
                plan_warnings,
                backlog,
                backlog_warnings,
            }])
        }
        Op::Subscribe { from } => subscribe(state, from),
        Op::Append { entry } => match state.append(*entry).await {
            Ok(entry) => {
                debug!(
                    entry_id = %entry.id,
                    entry_type = entry.kind.type_name(),
                    "appended"
                );
                OpOutcome::Send(Vec::new())
            }
            Err(e) => {
                error!(error = %e, "append failed");
                OpOutcome::Send(vec![Event::Error {
                    message: format!("append failed: {e}"),
                    op: Some("append".into()),
                }])
            }
        },
        Op::Ping => OpOutcome::Send(vec![Event::Pong]),
        Op::Status => OpOutcome::Send(vec![Event::Status {
            pid: std::process::id(),
            session_id: state.session_id().to_string(),
            uptime_ms: state.uptime().as_millis() as u64,
            clients: state.client_count(),
            entries_in_session: state.read_all().len(),
        }]),
        Op::CellRun {
            cell_id,
            language,
            code,
        } => {
            // The user explicitly typed and ran this cell, so we treat it
            // as inherently approved by their click. We still respect the
            // cell-in-flight flag for serialization with agent cells.
            if !state.try_acquire_cell() {
                return OpOutcome::Send(vec![Event::Error {
                    message: "a cell is already running".into(),
                    op: Some("cell_run".into()),
                }]);
            }
            let cell_id = cell_id.unwrap_or_else(|| Ulid::new().to_string());
            let s = state.clone();
            let span = info_span!("cell_run", cell_id = %cell_id);
            tokio::spawn(
                async move {
                    if let Err(e) = s.cell_run(cell_id.clone(), language, code).await {
                        error!(error = %e, "cell_run driver failed");
                    }
                    s.release_cell();
                }
                .instrument(span),
            );
            // Result envelope is discarded for the user-driven path; the
            // agent path calls cell_run directly and uses the envelope.
            OpOutcome::Send(Vec::new())
        }
        Op::CellCancel { cell_id } => {
            debug!(cell_id = %cell_id, "cell_cancel");
            // Send a cooperative cancel command (no-op today) and a SIGINT.
            let _ = state.kernel().send(KernelCommand::Cancel { cell_id }).await;
            if let Err(e) = state.kernel().interrupt() {
                warn!(error = %e, "kernel interrupt failed");
            }
            OpOutcome::Send(Vec::new())
        }
        Op::ScriptCancel { script_id } => {
            debug!(?script_id, "script_cancel");
            state.cancel_script().await;
            OpOutcome::Send(Vec::new())
        }
        Op::AgentRun { prompt } => {
            let Some(provider) = state.provider() else {
                return OpOutcome::Send(vec![Event::Error {
                    message: format!("agent disabled — {}", crate::core::AGENT_DISABLED_HINT),
                    op: Some("agent_run".into()),
                }]);
            };
            let Some(cancel) = state.try_acquire_agent().await else {
                return OpOutcome::Send(vec![Event::Error {
                    message: "an agent run is already in flight".into(),
                    op: Some("agent_run".into()),
                }]);
            };
            let s = state.clone();
            let cfg = crate::agent::AgentConfig::from_skope(provider, state.config());
            tokio::spawn(async move {
                if let Err(e) = crate::agent::run_agent(s.clone(), cfg, prompt, cancel).await {
                    error!(error = %e, "agent run failed");
                    // Best-effort: without a journal entry the run dies
                    // invisibly and clients show "agent: running" forever.
                    if let Err(append_err) = s
                        .append(crate::fs::journal::EntryKind::Error {
                            message: format!("agent run failed: {e}"),
                            source: Some("agent".into()),
                        })
                        .await
                    {
                        error!(error = %append_err, "failed to journal agent run failure");
                    }
                }
                s.release_agent().await;
            });
            OpOutcome::Send(Vec::new())
        }
        Op::AgentCancel => {
            debug!("agent_cancel");
            state.cancel_agent().await;
            OpOutcome::Send(Vec::new())
        }
        Op::ApprovePermission {
            request_id,
            decision,
        } => {
            debug!(request_id = %request_id, ?decision, "approve_permission");
            let decision = match decision {
                PermissionDecisionKind::AllowOnce => Decision::AllowOnce,
                PermissionDecisionKind::AllowSession => Decision::AllowSession,
                PermissionDecisionKind::AllowAlways => Decision::AllowAlways,
                PermissionDecisionKind::Deny => Decision::Deny,
            };
            let delivered = state.prompter().resolve(&request_id, decision);
            if !delivered {
                debug!(
                    request_id = %request_id,
                    "approve_permission: no pending request (already resolved?)"
                );
            }
            OpOutcome::Send(Vec::new())
        }
        Op::ApprovePlan { request_id, action } => {
            debug!(request_id = %request_id, ?action, "approve_plan");
            let decision = match action {
                PlanApprovalAction::Approve => Decision::AllowOnce,
                PlanApprovalAction::Deny => Decision::Deny,
            };
            let delivered = state.prompter().resolve(&request_id, decision);
            if !delivered {
                debug!(
                    request_id = %request_id,
                    "approve_plan: no pending request (already resolved?)"
                );
            }
            OpOutcome::Send(Vec::new())
        }
        Op::EditPlan {
            request_id,
            content,
        } => {
            debug!(request_id = %request_id, "edit_plan");
            // Non-terminal: rewrite plan.md + re-broadcast, approval stays
            // pending. Does not resolve the prompter.
            let applied = state.edit_pending_plan(&request_id, &content);
            if !applied {
                debug!(
                    request_id = %request_id,
                    "edit_plan: no pending plan approval (already resolved?)"
                );
            }
            OpOutcome::Send(Vec::new())
        }
        Op::SetAutonomy { level } => {
            let parsed = match Autonomy::parse(&level) {
                Some(l) => l,
                None => {
                    return OpOutcome::Send(vec![Event::Error {
                        message: format!("invalid autonomy level: {level}"),
                        op: Some("set_autonomy".into()),
                    }]);
                }
            };
            if let Err(e) = state.set_autonomy(parsed).await {
                error!(error = %e, "set_autonomy failed");
                return OpOutcome::Send(vec![Event::Error {
                    message: format!("set_autonomy failed: {e}"),
                    op: Some("set_autonomy".into()),
                }]);
            }
            OpOutcome::Send(Vec::new())
        }
    }
}

fn subscribe(state: &SessionHandle, from: Option<String>) -> OpOutcome {
    // Subscribe BEFORE reading replay so entries appended during replay are
    // not dropped — the broadcast queues them on the receiver.
    let receiver = state.subscribe();
    let entries = match state.try_read_all() {
        Ok(entries) => entries,
        Err(e) => {
            warn!(error = %e, "subscribe: read journal failed");
            return OpOutcome::Send(vec![Event::Error {
                message: format!("failed to read session journal: {e}"),
                op: Some("subscribe".into()),
            }]);
        }
    };

    let start_idx = match &from {
        Some(id) => match entries.iter().position(|e| &e.id == id) {
            Some(pos) => pos + 1,
            None => {
                warn!(id = %id, "subscribe: unknown entry id");
                return OpOutcome::Send(vec![Event::Error {
                    message: format!("unknown entry id: {id}"),
                    op: Some("subscribe".into()),
                }]);
            }
        },
        None => 0,
    };
    let slice = &entries[start_idx..];
    let replay: Vec<Event> = slice
        .iter()
        .cloned()
        .map(|entry| Event::JournalEntry {
            entry: Box::new(entry),
        })
        .collect();
    let ack = Event::Subscribed {
        from,
        replayed: replay.len(),
    };
    debug!(replayed = replay.len(), "subscribed");
    OpOutcome::Subscribe {
        receiver,
        replay,
        ack,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use crate::fs::journal::EntryKind;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Gate, PermissionStore};
    use std::env;
    use std::sync::Arc;
    use ulid::Ulid;

    /// Build a SessionHandle with a real kernel. Returns `None` if python
    /// is missing on the host (the test should skip).
    async fn tmp_state() -> Option<SessionHandle> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python).await.ok()?;
        let mut p = env::temp_dir();
        p.push(format!("skope-ops-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let store = Arc::new(PermissionStore::load(&ws).unwrap());
        let gate = Gate::new(store, Autonomy::default());
        let cfg = Arc::new(crate::config::SkopeConfig::default());
        Some(SessionHandle::new(ws, session, kernel, None, gate, cfg).unwrap())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_returns_welcome() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let out = dispatch(
            &s,
            Op::Hello {
                client: Some("test".into()),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => match &events[..] {
                [Event::Welcome { session_id, .. }] => {
                    assert_eq!(session_id, &s.session_id().to_string());
                }
                _ => panic!("unexpected events: {events:?}"),
            },
            _ => panic!("expected Send"),
        }
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_returns_pong() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let out = dispatch(&s, Op::Ping).await;
        match out {
            OpOutcome::Send(events) => assert!(matches!(events[..], [Event::Pong])),
            _ => panic!("expected Send"),
        }
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn append_writes_entry_and_emits_no_events() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let out = dispatch(
            &s,
            Op::Append {
                entry: Box::new(EntryKind::UserIntent { text: "hi".into() }),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => assert!(events.is_empty(), "got {events:?}"),
            _ => panic!("expected Send"),
        }
        assert_eq!(s.read_all().len(), 1);
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_replays_existing_entries() {
        let Some(s) = tmp_state().await else {
            return;
        };
        s.append(EntryKind::UserIntent { text: "a".into() })
            .await
            .unwrap();
        s.append(EntryKind::AgentText { text: "b".into() })
            .await
            .unwrap();
        let out = dispatch(&s, Op::Subscribe { from: None }).await;
        match out {
            OpOutcome::Subscribe { replay, ack, .. } => {
                assert_eq!(replay.len(), 2);
                match ack {
                    Event::Subscribed { replayed, .. } => assert_eq!(replayed, 2),
                    other => panic!("unexpected ack: {other:?}"),
                }
            }
            _ => panic!("expected Subscribe"),
        }
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_from_unknown_id_errors() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let out = dispatch(
            &s,
            Op::Subscribe {
                from: Some("01NOPE".into()),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => match &events[..] {
                [Event::Error { op, .. }] => assert_eq!(op.as_deref(), Some("subscribe")),
                _ => panic!("unexpected events: {events:?}"),
            },
            _ => panic!("expected Send"),
        }
        s.kernel().shutdown().await.ok();
    }
}
