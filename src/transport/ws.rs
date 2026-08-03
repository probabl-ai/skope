//! Generic WebSocket session driver shared by UDS and TCP clients.
//!
//! Owns the per-connection select loop: races inbound WS frames against
//! the broadcast receiver (when subscribed), parses ops, hands them to
//! `core::ops::dispatch`, and sends the resulting events.

use anyhow::{Context, Result};
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, info, warn};

use crate::core::ops::{dispatch, OpOutcome};
use crate::core::{ControlEvent, Daemon};
use crate::fs::session_log::ValidatedRecord;
use crate::transport::proto::{Event, Op};

pub async fn drive<S>(daemon: Daemon, ws: WebSocketStream<S>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    info!("connected");
    let (mut writer, mut reader) = ws.split();
    let mut sub: Option<broadcast::Receiver<ValidatedRecord>> = None;
    // The durable high-water mark included in the most recent replay. The
    // receiver was installed before reading the log, so it may hold records
    // already present in that replay.
    let mut replay_through_seq: Option<u64> = None;
    // Connection-local handle, only used to own the live receiver. Ops
    // resolve `daemon.current()` themselves; this is refreshed whenever a
    // session swap is announced on the control channel.
    let mut state = daemon.current();
    let mut live = state.subscribe_live();
    let mut control = daemon.subscribe_control();

    // `tokio::sync::broadcast` doesn't replay history to subscribers that
    // connect after a send. The startup provider probe runs in the
    // background and emits `AgentProviderStatus` once it resolves, so
    // any client that arrives after that point would otherwise never
    // learn the agent's real state. The session caches the latest
    // status; forward it now so late subscribers get the same view as
    // early ones.
    if let Some(ev) = state.current_provider_status() {
        let ev: Event = ev.into();
        if send_event(&mut writer, &ev).await.is_err() {
            return Ok(());
        }
    }

    loop {
        let next_broadcast = async {
            match sub.as_mut() {
                Some(rx) => Some(rx.recv().await),
                None => std::future::pending::<Option<_>>().await,
            }
        };

        // No `biased`: under sustained broadcast/live traffic (agent
        // streaming) a biased poll order would starve inbound ops —
        // including AgentCancel, the one op the user needs exactly when
        // output is heaviest. Random polling keeps every arm live.
        tokio::select! {
            ctrl = control.recv() => {
                // A session swap (or control-channel lag) → re-bind to the
                // new session's live channel, drop the old journal receiver
                // (the client re-subscribes after `session_changed`), and
                // tell the client to re-bootstrap.
                let session_id = match ctrl {
                    Ok(ControlEvent::SessionChanged { session_id }) => session_id,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        daemon.current().session_id().to_string()
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                state = daemon.current();
                live = state.subscribe_live();
                sub = None;
                replay_through_seq = None;
                if send_event(&mut writer, &Event::SessionChanged { session_id }).await.is_err() {
                    break;
                }
                // Re-push the new session's cached provider status so the
                // agent badge is correct on the freshly-bootstrapped client.
                if let Some(ev) = state.current_provider_status() {
                    let ev: Event = ev.into();
                    if send_event(&mut writer, &ev).await.is_err() {
                        break;
                    }
                }
            }
            broadcast_msg = next_broadcast => {
                match broadcast_msg {
                    Some(Ok(record)) => {
                        if replay_through_seq.is_some_and(|seq| record.sequence().get() <= seq) {
                            continue;
                        }
                        replay_through_seq = Some(record.sequence().get());
                        let ev = Event::SessionRecord {
                            session_id: daemon.current().session_id().to_string(),
                            record: Box::new(record.record().clone()),
                        };
                        if send_event(&mut writer, &ev).await.is_err() {
                            break;
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                        warn!(skipped, "client lagged on broadcast");
                        let ev = Event::Lagged {
                            stream: "journal".into(),
                            skipped,
                        };
                        if send_event(&mut writer, &ev).await.is_err() {
                            break;
                        }
                    }
                    Some(Err(broadcast::error::RecvError::Closed)) | None => break,
                }
            }
            live_msg = live.recv() => {
                match live_msg {
                    Ok(live_ev) => {
                        let ev: Event = live_ev.into();
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "client lagged on live events");
                        let ev = Event::Lagged {
                            stream: "live".into(),
                            skipped,
                        };
                        if send_event(&mut writer, &ev).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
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
                if !handle_ws_message(
                    &daemon,
                    &mut writer,
                    &mut sub,
                    &mut replay_through_seq,
                    msg,
                ).await? {
                    break;
                }
            }
        }
    }

    info!("disconnected");
    Ok(())
}

/// Returns `Ok(false)` to disconnect (close frame received).
async fn handle_ws_message<S>(
    daemon: &Daemon,
    writer: &mut SplitSink<WebSocketStream<S>, Message>,
    sub: &mut Option<broadcast::Receiver<ValidatedRecord>>,
    replay_through_seq: &mut Option<u64>,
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
            match dispatch(daemon, op).await {
                OpOutcome::Send(events) => {
                    for ev in events {
                        send_event(writer, &ev).await?;
                    }
                }
                OpOutcome::Subscribe {
                    receiver,
                    replay,
                    ack,
                    through_seq,
                } => {
                    for ev in replay {
                        send_event(writer, &ev).await?;
                    }
                    send_event(writer, &ack).await?;
                    *sub = Some(receiver);
                    // The receiver was installed before the replay snapshot;
                    // skip its queued copies through this durable boundary.
                    // New records have strictly higher sequences.
                    *replay_through_seq = Some(through_seq);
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
            // Pong failure means the socket is dead; disconnect
            // instead of looping on it.
            return Ok(writer.send(Message::Pong(p)).await.is_ok());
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
