//! Agent run driver.
//!
//! One `run_agent` invocation:
//! 1. Append the user's prompt as a `user_intent` entry.
//! 2. Loop: build the message list from the notebook, stream a provider
//!    turn (with exponential-backoff retries on transient errors), emit
//!    `LiveEvent::AgentToken` for deltas, accumulate text. If the turn
//!    ends with text, append `agent_text`; if it ends with a tool_use,
//!    dispatch the tool, observe the doom-loop detector, loop again. If
//!    the loop hits the iteration cap, stop with an `error` entry.
//! 3. On success or failure, append an `agent_turn` telemetry entry.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;
use tracing::{debug, info_span, warn, Instrument};

use crate::agent::context::{
    build_messages, dedupe_unchanged_reads, inject_env_block, inject_plan, ToolCallTrace,
    SYSTEM_PROMPT,
};
use crate::agent::doom::{DoomCheck, DoomLoopDetector};
use crate::agent::env_block::render_env_block;
use crate::agent::provider::{Message, MessageBlock, Provider, ProviderError, ProviderEvent, Role};
use crate::agent::tools::{dispatch as dispatch_tool, registry};
use crate::core::session::LiveEvent;
use crate::core::SessionHandle;
use crate::fs::notebook::EntryKind;

const MAX_ITERATIONS: u32 = 32;
const MAX_BACKOFF_ATTEMPTS: u32 = 4;
const INITIAL_BACKOFF_MS: u64 = 500;

/// Normalize a tool call into a stable string for the doom-loop detector.
/// Anthropic's API rejects conversations whose final message is an
/// assistant turn ("model does not support assistant message prefill").
/// This can happen when:
/// - the agent ends a turn with text-only and no plan/warnings are
///   injected (empty plan path),
/// - a notebook entry between iterations happens to be Assistant-typed
///   without producing any trailing user content.
///
/// Safety net: if the last message is Assistant, append a one-line user
/// "continue" message. The model picks up from there. No-op when the
/// last message is already User (most of the time).
fn ensure_user_last(messages: &mut Vec<Message>) {
    if let Some(last) = messages.last() {
        if last.role == Role::Assistant {
            messages.push(Message {
                role: Role::User,
                content: vec![MessageBlock::Text {
                    text: "continue".into(),
                }],
            });
        }
    }
}

/// Doom-loop key derived from *what came back*, not what was asked.
///
/// The old input-based key was easily defeated by tiny argument
/// variations (`glob data/*` → `glob data/**` → `glob data/**/*`): the
/// model spins on the same intent while the streak keeps resetting.
///
/// Keying on `(tool, outcome_tag)` catches the real failure mode:
/// "the world isn't changing." Three consecutive globs that all return
/// zero matches trip regardless of which pattern variant was used.
///
/// `outcome_tag`:
/// - `error`     → tool returned `is_error = true`
/// - `empty`     → glob/grep with zero matches
/// - `ok`        → everything else
fn doom_key_for_outcome(name: &str, outcome_content: &str, is_error: bool) -> String {
    let tag = if is_error {
        "error"
    } else if matches!(name, "glob" | "grep") && outcome_content.contains("matches=\"0\"") {
        "empty"
    } else {
        "ok"
    };
    format!("{name}::{tag}")
}

fn observe_capture(
    ev: &ProviderEvent,
    text: &mut String,
    tools: &mut Vec<serde_json::Value>,
    input_tokens: &mut Option<u32>,
    output_tokens: &mut Option<u32>,
    stop_reason: &mut Option<String>,
) {
    match ev {
        ProviderEvent::TextDelta { delta } => text.push_str(delta),
        ProviderEvent::ToolUse { id, name, input } => {
            tools.push(serde_json::json!({"id": id, "name": name, "input": input}));
        }
        ProviderEvent::Done {
            stop_reason: sr,
            input_tokens: it,
            output_tokens: ot,
        } => {
            *input_tokens = *it;
            *output_tokens = *ot;
            *stop_reason = Some(sr.clone());
        }
    }
}

#[derive(Clone)]
pub struct AgentConfig {
    pub provider: Arc<dyn Provider>,
    pub max_iterations: u32,
}

impl AgentConfig {
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            provider,
            max_iterations: MAX_ITERATIONS,
        }
    }
}

