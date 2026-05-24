//! UDS WebSocket server with structured tracing and a per-session broadcast.
//!
//! A single tokio task accepts UDS connections; each client gets its own
//! task that:
//! 1. Optionally replays the notebook from disk on `subscribe`.
//! 2. Subscribes to the broadcast channel for future entries.
//! 3. Handles `append` / `ping` / `status` ops inline.
//!
//! Append flow: write to JSONL via `NotebookWriter` (single owner behind a
//! Mutex), then publish on the broadcast channel. Order is preserved because
//! writes happen while holding the lock.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, error, info, info_span, warn, Instrument};

use crate::fs::notebook::{read_all, Entry, EntryKind, NotebookWriter};
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::transport::proto::{Event, Op};

/// Shared daemon state. Cloned cheaply into each client task.
#[derive(Clone)]
struct Shared {
    session: SessionId,
    notebook_path: PathBuf,
    writer: Arc<Mutex<NotebookWriter>>,
    broadcast: broadcast::Sender<Entry>,
    started_at: Instant,
    next_client_id: Arc<std::sync::atomic::AtomicU64>,
}

impl Shared {
    fn client_count(&self) -> usize {
        self.broadcast.receiver_count()
    }
}

/// Run the daemon until `shutdown` resolves. Returns when the listener has
/// been closed and remaining in-flight clients have ended.
pub async fn run<F>(
    workspace: WorkspacePaths,
    session: SessionId,
    sock: PathBuf,
    shutdown: F,
) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    let notebook_path = workspace.notebook_file(&session);
    let writer = NotebookWriter::for_session(&workspace, &session)?;
    let (tx, _rx) = broadcast::channel::<Entry>(1024);

    let shared = Shared {
        session: session.clone(),
        notebook_path,
        writer: Arc::new(Mutex::new(writer)),
        broadcast: tx,
        started_at: Instant::now(),
        next_client_id: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let _ = workspace; // currently unused beyond opening the writer; will be
                       // referenced again when snapshots/values land.

    let listener =
        UnixListener::bind(&sock).with_context(|| format!("bind UDS {}", sock.display()))?;
    info!(sock = %sock.display(), session = %session, "daemon listening");

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received");
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let id = shared
                            .next_client_id
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let s = shared.clone();
                        let span = info_span!("client", id = id);
                        tokio::spawn(
                            async move {
                                if let Err(e) = handle_client(s, stream).await {
                                    warn!(error = %e, "client task ended with error");
                                }
                            }
                            .instrument(span),
                        );
                    }
                    Err(e) => {
                        error!(error = %e, "accept failed");
                    }
                }
            }
        }
    }

    drop(listener);
    let _ = std::fs::remove_file(&sock);
    Ok(())
}

async fn handle_client(shared: Shared, stream: UnixStream) -> Result<()> {
    let ws = tokio_tungstenite::accept_async(stream)
        .await
        .context("ws handshake")?;
    info!("connected");

    let (mut writer, mut reader) = ws.split();
    // Hold a placeholder receiver until the client subscribes, then swap it
    // for a real one. Keeping `Option` lets us tell "not subscribed yet"
    // apart in `select!` below by using a dummy unreachable branch.
    let mut sub: Option<broadcast::Receiver<Entry>> = None;

    loop {
        // Helper future that resolves only when a real subscription exists.
        // When `sub` is None we replace it with a never-ready future to keep
        // the `select!` arm well-formed.
        let next_broadcast = async {
            match sub.as_mut() {
                Some(rx) => Some(rx.recv().await),
                None => std::future::pending::<Option<_>>().await,
            }
        };

        tokio::select! {
            biased;
            broadcast_msg = next_broadcast => {
                match broadcast_msg {
                    Some(Ok(entry)) => {
                        let ev = Event::NotebookEntry { entry: Box::new(entry) };
                        if send_event(&mut writer, &ev).await.is_err() {
                            break;
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                        warn!(skipped, "client lagged on broadcast");
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) | None => {
                        // Channel closed; daemon is shutting down.
                        break;
                    }
                }
            }
            ws_msg = reader.next() => {
                let msg = match ws_msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        warn!(error = %e, "read error");
                        break;
                    }
                    None => break,
                };
                if !handle_ws_message(&shared, &mut writer, &mut sub, msg).await? {
                    break;
                }
            }
        }
    }

    info!("disconnected");
    Ok(())
}

