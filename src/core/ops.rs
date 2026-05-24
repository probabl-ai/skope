//! Op dispatcher.
//!
//! Translates an incoming `Op` into an `OpOutcome` (events to send, plus an
//! optional subscription installation). The only side effect performed here
//! is `SessionHandle::append`, which writes to the notebook and broadcasts
//! to subscribers. WS / IO concerns stay in `transport::ws`.

use tokio::sync::broadcast;
use tracing::{debug, error, warn};

use crate::core::session::SessionHandle;
use crate::fs::notebook::Entry;
use crate::transport::proto::{Event, Op};

/// Result of dispatching a single op.
pub enum OpOutcome {
    /// Send these events to the client.
    Send(Vec<Event>),
    /// Install the receiver, then send the replay events followed by `ack`.
    Subscribe {
        receiver: broadcast::Receiver<Entry>,
        replay: Vec<Event>,
        ack: Event,
    },
    /// Close the connection. Currently unused; reserved for future
    /// permission/quit flows.
    #[allow(dead_code)]
    Disconnect,
}

pub async fn dispatch(state: &SessionHandle, op: Op) -> OpOutcome {
    debug!(op = op.name(), "op received");
    match op {
        Op::Hello { client } => {
            if let Some(c) = &client {
                debug!(client = %c, "hello");
            }
            OpOutcome::Send(vec![Event::Welcome {
                session_id: state.session_id().to_string(),
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_string(),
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
    }
}

fn subscribe(state: &SessionHandle, from: Option<String>) -> OpOutcome {
    // Subscribe BEFORE reading replay so entries appended during replay are
    // not dropped — the broadcast queues them on the receiver.
    let receiver = state.subscribe();
    let entries = state.read_all();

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
        .map(|entry| Event::NotebookEntry {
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
    use crate::fs::notebook::EntryKind;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use std::env;
    use ulid::Ulid;

    fn tmp_state() -> SessionHandle {
        let mut p = env::temp_dir();
        p.push(format!("skope-ops-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        SessionHandle::new(ws, session).unwrap()
    }

    #[tokio::test]
    async fn hello_returns_welcome() {
        let s = tmp_state();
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
    }

    #[tokio::test]
    async fn ping_returns_pong() {
        let s = tmp_state();
        let out = dispatch(&s, Op::Ping).await;
        match out {
            OpOutcome::Send(events) => assert!(matches!(events[..], [Event::Pong])),
            _ => panic!("expected Send"),
        }
    }

    #[tokio::test]
    async fn append_writes_entry_and_emits_no_events() {
        let s = tmp_state();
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
    }

    #[tokio::test]
    async fn subscribe_replays_existing_entries() {
        let s = tmp_state();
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
    }

    #[tokio::test]
    async fn subscribe_from_unknown_id_errors() {
        let s = tmp_state();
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
    }
}
