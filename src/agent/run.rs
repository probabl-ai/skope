//! Agent run driver.
//!
//! One `run_agent` invocation:
//! 1. Append the user's prompt as a `user_intent` entry.
//! 2. Loop: build the message list from the journal, stream a provider
//!    turn (with exponential-backoff retries on transient errors), emit
//!    `LiveEvent::AgentToken` for deltas, accumulate text. If the turn
//!    ends with text, append `agent_text`; if it ends with a tool_use,
//!    dispatch the tool, observe the doom-loop detector, loop again. If
//!    the loop hits the iteration cap, stop with an `error` entry.
//! 3. On success or failure, append an `agent_turn` telemetry entry.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;
use tracing::{debug, info_span, warn, Instrument};

use crate::agent::context::{
    build_messages, dedupe_unchanged_reads, inject_env_block, inject_plan, inject_skill_summaries,
    provider_batch_result, provider_batch_start, records_for_context, ToolCallTrace,
};
use crate::agent::doom::{DoomCheck, DoomLoopDetector};
use crate::agent::env_block::render_env_block;
use crate::agent::provider::{
    Message, MessageBlock, Provider, ProviderCallContext, ProviderError, ProviderEvent, Role,
};
use crate::agent::reducer::{self, ContextUsage, SourceContext};
use crate::agent::tools::{dispatch as dispatch_tool, registry};
use crate::config::SkopeConfig;
use crate::core::session::LiveEvent;
use crate::core::SessionHandle;
use crate::fs::session_log::AuditEvent;

const MAX_BACKOFF_ATTEMPTS: u32 = 4;
const INITIAL_BACKOFF_MS: u64 = 500;

/// Normalize a tool call into a stable string for the doom-loop detector.
/// Anthropic's API rejects conversations whose final message is an
/// assistant turn ("model does not support assistant message prefill").
/// This can happen when:
/// - the agent ends a turn with text-only and no plan/warnings are
///   injected (empty plan path),
/// - a journal entry between iterations happens to be Assistant-typed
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

/// Anthropic requires the conversation to start with a `user` message.
///
/// This breaks when the user runs a cell *directly* (code mode) before
/// ever sending an agent prompt: `build_messages` maps that `cell_exec`
/// to a leading assistant `tool_use`, so the conversation opens with an
/// assistant turn. Prepend a synthetic user message so the structure is
/// valid; the text gives the model honest context about what happened.
fn ensure_user_first(messages: &mut Vec<Message>) {
    if let Some(first) = messages.first() {
        if first.role == Role::Assistant {
            messages.insert(
                0,
                Message {
                    role: Role::User,
                    content: vec![MessageBlock::Text {
                        text: "(session resumed; earlier cells were run directly by the user)"
                            .into(),
                    }],
                },
            );
        }
    }
}

/// Doom-loop key: the per-tool fine-grained `doom_key` plus the outcome
/// class. Tools build the fine-grained part themselves
/// (`read::{path}`, `cell_run::{code.trim()}`, `plan::update::{id}::{status}`,
/// `glob::{pattern}`, …); appending the outcome class distinguishes
/// "same call kept failing" from "same call now succeeds."
///
/// Why fine-grained, not just `(tool, outcome_class)`: real journals
/// show the coarse shape false-positives on legitimate distinct work
/// (five different cells, five different plan ops). Argument-jiggling
/// to dodge the detector is a theoretical adversary; flat-out spinning
/// on the same call is the observed failure mode.
///
/// `outcome_class`:
/// - `error` → tool returned `is_error = true`
/// - `empty` → glob/grep with zero matches (kept as a carve-out: this
///   is the one place argument variants on the same intent are common,
///   and they still need to coalesce)
/// - `ok`    → everything else
fn doom_key_for_outcome(
    name: &str,
    doom_key: &str,
    outcome_content: &str,
    is_error: bool,
) -> (String, &'static str) {
    let tag = if is_error {
        "error"
    } else if matches!(name, "glob" | "grep") && outcome_content.contains("matches=\"0\"") {
        "empty"
    } else {
        "ok"
    };
    (format!("{doom_key}::{tag}"), tag)
}

fn validate_tool_batch(
    tool_uses: &[(String, String, serde_json::Value)],
    consumed: &HashSet<String>,
) -> Result<()> {
    let mut ids = HashSet::with_capacity(tool_uses.len());
    for (id, name, _) in tool_uses {
        if id.is_empty() {
            anyhow::bail!("provider returned an empty tool call id for `{name}`");
        }
        if !ids.insert(id) {
            anyhow::bail!("provider returned duplicate tool call id `{id}`");
        }
        if consumed.contains(id) {
            anyhow::bail!("provider repeated consumed tool call id `{id}` for `{name}`");
        }
    }
    Ok(())
}

/// Per-attempt accumulators for the provider debug events.
#[derive(Debug, Default)]
struct AttemptCapture {
    text: String,
    tools: Vec<serde_json::Value>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_creation: Option<u32>,
    cache_read: Option<u32>,
    stop_reason: Option<String>,
}

fn observe_capture(ev: &ProviderEvent, cap: &mut AttemptCapture) {
    match ev {
        ProviderEvent::TextDelta { delta } => cap.text.push_str(delta),
        ProviderEvent::ToolUse { id, name, input } => {
            cap.tools
                .push(serde_json::json!({"id": id, "name": name, "input": input}));
        }
        ProviderEvent::Done {
            stop_reason,
            input_tokens,
            output_tokens,
            cache_creation_input_tokens,
            cache_read_input_tokens,
        } => {
            cap.input_tokens = *input_tokens;
            cap.output_tokens = *output_tokens;
            cap.cache_creation = *cache_creation_input_tokens;
            cap.cache_read = *cache_read_input_tokens;
            cap.stop_reason = Some(stop_reason.clone());
        }
    }
}