/// Handle a single inbound WS message. Returns `Ok(false)` to signal the
/// client should disconnect (close frame).
async fn handle_ws_message(
    shared: &Shared,
    writer: &mut futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<UnixStream>,
        Message,
    >,
    sub: &mut Option<broadcast::Receiver<Entry>>,
    msg: Message,
) -> Result<bool> {
    match msg {
        Message::Text(text) => {
            let op: Op = match serde_json::from_str(&text) {
                Ok(op) => op,
                Err(e) => {
                    warn!(error = %e, payload = %text, "bad op");
                    let ev = Event::Error {
                        message: format!("invalid op: {e}"),
                        op: None,
                    };
                    send_event(writer, &ev).await?;
                    return Ok(true);
                }
            };
            let op_name = op_name(&op);
            debug!(op = op_name, "op received");

            match op {
                Op::Hello { client } => {
                    if let Some(c) = &client {
                        debug!(client = %c, "hello");
                    }
                    let ev = Event::Welcome {
                        session_id: shared.session.to_string(),
                        pid: std::process::id(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    };
                    send_event(writer, &ev).await?;
                }
                Op::Subscribe { from } => {
                    let entries = read_all(&shared.notebook_path).unwrap_or_else(|e| {
                        warn!(error = %e, "read notebook for replay failed; treating as empty");
                        Vec::new()
                    });
                    // Subscribe BEFORE sending replay so we don't drop
                    // entries appended during the catch-up window.
                    *sub = Some(shared.broadcast.subscribe());

                    let mut start_idx = 0;
                    if let Some(id) = &from {
                        if let Some(pos) = entries.iter().position(|e| &e.id == id) {
                            start_idx = pos + 1;
                        } else {
                            let ev = Event::Error {
                                message: format!("unknown entry id: {id}"),
                                op: Some("subscribe".into()),
                            };
                            send_event(writer, &ev).await?;
                            *sub = None;
                            return Ok(true);
                        }
                    }
                    let replayed_slice = &entries[start_idx..];
                    for entry in replayed_slice {
                        let ev = Event::NotebookEntry {
                            entry: Box::new(entry.clone()),
                        };
                        send_event(writer, &ev).await?;
                    }
                    let ev = Event::Subscribed {
                        from,
                        replayed: replayed_slice.len(),
                    };
                    send_event(writer, &ev).await?;
                    debug!(replayed = replayed_slice.len(), "subscribed");
                }
                Op::Append { entry } => match append_entry(shared, *entry).await {
                    Ok(entry) => {
                        debug!(
                            entry_id = %entry.id,
                            entry_type = entry_type_name(&entry.kind),
                            "appended"
                        );
                    }
                    Err(e) => {
                        error!(error = %e, "append failed");
                        let ev = Event::Error {
                            message: format!("append failed: {e}"),
                            op: Some("append".into()),
                        };
                        send_event(writer, &ev).await?;
                    }
                },
                Op::Ping => {
                    send_event(writer, &Event::Pong).await?;
                }
                Op::Status => {
                    let entries = read_all(&shared.notebook_path)
                        .map(|v| v.len())
                        .unwrap_or(0);
                    let ev = Event::Status {
                        pid: std::process::id(),
                        session_id: shared.session.to_string(),
                        uptime_ms: shared.started_at.elapsed().as_millis() as u64,
                        clients: shared.client_count(),
                        entries_in_session: entries,
                    };
                    send_event(writer, &ev).await?;
                }
            }
        }
        Message::Binary(_) => {
            let ev = Event::Error {
                message: "binary frames are not supported".into(),
                op: None,
            };
            send_event(writer, &ev).await?;
        }
        Message::Ping(p) => {
            writer.send(Message::Pong(p)).await.ok();
        }
        Message::Close(_) => {
            debug!("close frame received");
            return Ok(false);
        }
        _ => {}
    }
    Ok(true)
}

async fn send_event(
    writer: &mut futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<UnixStream>,
        Message,
    >,
    event: &Event,
) -> Result<()> {
    let text = serde_json::to_string(event).context("serialize event")?;
    writer.send(Message::Text(text)).await.context("ws send")?;
    Ok(())
}

async fn append_entry(shared: &Shared, kind: EntryKind) -> Result<Entry> {
    let entry = Entry::new(kind)?;
    {
        let writer = shared.writer.lock().await;
        writer.append(&entry)?;
    }
    let _ = shared.broadcast.send(entry.clone());
    Ok(entry)
}

fn op_name(op: &Op) -> &'static str {
    match op {
        Op::Hello { .. } => "hello",
        Op::Subscribe { .. } => "subscribe",
        Op::Append { .. } => "append",
        Op::Ping => "ping",
        Op::Status => "status",
    }
}

fn entry_type_name(kind: &EntryKind) -> &'static str {
    match kind {
        EntryKind::UserIntent { .. } => "user_intent",
        EntryKind::PlanProposed { .. } => "plan_proposed",
        EntryKind::PlanApproved { .. } => "plan_approved",
        EntryKind::AgentText { .. } => "agent_text",
        EntryKind::AgentReasoning { .. } => "agent_reasoning",
        EntryKind::CellStarted { .. } => "cell_started",
        EntryKind::CellExec { .. } => "cell_exec",
        EntryKind::CellAborted { .. } => "cell_aborted",
        EntryKind::FileAuthored { .. } => "file_authored",
        EntryKind::SkillLoaded { .. } => "skill_loaded",
        EntryKind::Approval { .. } => "approval",
        EntryKind::DoomLoop { .. } => "doom_loop",
        EntryKind::ToolCall { .. } => "tool_call",
        EntryKind::Error { .. } => "error",
    }
}
