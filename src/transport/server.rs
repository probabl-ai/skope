//! UDS + TCP WebSocket daemon.
//!
//! Two listeners share the same per-client handler:
//! - `UnixListener` at `state/sock` (CLI clients, integration tests).
//! - `TcpListener` on `127.0.0.1:<port>` (web UI in the browser).
//!
//! The handler is generic over `AsyncRead + AsyncWrite + Unpin`, so the
//! transport (UDS vs. TCP) is invisible to the protocol logic. The TCP
//! listener additionally serves a tiny HTTP surface for the embedded SPA;
//! see `tcp.rs`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, error, info, info_span, warn, Instrument};

use crate::fs::notebook::{read_all, Entry, EntryKind, NotebookWriter};
use crate::fs::session::{SessionId, WorkspacePaths};
use crate::transport::proto::{Event, Op};
use crate::transport::tcp;

/// Shared daemon state. Cloned cheaply into each client task.
#[derive(Clone)]
pub(crate) struct Shared {
    pub(crate) session: SessionId,
    pub(crate) notebook_path: PathBuf,
    pub(crate) writer: Arc<Mutex<NotebookWriter>>,
    pub(crate) broadcast: broadcast::Sender<Entry>,
    pub(crate) started_at: Instant,
    pub(crate) next_client_id: Arc<std::sync::atomic::AtomicU64>,
}

impl Shared {
    pub(crate) fn next_client_id(&self) -> u64 {
        self.next_client_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn client_count(&self) -> usize {
        self.broadcast.receiver_count()
    }
}

/// Run the daemon until `shutdown` resolves. The TCP listener uses the OS
/// to pick a free port (`tcp_port = 0` means "auto"); the chosen port is
/// logged and returned via the lock file (caller's responsibility).
pub async fn run<F>(
    workspace: WorkspacePaths,
    session: SessionId,
    sock: PathBuf,
    tcp_bind: std::net::SocketAddr,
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
    let _ = workspace;

    let uds = UnixListener::bind(&sock).with_context(|| format!("bind UDS {}", sock.display()))?;
    let tcp_listener = tokio::net::TcpListener::bind(tcp_bind)
        .await
        .with_context(|| format!("bind TCP {tcp_bind}"))?;
    let tcp_addr = tcp_listener.local_addr().context("read TCP local addr")?;

    info!(sock = %sock.display(), session = %session, "daemon listening (UDS)");
    info!(addr = %tcp_addr, "daemon listening (HTTP/WS) — open http://{tcp_addr}/");

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received");
                break;
            }
            accepted = uds.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let id = shared.next_client_id();
                        let s = shared.clone();
                        let span = info_span!("client", id = id, transport = "uds");
                        tokio::spawn(async move {
                            match tokio_tungstenite::accept_async(stream).await {
                                Ok(ws) => {
                                    if let Err(e) = handle_client(s, ws).await {
                                        warn!(error = %e, "client task ended with error");
                                    }
                                }
                                Err(e) => warn!(error = %e, "ws handshake failed"),
                            }
                        }.instrument(span));
                    }
                    Err(e) => error!(error = %e, "uds accept failed"),
                }
            }
            accepted = tcp_listener.accept() => {
                match accepted {
                    Ok((stream, peer)) => {
                        let id = shared.next_client_id();
                        let s = shared.clone();
                        let span = info_span!("client", id = id, transport = "tcp", peer = %peer);
                        tokio::spawn(async move {
                            if let Err(e) = tcp::handle_connection(s, stream).await {
                                warn!(error = %e, "tcp task ended with error");
                            }
                        }.instrument(span));
                    }
                    Err(e) => error!(error = %e, "tcp accept failed"),
                }
            }
        }
    }

    drop(uds);
    drop(tcp_listener);
    let _ = std::fs::remove_file(&sock);
    Ok(())
}

/// Generic client handler. Called after the WebSocket handshake completes,
/// regardless of underlying transport.
pub(crate) async fn handle_client<S>(shared: Shared, ws: WebSocketStream<S>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    info!("connected");
    let (mut writer, mut reader) = ws.split();
    let mut sub: Option<broadcast::Receiver<Entry>> = None;

    loop {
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
                    Some(Err(broadcast::error::RecvError::Closed)) | None => break,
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
async fn handle_ws_message<S>(
    shared: &Shared,
    writer: &mut SplitSink<WebSocketStream<S>, Message>,
    sub: &mut Option<broadcast::Receiver<Entry>>,
    msg: Message,
) -> Result<bool>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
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

async fn send_event<S>(
    writer: &mut SplitSink<WebSocketStream<S>, Message>,
    event: &Event,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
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