#[derive(Clone)]
pub struct AgentConfig {
    pub provider: Arc<dyn Provider>,
    pub max_iterations: u32,
    pub max_resets: u32,
    pub doom_repeat_limit: u32,
}

impl AgentConfig {
    /// Build from the loaded `SkopeConfig`, applying each agent knob's
    /// resolver (`Option → built-in default`).
    pub fn from_skope(provider: Arc<dyn Provider>, cfg: &SkopeConfig) -> Self {
        Self {
            provider,
            max_iterations: cfg.agent.max_iterations(),
            max_resets: cfg.agent.max_resets(),
            doom_repeat_limit: cfg.agent.doom_repeat_limit(),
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
        .append(AuditEvent::UserIntent {
            text: prompt.clone(),
        })
        .await?;
    let run_id = ulid::Ulid::new().to_string();
    let mut context_generation = 0u64;

    let tools = registry();
    let mut doom = DoomLoopDetector::with_limit(cfg.doom_repeat_limit);
    let mut iterations: u32 = 0;
    let mut resets_used: u32 = 0;
    let mut tool_calls: u32 = 0;
    // Count of tool dispatches that returned `is_error = true`. Surfaced
    // on the closing `AgentTurn` entry so the user (and a future agent
    // re-reading the journal) can see how much of a turn went into
    // recovering from failures. No feedback to the loop — pure
    // observation, structurally unable to drive a runaway.
    let mut tool_errors: u32 = 0;
    let mut total_input: u32 = 0;
    let mut total_output: u32 = 0;
    let mut total_cache_creation: u32 = 0;
    let mut total_cache_read: u32 = 0;
    let mut last_stop_reason: Option<String> = None;
    let mut cancelled = false;
    // Traces are deliberately preserved across soft resets — a reset
    // is "the budget for this window is spent", not "forget what you
    // learned". `dedupe_unchanged_reads` keeps the list bounded.
    let mut traces: Vec<ToolCallTrace> = Vec::new();
    // A provider tool-call id identifies one assistant request. If a
    // provider replays an already-consumed id, stop rather than execute the
    // external action a second time.
    let mut consumed_tool_ids: HashSet<String> = HashSet::new();

    // Snapshot the workspace's top-level entries once per run. The
    // block is prepended to the first user message every iteration so
    // the model always sees "here is what's around" without us paying
    // for a fresh stat() per turn.
    let env_block = render_env_block(state.workspace().root());

    'outer: loop {
        if iterations >= cfg.max_iterations {
            // Window exhausted. Soft-reset up to cfg.max_resets times: write
            // a journal entry the model will see on the next turn,
            // nudge it with a user-intent message, rearm the doom
            // detector, zero the per-window counter, and keep looping.
            // Past cfg.max_resets, write `TurnBudgetExhausted` (NOT an
            // Error — the run terminated cleanly because the budget was
            // spent) and break.
            if resets_used < cfg.max_resets {
                let resets_remaining = cfg.max_resets.saturating_sub(resets_used + 1);
                state
                    .append(AuditEvent::TurnBudgetReset {
                        iterations_used: cfg.max_iterations,
                        resets_remaining,
                    })
                    .await?;
                state
                    .append(AuditEvent::UserIntent {
                        text: format!(
                            "[turn budget exhausted at {} tool calls; {} reset{} remaining. Review the plan, summarize what you've done, and either finish the current step or stop. If you need more space, prefer plan/finish over continued exploration.]",
                            cfg.max_iterations,
                            resets_remaining,
                            if resets_remaining == 1 { "" } else { "s" },
                        ),
                    })
                    .await?;
                state.emit_live(LiveEvent::AgentTurnBudgetReset {
                    iterations_used: cfg.max_iterations,
                    resets_remaining,
                });
                resets_used = resets_used.saturating_add(1);
                iterations = 0;
                doom.reset();
                continue 'outer;
            }
            let total = cfg
                .max_iterations
                .saturating_mul(resets_used.saturating_add(1));
            state
                .append(AuditEvent::TurnBudgetExhausted {
                    total_iterations: total,
                    resets_used,
                })
                .await?;
            state.emit_live(LiveEvent::AgentTurnBudgetExhausted {
                total_iterations: total,
                resets_used,
            });
            break;
        }
        let emergency_usage = state.context_usage().filter(|usage| {
            reducer::at_threshold(
                *usage,
                reducer::COMPACTION_NUMERATOR,
                reducer::COMPACTION_DENOMINATOR,
            )
        });
        // Freeze before reading the journal so no external mutation can land
        // between the snapshot and the applied compaction marker.
        if emergency_usage.is_some() && !state.try_begin_handoff() {
            return Err(anyhow::anyhow!(
                "cannot compact context while a cell is running; retry after it finishes"
            ));
        }
        let entries = records_for_context(&state.replay_records()?);
        // Collapse earlier read/glob/grep traces that are immediately
        // superseded by a later identical call. The newer trace is
        // what the model is going to act on; the earlier payload is
        // dead weight. Persists across turns by mutating the trace
        // list in place.
        dedupe_unchanged_reads(&mut traces);
        let mut messages = build_messages(&entries, &traces);
        messages = inject_env_block(messages, &env_block);
        // Tier-1 skills block (design 07): summary per skill so the
        // model knows which `skill(name=…)` calls are available. Cheap
        // to recompute per turn — discovery is a small directory walk,
        // and reading fresh lets hand-edited workspace skills land
        // mid-session without a daemon restart.
        let (skills, skill_warnings) = crate::skills::discover_for_session(
            state.workspace(),
            state.config().skills.enable_builtins(),
        );
        crate::skills::log_warnings_once(&skill_warnings);
        messages = inject_skill_summaries(messages, &skills);
        if let Ok((plan, warnings)) = state.plan_store().current() {
            messages = inject_plan(messages, &plan, &warnings);
        }
        // Anthropic requires the conversation to start with a user
        // message. A user-run cell (code mode) before any prompt maps to
        // a leading assistant tool_use; prepend a synthetic user turn so
        // the structure is valid.
        ensure_user_first(&mut messages);
        // Anthropic refuses requests that end with an assistant message
        // ("This model does not support assistant message prefill").
        // If the last message is assistant (no plan, no pending tool
        // result, no user text since), append a no-op user turn so the
        // model has something to respond to. Cheap; never wrong.
        ensure_user_last(&mut messages);

        // Emergency compaction is the only mid-run context action. It runs
        // before a normal provider call and keeps this session/kernel/slot.
        if let Some(usage) = emergency_usage {
            // A compaction snapshots a complete journal boundary. Freeze
            // external mutations until the applied marker is durable.
            let source = SourceContext {
                system: state.system_prompt().to_string(),
                messages,
                tools: tools.clone(),
                plan_injected: true,
            };
            let reduced = reducer::reduce(
                &state,
                cfg.provider.clone(),
                source,
                crate::fs::session_log::ContextReductionMode::EmergencyCompaction,
                usage,
                cancel.clone(),
                None,
                entries
                    .last()
                    .map(|entry| entry.id.clone())
                    .unwrap_or_default(),
            )
            .await;
            let reduced = match reduced {
                Ok(reduced) => reduced,
                Err(error) => {
                    state.end_handoff();
                    return Err(error);
                }
            };
            let boundary_entry_id = reduced.boundary_entry_id.clone();
            let applied = state
                .append_if_tail(
                    &boundary_entry_id,
                    AuditEvent::ContextReduced {
                        mode: crate::fs::session_log::ContextReductionMode::EmergencyCompaction,
                        handoff_id: reduced.handoff_id,
                        boundary_entry_id: reduced.boundary_entry_id,
                        artifact: reduced.artifact,
                        summary: reduced.final_summary,
                        successor_session_id: None,
                    },
                )
                .await;
            state.end_handoff();
            if applied?.is_none() {
                return Err(anyhow::anyhow!(
                    "journal changed during context compaction; reduction was not applied"
                ));
            }
            // The next loop rebuilds provider context from the new boundary.
            state.mark_rollover_pending(usage);
            // This high-water mark has been handled. The next normal request
            // records the new compacted prompt occupancy.
            state.record_context_usage(ContextUsage {
                observed_tokens: 0,
                effective_limit: usage.effective_limit,
                estimated: true,
            });
            context_generation = context_generation.saturating_add(1);
            continue;
        }

        iterations += 1;

        // Stream one provider turn (with retry on transient errors).
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(64);
        let provider = cfg.provider.clone();
        let tools_cloned = tools.clone();
        let messages_for_call = messages.clone();
        let cancel_call = cancel.clone();
        let debug_state = state.clone();
        let turn_index = iterations;
        let system_prompt = state.system_prompt().to_string();
        let provider_context = ProviderCallContext {
            run_id: run_id.clone(),
            context_id: format!("{}:{context_generation}", state.session_id()),
        };

        let mut call_task = tokio::spawn(async move {
            stream_with_retry(
                provider,
                provider_context,
                system_prompt,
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
        let mut tool_uses: Vec<(String, String, serde_json::Value)> = Vec::new();
        let mut request_usage: Option<u32> = None;

        loop {
            tokio::select! {
                biased;
                _ = cancel.notified() => {
                    drop(rx);
                    // Reap the provider task instead of leaking it: a
                    // leaked stream keeps hitting the provider API after
                    // the slot is released, racing the next run. Abort
                    // cascades into the per-attempt stream task via the
                    // closed capture channel.
                    call_task.abort();
                    let _ = (&mut call_task).await;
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
                            tool_uses.push((id, name, input));
                        }
                        ProviderEvent::Done {
                            stop_reason,
                            input_tokens,
                            output_tokens,
                            cache_creation_input_tokens,
                            cache_read_input_tokens,
                        } => {
                            if let Some(t) = input_tokens { total_input = total_input.saturating_add(t); }
                            if let Some(t) = output_tokens { total_output = total_output.saturating_add(t); }
                            if let Some(t) = cache_creation_input_tokens { total_cache_creation = total_cache_creation.saturating_add(t); }
                            if let Some(t) = cache_read_input_tokens { total_cache_read = total_cache_read.saturating_add(t); }
                            last_stop_reason = Some(stop_reason);
                            request_usage = reducer::reported_prompt_usage(
                                input_tokens,
                                cache_creation_input_tokens,
                                cache_read_input_tokens,
                            );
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
            Ok(Err(ProviderError::RateLimited(rl))) => {
                let msg = rl.human_message();
                warn!(error = %msg, "provider rate-limited; run stopped");
                state.emit_live(LiveEvent::AgentRateLimited {
                    message: msg.clone(),
                    resets_at: rl.resets_at,
                    retry_after_secs: rl.retry_after.map(|d| d.as_secs()),
                });
                state
                    .append(AuditEvent::Error {
                        message: msg,
                        source: Some("agent".into()),
                    })
                    .await?;
                break;
            }
            Ok(Err(e)) => {
                warn!(error = %e, "provider call failed");
                state
                    .append(AuditEvent::Error {
                        message: format!("provider error: {e}"),
                        source: Some("agent".into()),
                    })
                    .await?;
                break;
            }
            Err(join_err) => {
                warn!(error = %join_err, "provider task panicked");
                state
                    .append(AuditEvent::Error {
                        message: format!("provider task crashed: {join_err}"),
                        source: Some("agent".into()),
                    })
                    .await?;
                break;
            }
        }

        let usage = ContextUsage {
            observed_tokens: request_usage.unwrap_or_else(|| {
                reducer::estimate_messages(state.system_prompt(), &messages, tools.len())
            }),
            effective_limit: reducer::effective_limit(cfg.provider.model()),
            estimated: request_usage.is_none(),
        };
        if reducer::at_threshold(
            usage,
            reducer::ROLLOVER_NUMERATOR,
            reducer::ROLLOVER_DENOMINATOR,
        ) && !state.rollover_pending()
        {
            // Persist C at the same boundary as the sticky marker. Later
            // checkpoints refresh it as this task adds tool-result traces.
            let source = SourceContext {
                system: state.system_prompt().to_string(),
                messages: messages.clone(),
                tools: tools.clone(),
                plan_injected: true,
            };
            let source = serde_json::to_string(&source)?;
            let boundary_entry_id = state
                .replay_records()?
                .last()
                .map(|record| record.id().to_string())
                .unwrap_or_default();
            state.mark_rollover_pending(usage);
            state
                .append(AuditEvent::RolloverPending {
                    observed_tokens: usage.observed_tokens,
                    effective_limit: usage.effective_limit,
                    estimated: usage.estimated,
                })
                .await?;
            state
                .append(AuditEvent::RolloverCheckpoint {
                    boundary_entry_id,
                    source,
                })
                .await?;
        } else {
            state.record_context_usage(usage);
        }

        // Persist any text the assistant produced.
        if !text_buf.trim().is_empty() {
            state
                .append(AuditEvent::AgentText {
                    text: text_buf.clone(),
                })
                .await?;
        }

        // If there were tool calls, persist the complete provider batch before
        // dispatching any external action. This preserves grouping and IDs
        // across restart and compaction.
        // Otherwise the turn is final. Providers may emit several tool
        // calls per assistant turn; every one must get a result, or the
        // next request ships an assistant message with unanswered
        // tool_use blocks (Anthropic rejects those with a 400).
        if tool_uses.is_empty() {
            break;
        }

        if let Err(error) = validate_tool_batch(&tool_uses, &consumed_tool_ids) {
            state
                .append(AuditEvent::Error {
                    message: error.to_string(),
                    source: Some("agent".into()),
                })
                .await?;
            tool_errors = tool_errors.saturating_add(1);
            break 'outer;
        }
        let batch_id = ulid::Ulid::new().to_string();
        state
            .append(provider_batch_start(&batch_id, &tool_uses))
            .await?;

        // Every dispatched call costs one iteration against the turn
        // budget; the provider turn itself already paid for the first.
        iterations = iterations.saturating_add(tool_uses.len().saturating_sub(1) as u32);

        // No tool is exempt from the iteration cap or the doom-loop
        // detector. Older code carved out `plan` (and previously
        // `backlog`); both exemptions hid real bugs (the model could
        // spin on identical reads invisibly because the entry-less
        // backlog reads also dodged the audit log). One rule for all
        // tools: every call costs one iteration and gets observed by
        // the detector. Plan-bookkeeping outcomes are usually distinct
        // enough that the detector won't trip on them in practice.
        let batch_calls = tool_uses.clone();
        for (batch_index, (tool_id, tool_name, tool_input)) in tool_uses.into_iter().enumerate() {
            consumed_tool_ids.insert(tool_id.clone());
            tool_calls = tool_calls.saturating_add(1);

            // Dispatch the tool. Outcome is rendered XML; the model will see it
            // via the next iteration's build_messages.
            debug!(tool = %tool_name, id = %tool_id, "dispatching tool");
            let outcome = tokio::select! {
                biased;
                _ = cancel.notified() => {
                    cancelled = true;
                    for (remaining_id, remaining_name, remaining_input) in batch_calls.iter().skip(batch_index) {
                        state.append(provider_batch_result(
                            &batch_id,
                            remaining_id,
                            remaining_name,
                            remaining_input,
                            None,
                            "<tool_result_cancelled />",
                            true,
                        )).await?;
                    }
                    break 'outer;
                }
                result = dispatch_tool(&state, &tool_name, tool_input.clone()) => match result {
                    Ok(o) => Some(o),
                    Err(e) => {
                        warn!(error = %e, "tool dispatch failed");
                        let error_text = format!("tool {tool_name} failed: {e}");
                        let entry_id = state
                            .append(AuditEvent::Error {
                                message: error_text.clone(),
                                source: Some("agent".into()),
                            })
                            .await?
                            .id()
                            .to_string();
                        Some(crate::agent::tools::ToolOutcome {
                            content: error_text,
                            is_error: true,
                            doom_key: format!("{tool_name}::{tool_input}"),
                            entry_id: Some(entry_id),
                        })
                    }
                }
            };
            let (result_content, result_is_error, primary_entry_id) = match &outcome {
                Some(o) => (o.content.as_str(), o.is_error, o.entry_id.as_deref()),
                None => ("<tool_result_missing />", true, None),
            };
            state
                .append(provider_batch_result(
                    &batch_id,
                    &tool_id,
                    &tool_name,
                    &tool_input,
                    primary_entry_id,
                    result_content,
                    result_is_error,
                ))
                .await?;
            if outcome.as_ref().is_some_and(|o| o.is_error) {
                tool_errors = tool_errors.saturating_add(1);
            }

            // Invariant: every dispatched tool writes exactly one primary
            // journal entry. Known tools write their typed entry
            // (FileRead, Glob, PlanUpdated, BacklogRead, CellExec, …); the
            // unknown-tool branch writes a generic `ToolCall`. No tool is
            // allowed to leave the dispatcher entry-less — without an
            // entry, a tight loop produces zero on-disk trace and is
            // impossible to debug after the fact. The debug_assert is the
            // structural enforcement: in dev/test it panics on regression;
            // in release it's a no-op (the unknown-tool branch is the
            // exhaustive catch-all). See `design/22-turn-budget.md`.
            debug_assert!(
                outcome.as_ref().is_none_or(|o| o.entry_id.is_some()),
                "tool `{tool_name}` returned no journal entry id; every dispatch must produce one entry"
            );

            // Doom-loop check, keyed on the per-tool fine-grained `doom_key`
            // plus the outcome class. Catches identical-streaks (5 in a row
            // with the same key) and alternating cycles (ABAB, ABCABC, …).
            // No tool exemptions — dispatch-level failures are observed
            // too, otherwise a tool failing identically before producing
            // an outcome spins invisibly until the turn budget runs out.
            let (key, tag) = match &outcome {
                Some(o) => doom_key_for_outcome(&tool_name, &o.doom_key, &o.content, o.is_error),
                None => (format!("{tool_name}::dispatch::error"), "error"),
            };
            match doom.observe(&key) {
                DoomCheck::Continue => {}
                DoomCheck::Tripped { repeats } => {
                    state
                        .append(AuditEvent::DoomLoop {
                            tool: tool_name.clone(),
                            repeats,
                            key: key.clone(),
                        })
                        .await?;
                    state
                        .append(AuditEvent::UserIntent {
                            text: format!(
                                "[repetition guard: {repeats} consecutive calls with the same outcome ({tag}) for `{key}`. Stop retrying — change strategy, ask the user for guidance, or use plan/finish if the work is done.]"
                            ),
                        })
                        .await?;
                    doom.reset();
                }
                DoomCheck::Cycle { pattern_len } => {
                    state
                        .append(AuditEvent::DoomLoop {
                            tool: tool_name.clone(),
                            repeats: pattern_len as u32 * 2,
                            key: key.clone(),
                        })
                        .await?;
                    state
                        .append(AuditEvent::UserIntent {
                            text: format!(
                                "[repetition guard: detected a length-{pattern_len} cycle of repeating tool outcomes (latest: `{key}`). You're alternating between calls without making progress — change strategy, ask the user for guidance, or use plan/finish if the work is done.]"
                            ),
                        })
                        .await?;
                    doom.reset();
                }
            }
            // Record an in-memory trace so the next iteration can rebuild
            // the tool_use+tool_result pair. Dispatch failures have no
            // outcome (the Error journal entry carries the trace).
            if let Some(o) = outcome {
                if let Some(entry_id) = o.entry_id.clone() {
                    traces.push(ToolCallTrace {
                        entry_id,
                        tool_use_id: tool_id.clone(),
                        tool_name: tool_name.clone(),
                        tool_input: tool_input.clone(),
                        tool_result_xml: o.content.clone(),
                        is_error: o.is_error,
                        superseded: false,
                    });
                }
            }
        }
        state
            .append(AuditEvent::ToolCall {
                tool: "__skope_provider_batch_completed__".into(),
                args: serde_json::json!({ "batch_id": batch_id }),
                result: None,
            })
            .await?;
    }

    // Telemetry entry.
    let duration_ms = started_at.elapsed().as_millis() as u64;
    state
        .append(AuditEvent::AgentTurn {
            model: cfg.provider.model().to_string(),
            input_tokens: (total_input > 0).then_some(total_input),
            output_tokens: (total_output > 0).then_some(total_output),
            cache_creation_input_tokens: (total_cache_creation > 0).then_some(total_cache_creation),
            cache_read_input_tokens: (total_cache_read > 0).then_some(total_cache_read),
            duration_ms,
            stop_reason: if cancelled {
                Some("cancelled".into())
            } else {
                last_stop_reason
            },
            tool_calls: (tool_calls > 0).then_some(tool_calls),
            tool_errors: (tool_errors > 0).then_some(tool_errors),
        })
        .await?;

    // Refresh the durable C checkpoint after the task has written all of its
    // journal entries. This is the only point transient tool traces still
    // exist, so a later rollover can replay their full payload after restart.
    if state.rollover_pending() {
        let entries = records_for_context(&state.replay_records()?);
        let mut messages = build_messages(&entries, &traces);
        messages = inject_env_block(messages, &env_block);
        let (skills, warnings) = crate::skills::discover_for_session(
            state.workspace(),
            state.config().skills.enable_builtins(),
        );
        crate::skills::log_warnings_once(&warnings);
        messages = inject_skill_summaries(messages, &skills);
        if let Ok((plan, warnings)) = state.plan_store().current() {
            messages = inject_plan(messages, &plan, &warnings);
        }
        ensure_user_first(&mut messages);
        ensure_user_last(&mut messages);
        let source = SourceContext {
            system: state.system_prompt().to_string(),
            messages,
            tools: tools.clone(),
            plan_injected: true,
        };
        let source = serde_json::to_string(&source)?;
        let boundary_entry_id = entries
            .last()
            .map(|entry| entry.id.clone())
            .unwrap_or_default();
        state
            .append(AuditEvent::RolloverCheckpoint {
                boundary_entry_id,
                source,
            })
            .await?;
    }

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
    provider_context: ProviderCallContext,
    system: String,
    messages: Vec<Message>,
    tools: Vec<crate::agent::provider::ToolSpec>,
    out: mpsc::Sender<ProviderEvent>,
    cancel: Arc<tokio::sync::Notify>,
    debug_state: crate::core::SessionHandle,
    turn: u32,
) -> Result<(), ProviderError> {
    // Register cancellation interest up front. `notify_one` retains a permit,
    // but enabling this future ensures a cancel landing
    // during the backoff sleep (where nothing used to listen) would
    // otherwise be lost and the retry loop would keep calling the
    // provider.
    let cancelled = cancel.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();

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
            system: system.clone(),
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
        let stream_context = provider_context.clone();
        let stream_system = system.clone();
        let mut stream_task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_inner.notified() => Err(ProviderError::Cancelled),
                r = provider_inner.stream(&stream_context, &stream_system, stream_messages, stream_tools, capture_tx) => r,
            }
        });

        let mut cap = AttemptCapture::default();
        let mut caller_dropped = false;
        let mut attempt_emitted = false;

        // Drive the stream task and tee events to both the caller and the
        // per-attempt capture, accumulating debug context as we go.
        let outcome: Result<(), ProviderError> = loop {
            tokio::select! {
                biased;
                joined = &mut stream_task => {
                    // Drain any remaining capture events before exiting.
                    while let Ok(ev) = capture_rx.try_recv() {
                        attempt_emitted = true;
                        observe_capture(&ev, &mut cap);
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
                        attempt_emitted = true;
                        observe_capture(&ev, &mut cap);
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
            text: cap.text,
            tool_uses: serde_json::Value::Array(cap.tools),
            input_tokens: cap.input_tokens,
            output_tokens: cap.output_tokens,
            cache_creation_input_tokens: cap.cache_creation,
            cache_read_input_tokens: cap.cache_read,
            stop_reason: cap.stop_reason,
            error: error_text,
        });

        match outcome {
            Ok(()) => return Ok(()),
            Err(ProviderError::RateLimited(rl)) => {
                if attempt_emitted {
                    return Err(ProviderError::RateLimited(rl));
                }
                use crate::agent::provider::{unix_now, RateLimitRetry};
                match rl.retry_decision(unix_now()) {
                    RateLimitRetry::After(wait) if attempt < MAX_BACKOFF_ATTEMPTS => {
                        // Small slack so we don't land a hair before the
                        // window actually reopens.
                        let delay = wait + Duration::from_millis(250);
                        warn!(attempt, ?delay, kind = ?rl.kind, "provider rate-limited; waiting for reset");
                        tokio::select! {
                            biased;
                            _ = &mut cancelled => return Err(ProviderError::Cancelled),
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue;
                    }
                    RateLimitRetry::Unknown if attempt < MAX_BACKOFF_ATTEMPTS => {
                        // 429 with no timing info: normal backoff.
                        let delay = Duration::from_millis(INITIAL_BACKOFF_MS << (attempt - 1));
                        warn!(
                            attempt,
                            ?delay,
                            "provider rate-limited (no reset info); backing off"
                        );
                        tokio::select! {
                            biased;
                            _ = &mut cancelled => return Err(ProviderError::Cancelled),
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue;
                    }
                    _ => {
                        // FailFast (limit won't lift soon) or attempts
                        // exhausted: surface to the run loop.
                        warn!(error = %rl.human_message(), "provider rate-limited; not retrying");
                        return Err(ProviderError::RateLimited(rl));
                    }
                }
            }
            Err(e) if e.is_transient() && !attempt_emitted && attempt < MAX_BACKOFF_ATTEMPTS => {
                let delay = Duration::from_millis(INITIAL_BACKOFF_MS << (attempt - 1));
                warn!(attempt, ?delay, error = %e, "transient provider error; backing off");
                tokio::select! {
                    biased;
                    _ = &mut cancelled => return Err(ProviderError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        doom_key_for_outcome, ensure_user_first, ensure_user_last, stream_with_retry, Message,
        MessageBlock, Role,
    };
    use crate::agent::doom::{DoomCheck, DoomLoopDetector};
    use crate::agent::provider::{
        Provider, ProviderCallContext, ProviderError, ProviderEvent, RateLimitInfo, ToolSpec,
    };
    use crate::core::SessionHandle;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Autonomy, Gate, PermissionStore};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use ulid::Ulid;

    /// Build a SessionHandle with a real kernel (mirrors
    /// `core::ops::tests::tmp_state`). Returns `None` if python is
    /// missing on the host (the test should skip).
    async fn tmp_state() -> Option<SessionHandle> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python).await.ok()?;
        let mut p = std::env::temp_dir();
        p.push(format!("skope-run-{}", Ulid::new()));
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

    /// Provider that rate-limits the first `fail_calls` stream calls and
    /// succeeds afterwards, counting every call.
    struct RateLimitedProvider {
        calls: AtomicU32,
        fail_calls: u32,
        info: RateLimitInfo,
        conversation_ids: std::sync::Mutex<Vec<String>>,
    }

    struct PartialTransientProvider {
        calls: AtomicU32,
    }

    #[async_trait]
    impl Provider for PartialTransientProvider {
        fn model(&self) -> &str {
            "partial-transient"
        }

        async fn stream(
            &self,
            _context: &ProviderCallContext,
            _system: &str,
            _messages: Vec<Message>,
            _tools: Vec<ToolSpec>,
            events: mpsc::Sender<ProviderEvent>,
        ) -> Result<(), ProviderError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            events
                .send(ProviderEvent::TextDelta {
                    delta: if call == 0 { "partial" } else { "complete" }.into(),
                })
                .await
                .map_err(|_| ProviderError::Cancelled)?;
            if call == 0 {
                Err(ProviderError::Transient("after output".into()))
            } else {
                events
                    .send(ProviderEvent::Done {
                        stop_reason: "stop".into(),
                        input_tokens: None,
                        output_tokens: None,
                        cache_creation_input_tokens: None,
                        cache_read_input_tokens: None,
                    })
                    .await
                    .map_err(|_| ProviderError::Cancelled)?;
                Ok(())
            }
        }
    }

    #[async_trait]
    impl Provider for RateLimitedProvider {
        fn model(&self) -> &str {
            "test-model"
        }

        async fn stream(
            &self,
            context: &ProviderCallContext,
            _system: &str,
            _messages: Vec<Message>,
            _tools: Vec<ToolSpec>,
            _events: mpsc::Sender<ProviderEvent>,
        ) -> Result<(), ProviderError> {
            self.conversation_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(context.run_id.clone());
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_calls {
                Err(ProviderError::RateLimited(self.info.clone()))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rate_limited_with_distant_reset_fails_without_retry() {
        let Some(state) = tmp_state().await else {
            return;
        };
        let provider = Arc::new(RateLimitedProvider {
            calls: AtomicU32::new(0),
            fail_calls: u32::MAX,
            info: RateLimitInfo {
                message: "The usage limit has been reached".into(),
                kind: Some("usage_limit_reached".into()),
                resets_at: Some(crate::agent::provider::unix_now() + 2_548_164),
                retry_after: None,
            },
            conversation_ids: std::sync::Mutex::new(Vec::new()),
        });
        let (tx, _rx) = mpsc::channel(8);
        let err = stream_with_retry(
            provider.clone(),
            ProviderCallContext {
                run_id: "conversation".into(),
                context_id: "session:0".into(),
            },
            "system".into(),
            vec![],
            vec![],
            tx,
            Arc::new(tokio::sync::Notify::new()),
            state,
            1,
        )
        .await
        .expect_err("distant reset must fail");
        assert!(matches!(err, ProviderError::RateLimited(_)), "{err:?}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1, "must not retry");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transient_error_after_output_does_not_retry() {
        let Some(state) = tmp_state().await else {
            return;
        };
        let provider = Arc::new(PartialTransientProvider {
            calls: AtomicU32::new(0),
        });
        let (tx, mut rx) = mpsc::channel(8);
        let err = stream_with_retry(
            provider.clone(),
            ProviderCallContext {
                run_id: "run".into(),
                context_id: "session:0".into(),
            },
            "system".into(),
            vec![],
            vec![],
            tx,
            Arc::new(tokio::sync::Notify::new()),
            state,
            1,
        )
        .await
        .expect_err("partial output must stop the run");
        assert!(matches!(err, ProviderError::Transient(_)));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert!(
            matches!(rx.recv().await, Some(ProviderEvent::TextDelta { delta }) if delta == "partial")
        );
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rate_limited_with_short_window_retries_once() {
        let Some(state) = tmp_state().await else {
            return;
        };
        let provider = Arc::new(RateLimitedProvider {
            calls: AtomicU32::new(0),
            fail_calls: 1,
            info: RateLimitInfo {
                message: "slow down".into(),
                kind: Some("rate_limit_exceeded".into()),
                resets_at: None,
                // Zero advertised wait → 1s floor in retry_decision.
                retry_after: Some(std::time::Duration::ZERO),
            },
            conversation_ids: std::sync::Mutex::new(Vec::new()),
        });
        let (tx, _rx) = mpsc::channel(8);
        stream_with_retry(
            provider.clone(),
            ProviderCallContext {
                run_id: "conversation".into(),
                context_id: "session:0".into(),
            },
            "system".into(),
            vec![],
            vec![],
            tx,
            Arc::new(tokio::sync::Notify::new()),
            state,
            1,
        )
        .await
        .expect("second attempt succeeds");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *provider
                .conversation_ids
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec!["conversation", "conversation"]
        );
    }

    /// Observe `key` `n` times and return the final result.
    fn observe_n(d: &mut DoomLoopDetector, key: &str, n: u32) -> DoomCheck {
        let mut last = DoomCheck::Continue;
        for _ in 0..n {
            last = d.observe(key);
        }
        last
    }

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
    fn ensure_user_first_prepends_when_first_is_assistant() {
        // User ran a cell directly: conversation opens with an assistant
        // tool_use. Must prepend a synthetic user turn.
        let mut msgs = vec![
            Message {
                role: Role::Assistant,
                content: vec![MessageBlock::ToolUse {
                    id: "toolu_cell_c1".into(),
                    name: "cell_run".into(),
                    input: serde_json::json!({ "code": "1+1" }),
                }],
            },
            Message {
                role: Role::User,
                content: vec![MessageBlock::ToolResult {
                    tool_use_id: "toolu_cell_c1".into(),
                    content: "<cell_exec/>".into(),
                    is_error: false,
                }],
            },
        ];
        ensure_user_first(&mut msgs);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].role, Role::Assistant);
    }

    #[test]
    fn ensure_user_first_no_op_when_first_is_user() {
        let mut msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }];
        ensure_user_first(&mut msgs);
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn ensure_user_first_no_op_when_empty() {
        let mut msgs: Vec<Message> = Vec::new();
        ensure_user_first(&mut msgs);
        assert!(msgs.is_empty());
    }

    #[test]
    fn outcome_key_returns_tag_alongside_key() {
        let (_k, tag) =
            doom_key_for_outcome("glob", "glob::data/*", "<glob matches=\"0\"></glob>", false);
        assert_eq!(tag, "empty");
        let (_k, tag) = doom_key_for_outcome("read", "read::/tmp/x", "<read>x</read>", false);
        assert_eq!(tag, "ok");
        let (_k, tag) = doom_key_for_outcome("read", "read::/tmp/x", "<tool_error/>", true);
        assert_eq!(tag, "error");
    }

    #[test]
    fn five_distinct_cells_do_not_trip() {
        // The bright-thorn regression: five cell_run calls in a row, each
        // with different code, all succeeding. Under the old coarse key
        // (`cell_run::ok`) this tripped. Under the new fine key
        // (`cell_run::{code}::ok`) it must not.
        let mut d = DoomLoopDetector::new();
        let cells = ["a = 1", "b = 2", "c = 3", "d = 4", "e = 5"];
        for code in &cells {
            let dk = format!("cell_run::{code}");
            let (k, _) = doom_key_for_outcome("cell_run", &dk, "<cell_exec/>", false);
            assert!(matches!(d.observe(&k), DoomCheck::Continue));
        }
    }

    #[test]
    fn five_identical_cells_still_trip() {
        // Same cell run five times in a row, same outcome class → trip.
        let mut d = DoomLoopDetector::new();
        let (k, _) = doom_key_for_outcome(
            "cell_run",
            "cell_run::print('hello')",
            "<cell_exec/>",
            false,
        );
        let trip = observe_n(&mut d, &k, 5);
        assert!(matches!(trip, DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn plan_progression_does_not_trip() {
        // plan_create → plan_update(01) → plan_update(02) → plan_update(03)
        // → plan_finish. All "plan" tool, but five distinct fine-grained
        // keys. Must not trip.
        let mut d = DoomLoopDetector::new();
        let ops = [
            "plan::create::ship-feature::3",
            "plan::update::01::in_progress",
            "plan::update::02::in_progress",
            "plan::update::03::in_progress",
            "plan::finish::done",
        ];
        for dk in &ops {
            let (k, _) = doom_key_for_outcome("plan", dk, "<plan/>", false);
            assert!(matches!(d.observe(&k), DoomCheck::Continue));
        }
    }

    #[test]
    fn plan_update_noop_loop_trips() {
        // The intentional positive case: model keeps calling
        // plan_update with the *same* (step, status). After 5 it trips.
        let mut d = DoomLoopDetector::new();
        let (k, _) =
            doom_key_for_outcome("plan", "plan::update::01::in_progress", "<plan/>", false);
        let trip = observe_n(&mut d, &k, 5);
        assert!(matches!(trip, DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn distinct_glob_patterns_do_not_trip() {
        // With fine-grained keys, five globs with different patterns —
        // even all empty — do *not* trip. We accept this regression vs
        // the old coarse design; the old behavior false-positived on
        // legitimate distinct work (see test-project-skope journals).
        let mut d = DoomLoopDetector::new();
        let patterns = ["data/*", "data/**", "src/**/*.py", "tests/*", "docs/**"];
        for pat in &patterns {
            let dk = format!("glob::{pat}");
            let (k, _) = doom_key_for_outcome(
                "glob",
                &dk,
                &format!("<glob pattern=\"{pat}\" matches=\"0\"></glob>"),
                false,
            );
            assert!(matches!(d.observe(&k), DoomCheck::Continue));
        }
    }

    #[test]
    fn five_identical_empty_globs_trip() {
        // Same pattern, repeatedly empty → genuine stuck loop, must trip.
        let mut d = DoomLoopDetector::new();
        let (k, _) = doom_key_for_outcome(
            "glob",
            "glob::data/*",
            "<glob pattern=\"data/*\" matches=\"0\"></glob>",
            false,
        );
        let trip = observe_n(&mut d, &k, 5);
        assert!(matches!(trip, DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn outcome_class_breaks_streak_for_same_doom_key() {
        // A non-empty result for the same pattern breaks the empty streak.
        let mut d = DoomLoopDetector::new();
        let (empty_k, _) = doom_key_for_outcome(
            "glob",
            "glob::x",
            "<glob pattern=\"x\" matches=\"0\"></glob>",
            false,
        );
        let (some_k, _) = doom_key_for_outcome(
            "glob",
            "glob::x",
            "<glob pattern=\"x\" matches=\"3\"><path>a</path></glob>",
            false,
        );
        d.observe(&empty_k);
        d.observe(&some_k);
        assert!(matches!(d.observe(&empty_k), DoomCheck::Continue));
    }

    #[test]
    fn five_identical_errors_trip_the_detector() {
        let mut d = DoomLoopDetector::new();
        let (k, _) = doom_key_for_outcome(
            "read",
            "read::/missing",
            "<tool_error type=\"not-found\"/>",
            true,
        );
        let trip = observe_n(&mut d, &k, 5);
        assert!(matches!(trip, DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn five_identical_backlog_reads_trip_the_detector() {
        // Regression: backlog used to be exempt from the doom-loop
        // detector. The exemption is gone; identical backlog outcomes
        // must trip just like any other tool at threshold 5.
        let mut d = DoomLoopDetector::new();
        let (k, _) = doom_key_for_outcome(
            "backlog",
            "backlog::read::true",
            "<backlog version=\"1\"><open></open></backlog>",
            false,
        );
        let trip = observe_n(&mut d, &k, 5);
        assert!(matches!(trip, DoomCheck::Tripped { repeats: 5 }));
    }

    #[test]
    fn alternating_identical_reads_trip_the_cycle_detector() {
        // Cycle detection still works on the new fine-grained key:
        // alternating between two specific reads that never change.
        let mut d = DoomLoopDetector::new();
        let (a, _) = doom_key_for_outcome("read", "read::/a", "<read>x</read>", false);
        let (b, _) = doom_key_for_outcome("read", "read::/b", "<read>y</read>", false);
        d.observe(&a);
        d.observe(&b);
        d.observe(&a);
        let trip = d.observe(&b);
        assert!(matches!(trip, DoomCheck::Cycle { pattern_len: 2 }));
    }
}
