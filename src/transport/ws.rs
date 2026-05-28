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
use crate::core::session::LiveEvent;
use crate::core::SessionHandle;
use crate::fs::journal::Entry;
use crate::transport::proto::{Event, Op};

pub async fn drive<S>(state: SessionHandle, ws: WebSocketStream<S>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    info!("connected");
    let (mut writer, mut reader) = ws.split();
    let mut sub: Option<broadcast::Receiver<Entry>> = None;
    let mut live = state.subscribe_live();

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
                        let ev = Event::JournalEntry { entry: Box::new(entry) };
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
            live_msg = live.recv() => {
                match live_msg {
                    Ok(LiveEvent::CellStdout { cell_id, chunk }) => {
                        let ev = Event::CellStdout { cell_id, chunk };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::CellStderr { cell_id, chunk }) => {
                        let ev = Event::CellStderr { cell_id, chunk };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::ScriptStdout { script_id, chunk }) => {
                        let ev = Event::ScriptStdout { script_id, chunk };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::ScriptStderr { script_id, chunk }) => {
                        let ev = Event::ScriptStderr { script_id, chunk };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AgentToken { delta }) => {
                        let ev = Event::AgentToken { delta };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AgentProviderRequest {
                        turn, attempt, model, system, messages, tools,
                    }) => {
                        let ev = Event::AgentProviderRequest {
                            turn, attempt, model, system, messages, tools,
                        };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AgentProviderResponse {
                        turn, attempt, duration_ms, text, tool_uses,
                        input_tokens, output_tokens, stop_reason, error,
                    }) => {
                        let ev = Event::AgentProviderResponse {
                            turn, attempt, duration_ms, text, tool_uses,
                            input_tokens, output_tokens, stop_reason, error,
                        };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::PermissionPending {
                        request_id, tool, scope, rationale, plan, plan_markdown,
                    }) => {
                        let ev = Event::PermissionPending {
                            request_id, tool, scope, rationale, plan, plan_markdown,
                        };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::PermissionResolved { request_id, decision }) => {
                        let ev = Event::PermissionResolved { request_id, decision };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AutonomyChanged { level }) => {
                        let ev = Event::AutonomyChanged { level };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::PlanUpdated { plan, warnings }) => {
                        let ev = Event::PlanUpdated { plan, warnings };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::BacklogUpdated { backlog, warnings }) => {
                        let ev = Event::BacklogUpdated { backlog, warnings };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AgentProviderStatus { configured, ok, model, error }) => {
                        let ev = Event::AgentProviderStatus { configured, ok, model, error };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AgentTurnBudgetReset { iterations_used, resets_remaining }) => {
                        let ev = Event::AgentTurnBudgetReset { iterations_used, resets_remaining };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Ok(LiveEvent::AgentTurnBudgetExhausted { total_iterations, resets_used }) => {
                        let ev = Event::AgentTurnBudgetExhausted { total_iterations, resets_used };
                        if send_event(&mut writer, &ev).await.is_err() { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "client lagged on live events");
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
                if !handle_ws_message(&state, &mut writer, &mut sub, msg).await? {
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
    state: &SessionHandle,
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
            match dispatch(state, op).await {
                OpOutcome::Send(events) => {
                    for ev in events {
                        send_event(writer, &ev).await?;
                    }
                }
                OpOutcome::Subscribe {
                    receiver,
                    replay,
                    ack,
                } => {
                    for ev in replay {
                        send_event(writer, &ev).await?;
                    }
                    send_event(writer, &ack).await?;
                    *sub = Some(receiver);
                }
                OpOutcome::Disconnect => return Ok(false),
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
