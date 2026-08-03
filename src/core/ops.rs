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
use crate::core::Daemon;
use crate::fs::session_log::{
    AuditEvent, LogFormat, LogHeader, LogVersion, PermissionDecision, ValidatedRecord,
};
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
        receiver: broadcast::Receiver<ValidatedRecord>,
        replay: Vec<Event>,
        ack: Event,
        through_seq: u64,
    },
}

pub async fn dispatch(daemon: &Daemon, op: Op) -> OpOutcome {
    debug!(op = op.name(), "op received");
    // Resolve the active session per-op so an op that arrives between a
    // session swap and this connection's control-event wakeup still lands
    // on the new session.
    let state = daemon.current();
    let state = &state;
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
                context: state.context_status(),
            }])
        }
        Op::Subscribe {
            session_id,
            after_seq,
        } => subscribe(state, session_id, after_seq),
        Op::Append { entry: _ } if state.handoff_in_progress() => {
            OpOutcome::Send(vec![Event::Error {
                message: "a context handoff is in progress".into(),
                op: Some("append".into()),
            }])
        }
        Op::Append { entry } => match state.append(*entry).await {
            Ok(entry) => {
                debug!(
                    entry_id = %entry.id(),
                    entry_type = match entry.event() {
                        crate::fs::session_log::Event::Audit { event, .. } => event.type_name(),
                        _ => "session_event",
                    },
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
            entries_in_session: state.replay_records().map_or(0, |records| records.len()),
            context: state.context_status(),
        }]),
        Op::CellRun {
            cell_id,
            language,
            code,
        } => {
            if state.handoff_in_progress() {
                return OpOutcome::Send(vec![Event::Error {
                    message: "a context handoff is in progress".into(),
                    op: Some("cell_run".into()),
                }]);
            }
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
            let Some(_provider) = state.provider() else {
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
            let daemon = daemon.clone();
            tokio::spawn(async move {
                let target = if s.rollover_pending() {
                    match daemon.rollover(cancel.clone()).await {
                        Ok(target) => target,
                        Err(e) => {
                            error!(error = %e, "context rollover failed");
                            if let Err(append_err) = s
                                .append(AuditEvent::Error {
                                    message: format!("context rollover failed: {e}"),
                                    source: Some("agent".into()),
                                })
                                .await
                            {
                                error!(error = %append_err, "failed to journal rollover failure");
                            }
                            s.release_agent().await;
                            return;
                        }
                    }
                } else {
                    s.clone()
                };
                let Some(provider) = target.provider() else {
                    target.release_agent().await;
                    return;
                };
                let cfg = crate::agent::AgentConfig::from_skope(provider, target.config());
                if let Err(e) = crate::agent::run_agent(target.clone(), cfg, prompt, cancel).await {
                    error!(error = %e, "agent run failed");
                    // Best-effort: without a journal entry the run dies
                    // invisibly and clients show "agent: running" forever.
                    if let Err(append_err) = target
                        .append(AuditEvent::Error {
                            message: format!("agent run failed: {e}"),
                            source: Some("agent".into()),
                        })
                        .await
                    {
                        error!(error = %append_err, "failed to journal agent run failure");
                    }
                }
                target.release_agent().await;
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
            if state.handoff_in_progress() {
                return OpOutcome::Send(vec![Event::Error {
                    message: "a context handoff is in progress".into(),
                    op: Some("approve_permission".into()),
                }]);
            }
            debug!(request_id = %request_id, ?decision, "approve_permission");
            let decision = match decision {
                PermissionDecision::AllowOnce => Decision::AllowOnce,
                PermissionDecision::AllowSession => Decision::AllowSession,
                PermissionDecision::AllowAlways => Decision::AllowAlways,
                PermissionDecision::Deny => Decision::Deny,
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
            if state.handoff_in_progress() {
                return OpOutcome::Send(vec![Event::Error {
                    message: "a context handoff is in progress".into(),
                    op: Some("approve_plan".into()),
                }]);
            }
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
            if state.handoff_in_progress() {
                return OpOutcome::Send(vec![Event::Error {
                    message: "a context handoff is in progress".into(),
                    op: Some("edit_plan".into()),
                }]);
            }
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
            if state.handoff_in_progress() {
                return OpOutcome::Send(vec![Event::Error {
                    message: "a context handoff is in progress".into(),
                    op: Some("set_autonomy".into()),
                }]);
            }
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
        Op::KernelReset => {
            // Success is observed via the broadcast `kernel_restarted`
            // journal entry, not a direct reply — one code path for every
            // client. Only the refusal/failure comes back to the caller.
            match daemon.kernel_reset().await {
                Ok(()) => OpOutcome::Send(Vec::new()),
                Err(e) => OpOutcome::Send(vec![Event::Error {
                    message: format!("{e}"),
                    op: Some("kernel_reset".into()),
                }]),
            }
        }
        Op::SessionList => {
            let sessions = match daemon.workspace().list_session_meta() {
                Ok(s) => s,
                Err(e) => {
                    return OpOutcome::Send(vec![Event::Error {
                        message: format!("list sessions: {e}"),
                        op: Some("session_list".into()),
                    }]);
                }
            };
            OpOutcome::Send(vec![Event::SessionList {
                current: state.session_id().to_string(),
                sessions,
            }])
        }
        Op::SessionSwitch { session } => {
            // On success the daemon broadcasts `SessionChanged`; the
            // initiator learns the new id via that same control event, so
            // no direct reply here. Refusals/failures come back as errors.
            match daemon.session_switch(session).await {
                Ok(_) => OpOutcome::Send(Vec::new()),
                Err(e) => OpOutcome::Send(vec![Event::Error {
                    message: format!("{e}"),
                    op: Some("session_switch".into()),
                }]),
            }
        }
    }
}

fn subscribe(state: &SessionHandle, session_id: String, after_seq: Option<u64>) -> OpOutcome {
    // Subscribe BEFORE reading replay so entries appended during replay are
    // not dropped — the broadcast queues them on the receiver.
    let receiver = state.subscribe_records();
    let records = match state.replay_records() {
        Ok(records) => records,
        Err(e) => {
            warn!(error = %e, "subscribe: read journal failed");
            return OpOutcome::Send(vec![Event::SessionReplayRejected {
                session_id,
                after_seq,
                reason: "corrupt_log".into(),
            }]);
        }
    };

    if session_id != state.session_id().to_string() {
        return OpOutcome::Send(vec![Event::SessionReplayRejected {
            session_id,
            after_seq,
            reason: "session_mismatch".into(),
        }]);
    }

    let tail = records.last().map_or(0, |record| record.record().seq.get());
    if matches!(after_seq, Some(0)) || after_seq.is_some_and(|seq| seq > tail) {
        warn!(?after_seq, tail, "subscribe: invalid sequence cursor");
        return OpOutcome::Send(vec![Event::SessionReplayRejected {
            session_id,
            after_seq,
            reason: "invalid_cursor".into(),
        }]);
    };

    let mut replay = vec![Event::SessionLogHeader {
        header: LogHeader {
            format: LogFormat::SkopeSession,
            version: LogVersion::V1,
            session_id: *state.session_id(),
        },
    }];
    replay.extend(
        records
            .iter()
            .filter(|record| after_seq.is_none_or(|seq| record.record().seq.get() > seq))
            .map(|record| Event::SessionRecord {
                session_id: state.session_id().to_string(),
                record: Box::new(record.record().clone()),
            }),
    );
    let replayed = replay.len() - 1;
    let ack = Event::SessionReplayComplete {
        session_id: state.session_id().to_string(),
        through_seq: tail,
        replayed,
    };
    debug!(replayed, tail, "subscribed");
    OpOutcome::Subscribe {
        receiver,
        replay,
        ack,
        through_seq: tail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{resolve_session, SessionId, WorkspacePaths};
    use crate::fs::session_log::{AuditEvent, Event as SessionEvent, SessionLog};
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Gate, PermissionStore};
    use std::env;
    use std::sync::Arc;
    use ulid::Ulid;

    /// Build a `Daemon` (wrapping a real-kernel session) for dispatch tests.
    /// Returns `None` if python is missing on the host (the test skips).
    async fn tmp_daemon() -> Option<Daemon> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python.clone()).await.ok()?;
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
        let state =
            SessionHandle::new(ws.clone(), session, kernel, None, gate, cfg.clone()).unwrap();
        Some(Daemon::new(
            ws,
            python,
            cfg,
            state,
            "127.0.0.1:0".parse().unwrap(),
        ))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_returns_welcome() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let out = dispatch(
            &d,
            Op::Hello {
                client: Some("test".into()),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => match &events[..] {
                [Event::Welcome { session_id, .. }] => {
                    assert_eq!(session_id, &d.current().session_id().to_string());
                }
                _ => panic!("unexpected events: {events:?}"),
            },
            _ => panic!("expected Send"),
        }
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ping_returns_pong() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let out = dispatch(&d, Op::Ping).await;
        match out {
            OpOutcome::Send(events) => assert!(matches!(events[..], [Event::Pong])),
            _ => panic!("expected Send"),
        }
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn append_writes_entry_and_emits_no_events() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let out = dispatch(
            &d,
            Op::Append {
                entry: Box::new(AuditEvent::UserIntent { text: "hi".into() }),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => assert!(events.is_empty(), "got {events:?}"),
            _ => panic!("expected Send"),
        }
        assert_eq!(d.current().replay_records().unwrap().len(), 4);
        let session_log = d.workspace().session_log_file(d.current().session_id());
        let log = SessionLog::open(&session_log, *d.current().session_id()).unwrap();
        assert!(matches!(
            log.replay().unwrap().as_slice(),
            [.., record] if matches!(record.event(), SessionEvent::Audit {
                event: AuditEvent::UserIntent { text },
                ..
            } if text == "hi")
        ));
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handoff_rejects_mutations_but_status_remains_available() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        assert!(d.current().try_begin_handoff());
        let append = dispatch(
            &d,
            Op::Append {
                entry: Box::new(AuditEvent::UserIntent {
                    text: "race".into(),
                }),
            },
        )
        .await;
        assert!(
            matches!(append, OpOutcome::Send(events) if matches!(events.as_slice(), [Event::Error { op: Some(op), .. }] if op == "append"))
        );
        assert!(
            matches!(dispatch(&d, Op::Status).await, OpOutcome::Send(events) if matches!(events.as_slice(), [Event::Status { .. }]))
        );
        d.current().end_handoff();
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handoff_admission_rejects_an_occupied_cell_and_blocks_new_cells() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let state = d.current();
        assert!(state.try_acquire_cell());
        assert!(!state.try_begin_handoff());
        state.release_cell();
        assert!(state.try_begin_handoff());
        assert!(!state.try_acquire_cell());
        state.end_handoff();
        state.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_replays_existing_entries() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let s = d.current();
        s.append(AuditEvent::UserIntent { text: "a".into() })
            .await
            .unwrap();
        s.append(AuditEvent::AgentText { text: "b".into() })
            .await
            .unwrap();
        let out = dispatch(
            &d,
            Op::Subscribe {
                session_id: d.current().session_id().to_string(),
                after_seq: None,
            },
        )
        .await;
        match out {
            OpOutcome::Subscribe { replay, ack, .. } => {
                assert!(matches!(
                    replay.first(),
                    Some(Event::SessionLogHeader { .. })
                ));
                assert_eq!(replay.len(), 6);
                match ack {
                    Event::SessionReplayComplete {
                        replayed,
                        through_seq,
                        ..
                    } => {
                        assert_eq!(replayed, 5);
                        assert_eq!(through_seq, 5);
                    }
                    other => panic!("unexpected ack: {other:?}"),
                }
            }
            _ => panic!("expected Subscribe"),
        }
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_rejects_invalid_sequence_cursor() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let out = dispatch(
            &d,
            Op::Subscribe {
                session_id: d.current().session_id().to_string(),
                after_seq: Some(99),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => match &events[..] {
                [Event::SessionReplayRejected { reason, .. }] => {
                    assert_eq!(reason, "invalid_cursor")
                }
                _ => panic!("unexpected events: {events:?}"),
            },
            _ => panic!("expected Send"),
        }
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_list_returns_current_and_sessions() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let out = dispatch(&d, Op::SessionList).await;
        match out {
            OpOutcome::Send(events) => match &events[..] {
                [Event::SessionList { current, sessions }] => {
                    assert_eq!(current, &d.current().session_id().to_string());
                    assert!(
                        sessions.iter().any(|m| &m.id == current),
                        "current session should appear in the list"
                    );
                }
                _ => panic!("unexpected events: {events:?}"),
            },
            _ => panic!("expected Send"),
        }
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_switch_to_unknown_id_errors() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let out = dispatch(
            &d,
            Op::SessionSwitch {
                session: Some(uuid::Uuid::now_v7().to_string()),
            },
        )
        .await;
        match out {
            OpOutcome::Send(events) => match &events[..] {
                [Event::Error { op, message }] => {
                    assert_eq!(op.as_deref(), Some("session_switch"));
                    assert!(message.contains("unknown session"), "got {message}");
                }
                _ => panic!("unexpected events: {events:?}"),
            },
            _ => panic!("expected Send"),
        }
        d.current().kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_switch_creates_new_and_swaps() {
        let Some(d) = tmp_daemon().await else {
            return;
        };
        let original = *d.current().session_id();
        let mut control = d.subscribe_control();
        let out = dispatch(&d, Op::SessionSwitch { session: None }).await;
        assert!(matches!(out, OpOutcome::Send(ref v) if v.is_empty()));
        // The daemon now points at a different session...
        assert_ne!(d.current().session_id(), &original);
        // ...and a SessionChanged control event was broadcast.
        match control.try_recv() {
            Ok(crate::core::ControlEvent::SessionChanged { session_id }) => {
                assert_eq!(session_id, d.current().session_id().to_string());
            }
            other => panic!("expected SessionChanged, got {other:?}"),
        }
        // Switching back to the original resumes it: a kernel_restarted
        // banner with reason session_resumed lands in its journal.
        let original_text = original.to_string();
        let _ = resolve_session(d.workspace(), Some(&original_text)).unwrap();
        dispatch(
            &d,
            Op::SessionSwitch {
                session: Some(original_text),
            },
        )
        .await;
        assert_eq!(d.current().session_id(), &original);
        let resumed = d
            .current()
            .replay_records()
            .unwrap()
            .into_iter()
            .any(|record| {
                matches!(
                    record.event(),
                    SessionEvent::Audit {
                        event: AuditEvent::KernelRestarted { .. },
                        ..
                    }
                )
            });
        assert!(
            resumed,
            "resumed session should record a kernel_restarted entry"
        );
        d.current().kernel().shutdown().await.ok();
    }
}