/// Run one agent turn end to end. Cancellation: drop the `cancel` token by
/// triggering it via `Notify` from another task; the loop checks it between
/// iterations and on provider events.
pub async fn run_agent(
    state: SessionHandle,
    cfg: AgentConfig,
    prompt: String,
    cancel: Arc<tokio::sync::Notify>,
) -> Result<()> {
    let span = info_span!("agent_run", model = %cfg.provider.model());
    run_agent_inner(state, cfg, prompt, cancel)
        .instrument(span)
        .await
}

async fn run_agent_inner(
    state: SessionHandle,
    cfg: AgentConfig,
    prompt: String,
    cancel: Arc<tokio::sync::Notify>,
) -> Result<()> {
    let started_at = std::time::Instant::now();
    state
        .append(EntryKind::UserIntent {
            text: prompt.clone(),
        })
        .await?;

    let tools = registry();
    let mut doom = DoomLoopDetector::new();
    let mut iterations: u32 = 0;
    let mut tool_calls: u32 = 0;
    let mut total_input: u32 = 0;
    let mut total_output: u32 = 0;
    let mut last_stop_reason: Option<String> = None;
    let mut cancelled = false;
    let mut traces: Vec<ToolCallTrace> = Vec::new();

    // Snapshot the workspace's top-level entries once per run. The
    // block is prepended to the first user message every iteration so
    // the model always sees "here is what's around" without us paying
    // for a fresh stat() per turn.
    let env_block = render_env_block(state.workspace().root());

    'outer: loop {
        if iterations >= cfg.max_iterations {
            state
                .append(EntryKind::Error {
                    message: format!("agent stopped: hit max iterations ({})", cfg.max_iterations),
                    source: Some("agent".into()),
                })
                .await?;
            break;
        }
        iterations += 1;

        let entries = state.read_all();
        // Collapse earlier read/glob/grep traces that are immediately
        // superseded by a later identical call. The newer trace is
        // what the model is going to act on; the earlier payload is
        // dead weight. Persists across turns by mutating the trace
        // list in place.
        dedupe_unchanged_reads(&mut traces);
        let mut messages = build_messages(&entries, &traces);
        messages = inject_env_block(messages, &env_block);
        if let Ok((plan, warnings)) = state.plan_store().current() {
            messages = inject_plan(messages, &plan, &warnings);
        }
        // Anthropic refuses requests that end with an assistant message
        // ("This model does not support assistant message prefill").
        // If the last message is assistant (no plan, no pending tool
        // result, no user text since), append a no-op user turn so the
        // model has something to respond to. Cheap; never wrong.
        ensure_user_last(&mut messages);

        // Stream one provider turn (with retry on transient errors).
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(64);
        let provider = cfg.provider.clone();
        let tools_cloned = tools.clone();
        let messages_for_call = messages.clone();
        let cancel_call = cancel.clone();
        let debug_state = state.clone();
        let turn_index = iterations;

        let call_task = tokio::spawn(async move {
            stream_with_retry(
                provider,
                SYSTEM_PROMPT,
                messages_for_call,
                tools_cloned,
                tx,
                cancel_call,
                debug_state,
                turn_index,
            )
            .await
        });

        let mut text_buf = String::new();
        let mut tool_use: Option<(String, String, serde_json::Value)> = None;

        loop {
            tokio::select! {
                biased;
                _ = cancel.notified() => {
                    drop(rx);
                    cancelled = true;
                    break 'outer;
                }
                ev = rx.recv() => {
                    let Some(ev) = ev else { break; };
                    match ev {
                        ProviderEvent::TextDelta { delta } => {
                            text_buf.push_str(&delta);
                            state.emit_live(LiveEvent::AgentToken { delta });
                        }
                        ProviderEvent::ToolUse { id, name, input } => {
                            tool_use = Some((id, name, input));
                        }
                        ProviderEvent::Done {
                            stop_reason,
                            input_tokens,
                            output_tokens,
                        } => {
                            if let Some(t) = input_tokens { total_input = total_input.saturating_add(t); }
                            if let Some(t) = output_tokens { total_output = total_output.saturating_add(t); }
                            last_stop_reason = Some(stop_reason);
                        }
                    }
                }
            }
        }

        let call_result = call_task.await;
        match call_result {
            Ok(Ok(())) => {}
            Ok(Err(ProviderError::Cancelled)) => {
                cancelled = true;
                break;
            }
            Ok(Err(e)) => {
                warn!(error = %e, "provider call failed");
                state
                    .append(EntryKind::Error {
                        message: format!("provider error: {e}"),
                        source: Some("agent".into()),
                    })
                    .await?;
                break;
            }
            Err(join_err) => {
                warn!(error = %join_err, "provider task panicked");
                state
                    .append(EntryKind::Error {
                        message: format!("provider task crashed: {join_err}"),
                        source: Some("agent".into()),
                    })
                    .await?;
                break;
            }
        }

        // Persist any text the assistant produced.
        if !text_buf.trim().is_empty() {
            state
                .append(EntryKind::AgentText {
                    text: text_buf.clone(),
                })
                .await?;
        }

        // If there was a tool call, dispatch it and loop. Otherwise the
        // turn is final.
        let Some((tool_id, tool_name, tool_input)) = tool_use else {
            break;
        };

        tool_calls = tool_calls.saturating_add(1);

        // Plan and backlog are bookkeeping, not work. They are exempt
        // from both the doom-loop detector (3× `plan(update)` in a row
        // is normal: close N, open N+1, correct a typo) and the
        // iteration cap (a long plan should not starve the work budget).
        let is_bookkeeping = matches!(tool_name.as_str(), "plan" | "backlog");
        if is_bookkeeping {
            // Refund the iteration we charged at the top of the loop.
            iterations = iterations.saturating_sub(1);
        }

        // Dispatch the tool. Outcome is rendered XML; the model will see it
        // via the next iteration's build_messages.
        debug!(tool = %tool_name, id = %tool_id, "dispatching tool");
        let outcome = match dispatch_tool(&state, &tool_name, tool_input.clone()).await {
            Ok(o) => o,
            Err(e) => {
                warn!(error = %e, "tool dispatch failed");
                state
                    .append(EntryKind::Error {
                        message: format!("tool {tool_name} failed: {e}"),
                        source: Some("agent".into()),
                    })
                    .await?;
                continue;
            }
        };

        // Doom-loop check, keyed on the *outcome*, not the input. The
        // input-keyed version is trivially defeated by argument jiggling
        // (`glob data/*` → `glob data/**` → `glob data/**/*`) — same
        // intent, same empty result, different key, streak resets.
        // Outcome-keyed catches the real symptom: nothing is changing.
        // Bookkeeping tools never feed the detector.
        if !is_bookkeeping {
            let key = doom_key_for_outcome(&tool_name, &outcome.content, outcome.is_error);
            match doom.observe(&key) {
                DoomCheck::Continue => {}
                DoomCheck::Tripped { repeats } => {
                    state
                        .append(EntryKind::DoomLoop {
                            tool: tool_name.clone(),
                            repeats,
                        })
                        .await?;
                    state
                        .append(EntryKind::UserIntent {
                            text: format!(
                                "[doom-loop detected: {repeats} identical {tool_name} calls; try a different approach or stop]"
                            ),
                        })
                        .await?;
                    // Re-arm the detector so a fresh streak is needed
                    // to trip again. Without this, the streak stays
                    // latched at 3+ and every subsequent call trips
                    // (or — if the model jiggles its key — the
                    // detector is silently stuck pointing at a stale
                    // streak that will never reset).
                    doom.reset();
                }
            }
        }
        // For lossy-summary tools (read/glob/grep), record an in-memory
        // trace so the next iteration can rebuild the tool_use+tool_result
        // pair. cell_run leaves entry_id None because the CellExec entry
        // on disk is self-contained.
        if let Some(entry_id) = outcome.entry_id.clone() {
            traces.push(ToolCallTrace {
                entry_id,
                tool_use_id: tool_id.clone(),
                tool_name: tool_name.clone(),
                tool_input: tool_input.clone(),
                tool_result_xml: outcome.content.clone(),
                is_error: outcome.is_error,
            });
        }
    }

    // Telemetry entry.
    let duration_ms = started_at.elapsed().as_millis() as u64;
    state
        .append(EntryKind::AgentTurn {
            model: cfg.provider.model().to_string(),
            input_tokens: (total_input > 0).then_some(total_input),
            output_tokens: (total_output > 0).then_some(total_output),
            duration_ms,
            stop_reason: if cancelled {
                Some("cancelled".into())
            } else {
                last_stop_reason
            },
            tool_calls: (tool_calls > 0).then_some(tool_calls),
        })
        .await?;

    Ok(())
}

/// Stream a single provider turn with exponential-backoff retries on
/// transient errors. Permanent errors and cancellation propagate.
///
/// Emits debug `LiveEvent::AgentProviderRequest` before each attempt and
/// `LiveEvent::AgentProviderResponse` after each completes (success or
/// failure). One pair per attempt.
#[allow(clippy::too_many_arguments)]
async fn stream_with_retry(
    provider: Arc<dyn Provider>,
    system: &'static str,
    messages: Vec<Message>,
    tools: Vec<crate::agent::provider::ToolSpec>,
    out: mpsc::Sender<ProviderEvent>,
    cancel: Arc<tokio::sync::Notify>,
    debug_state: crate::core::SessionHandle,
    turn: u32,
) -> Result<(), ProviderError> {
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;

        // Emit the debug "request" event for this attempt.
        let messages_json = serde_json::to_value(&messages).unwrap_or(serde_json::json!([]));
        let tools_json = serde_json::to_value(&tools).unwrap_or(serde_json::json!([]));
        debug_state.emit_live(LiveEvent::AgentProviderRequest {
            turn,
            attempt,
            model: provider.model().to_string(),
            system: system.to_string(),
            messages: messages_json,
            tools: tools_json,
        });
        let attempt_started = std::time::Instant::now();

        // Per-attempt accumulators for the response debug event.
        let (capture_tx, mut capture_rx) = mpsc::channel::<ProviderEvent>(64);
        let stream_messages = messages.clone();
        let stream_tools = tools.clone();
        let cancel_inner = cancel.clone();
        let provider_inner = provider.clone();
        let mut stream_task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_inner.notified() => Err(ProviderError::Cancelled),
                r = provider_inner.stream(system, stream_messages, stream_tools, capture_tx) => r,
            }
        });

        let mut attempt_text = String::new();
        let mut attempt_tools: Vec<serde_json::Value> = Vec::new();
        let mut attempt_input: Option<u32> = None;
        let mut attempt_output: Option<u32> = None;
        let mut attempt_stop: Option<String> = None;
        let mut caller_dropped = false;

        // Drive the stream task and tee events to both the caller and the
        // per-attempt capture, accumulating debug context as we go.
        let outcome: Result<(), ProviderError> = loop {
            tokio::select! {
                biased;
                joined = &mut stream_task => {
                    // Drain any remaining capture events before exiting.
                    while let Ok(ev) = capture_rx.try_recv() {
                        observe_capture(
                            &ev, &mut attempt_text, &mut attempt_tools,
                            &mut attempt_input, &mut attempt_output, &mut attempt_stop,
                        );
                        if !caller_dropped && out.send(ev).await.is_err() {
                            caller_dropped = true;
                        }
                    }
                    break match joined {
                        Ok(r) => r,
                        Err(join_err) => Err(ProviderError::Permanent(format!("task: {join_err}"))),
                    };
                }
                ev = capture_rx.recv() => {
                    if let Some(ev) = ev {
                        observe_capture(
                            &ev, &mut attempt_text, &mut attempt_tools,
                            &mut attempt_input, &mut attempt_output, &mut attempt_stop,
                        );
                        if !caller_dropped && out.send(ev).await.is_err() {
                            caller_dropped = true;
                        }
                    }
                }
            }
        };

        let duration_ms = attempt_started.elapsed().as_millis() as u64;
        let error_text = match &outcome {
            Ok(()) => None,
            Err(e) => Some(format!("{e}")),
        };
        debug_state.emit_live(LiveEvent::AgentProviderResponse {
            turn,
            attempt,
            duration_ms,
            text: attempt_text,
            tool_uses: serde_json::Value::Array(attempt_tools),
            input_tokens: attempt_input,
            output_tokens: attempt_output,
            stop_reason: attempt_stop,
            error: error_text,
        });

        match outcome {
            Ok(()) => return Ok(()),
            Err(e) if e.is_transient() && attempt < MAX_BACKOFF_ATTEMPTS => {
                let delay = Duration::from_millis(INITIAL_BACKOFF_MS << (attempt - 1));
                warn!(attempt, ?delay, error = %e, "transient provider error; backing off");
                tokio::time::sleep(delay).await;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{doom_key_for_outcome, ensure_user_last, Message, MessageBlock, Role};
    use crate::agent::doom::{DoomCheck, DoomLoopDetector};

    #[test]
    fn ensure_user_last_appends_when_last_is_assistant() {
        let mut msgs = vec![
            Message {
                role: Role::User,
                content: vec![MessageBlock::Text { text: "hi".into() }],
            },
            Message {
                role: Role::Assistant,
                content: vec![MessageBlock::Text {
                    text: "thinking…".into(),
                }],
            },
        ];
        ensure_user_last(&mut msgs);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2].role, Role::User);
    }

    #[test]
    fn ensure_user_last_no_op_when_last_is_user() {
        let mut msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }];
        ensure_user_last(&mut msgs);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn ensure_user_last_no_op_when_empty() {
        let mut msgs: Vec<Message> = Vec::new();
        ensure_user_last(&mut msgs);
        assert!(msgs.is_empty());
    }

    #[test]
    fn outcome_key_collapses_empty_glob_across_patterns() {
        // Three glob calls with different patterns, all returning zero
        // matches, must trip doom. This is the failure mode that the
        // old input-keyed detector missed.
        let mut d = DoomLoopDetector::new();
        let empty1 = "<glob pattern=\"data/*\" matches=\"0\">\n</glob>\n";
        let empty2 = "<glob pattern=\"data/**\" matches=\"0\">\n</glob>\n";
        let empty3 = "<glob pattern=\"src/**/*.py\" matches=\"0\">\n</glob>\n";
        assert!(matches!(
            d.observe(&doom_key_for_outcome("glob", empty1, false)),
            DoomCheck::Continue
        ));
        assert!(matches!(
            d.observe(&doom_key_for_outcome("glob", empty2, false)),
            DoomCheck::Continue
        ));
        assert!(matches!(
            d.observe(&doom_key_for_outcome("glob", empty3, false)),
            DoomCheck::Tripped { repeats: 3 }
        ));
    }

    #[test]
    fn outcome_key_distinguishes_empty_from_nonempty_glob() {
        // A non-empty glob between two empty ones breaks the streak —
        // the model is making progress.
        let mut d = DoomLoopDetector::new();
        let empty = "<glob pattern=\"x\" matches=\"0\">\n</glob>\n";
        let some = "<glob pattern=\"y\" matches=\"3\">\n  <path>a</path>\n</glob>\n";
        d.observe(&doom_key_for_outcome("glob", empty, false));
        d.observe(&doom_key_for_outcome("glob", some, false));
        assert!(matches!(
            d.observe(&doom_key_for_outcome("glob", empty, false)),
            DoomCheck::Continue
        ));
    }

    #[test]
    fn outcome_key_uses_tool_name_so_tools_dont_cross_pollinate() {
        // An empty glob and an empty grep should not be treated as
        // the same key — they're different tools with different
        // semantics.
        let mut d = DoomLoopDetector::new();
        let empty_glob = "<glob pattern=\"x\" matches=\"0\"></glob>";
        let empty_grep = "<grep pattern=\"y\" matches=\"0\"></grep>";
        d.observe(&doom_key_for_outcome("glob", empty_glob, false));
        d.observe(&doom_key_for_outcome("grep", empty_grep, false));
        // Two observations of *different* keys: streak should be 1.
        assert!(matches!(
            d.observe(&doom_key_for_outcome("grep", empty_grep, false)),
            DoomCheck::Continue
        ));
    }

    #[test]
    fn outcome_key_treats_errors_as_their_own_class() {
        let mut d = DoomLoopDetector::new();
        let err_xml = "<tool_error type=\"not-found\"/>";
        d.observe(&doom_key_for_outcome("read", err_xml, true));
        d.observe(&doom_key_for_outcome("read", err_xml, true));
        assert!(matches!(
            d.observe(&doom_key_for_outcome("read", err_xml, true)),
            DoomCheck::Tripped { repeats: 3 }
        ));
    }
}
