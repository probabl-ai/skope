//! Build a provider conversation from the journal.
//!
//! Per-entry alternating mapping: user_intent → user message; agent_text /
//! agent_reasoning → assistant text; cell_started/cell_exec → assistant
//! tool_use + user tool_result pair. Everything else is rendered to XML
//! and folded into the most recent user message (or wrapped in one).
//!
//! Tool calls whose journal entries don't store the full provider payload
//! reconstruct their tool_result blocks from the in-memory `ToolCallTrace`
//! list that the agent run accumulates. The trace is keyed by entry id so we
//! attach the right XML to the right `tool_use_id`.

use std::collections::{HashMap, HashSet};

use crate::agent::provider::{Message, MessageBlock, Role};
use crate::fs::render::render_audit_event;
use crate::fs::session_log::{
    AuditEvent, ContextReductionMode, Event as SessionEvent, ValidatedRecord,
};
use crate::plans::{Plan, PlanWarning};
use crate::skills::Skill;

pub const SYSTEM_PROMPT: &str = include_str!("system.md");

/// One V1 audit event and its durable record identity.
#[derive(Debug, Clone)]
pub(crate) struct ContextAuditEvent {
    pub id: String,
    pub event: AuditEvent,
}

/// Project validated records into the audit events that form provider context.
pub(crate) fn records_for_context(records: &[ValidatedRecord]) -> Vec<ContextAuditEvent> {
    records
        .iter()
        .filter_map(|record| match record.event() {
            SessionEvent::Audit { event, .. } => Some(ContextAuditEvent {
                id: record.id().to_string(),
                event: event.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Internal journal rows that preserve provider tool-call grouping without
/// exposing provider-specific wire formats to the rest of the journal.
pub(crate) const PROVIDER_BATCH_START: &str = "__skope_provider_batch__";
pub(crate) const PROVIDER_BATCH_RESULT: &str = "__skope_provider_result__";
pub(crate) const PROVIDER_BATCH_COMPLETED: &str = "__skope_provider_batch_completed__";

pub(crate) fn provider_batch_start(
    batch_id: &str,
    calls: &[(String, String, serde_json::Value)],
) -> AuditEvent {
    AuditEvent::ToolCall {
        tool: PROVIDER_BATCH_START.into(),
        args: serde_json::json!({
            "batch_id": batch_id,
            "calls": calls.iter().map(|(id, name, input)| serde_json::json!({
                "id": id,
                "name": name,
                "input": input,
            })).collect::<Vec<_>>(),
        }),
        result: None,
    }
}

pub(crate) fn provider_batch_result(
    batch_id: &str,
    tool_id: &str,
    tool_name: &str,
    tool_input: &serde_json::Value,
    primary_entry_id: Option<&str>,
    content: &str,
    is_error: bool,
) -> AuditEvent {
    AuditEvent::ToolCall {
        tool: PROVIDER_BATCH_RESULT.into(),
        args: serde_json::json!({
            "batch_id": batch_id,
            "id": tool_id,
            "name": tool_name,
            "input": tool_input,
            "primary_entry_id": primary_entry_id,
            "content": content,
            "is_error": is_error,
        }),
        result: None,
    }
}

/// Prepend the `<env>` workspace-summary block to the very first
/// user message. Computed once per `run_agent` invocation and reused
/// across all turns: the workspace doesn't change underneath us, and
/// keeping the prefix stable preserves prompt caching on the provider
/// side.
///
/// No-op when `env_xml` is empty or when there is no user message to
/// prepend to (transient state during turn assembly).
pub fn inject_env_block(mut messages: Vec<Message>, env_xml: &str) -> Vec<Message> {
    if env_xml.is_empty() {
        return messages;
    }
    let first_user = messages.iter_mut().find(|m| m.role == Role::User);
    let Some(msg) = first_user else {
        return messages;
    };
    let prefix = format!("{env_xml}\n\n");

    // Anthropic requires `tool_result` blocks to be the *first* content
    // in a user message that responds to a `tool_use`. If this message
    // leads with tool_result(s) (e.g. the user ran a cell directly
    // before sending their first prompt), insert the env text *after*
    // the leading tool_result run rather than before it.
    let insert_at = msg
        .content
        .iter()
        .position(|b| !matches!(b, MessageBlock::ToolResult { .. }))
        .unwrap_or(msg.content.len());

    // If the block at the insertion point is plain text, merge into it
    // to avoid creating an extra block; otherwise insert a new one.
    match msg.content.get_mut(insert_at) {
        Some(MessageBlock::Text { text }) => {
            *text = format!("{prefix}{text}");
        }
        _ => {
            msg.content
                .insert(insert_at, MessageBlock::Text { text: prefix });
        }
    }
    messages
}

/// Append the current plan + any parser warnings to the last user
/// message (or a new trailing user message if there isn't one). The
/// agent reads `<current_plan>` and `<plan_warnings>` on every turn so
/// it can pick up status and detect drift between disk and memory.
pub fn inject_plan(
    mut messages: Vec<Message>,
    plan: &Plan,
    warnings: &[PlanWarning],
) -> Vec<Message> {
    if plan.steps.is_empty() && plan.goal.is_empty() && warnings.is_empty() {
        return messages;
    }
    let body = render_plan_block(plan, warnings);
    let block = MessageBlock::Text { text: body };
    match messages.last_mut() {
        Some(m) if m.role == Role::User => {
            m.content.push(block);
        }
        _ => {
            messages.push(Message {
                role: Role::User,
                content: vec![block],
            });
        }
    }
    messages
}

/// Append the tier-1 `<available_skills>` summary block to the last
/// user message. Each entry carries the skill `name`, on-disk
/// `location`, and one-line `description` — cheap (~50 tokens per
/// skill) and always available. The model loads the full body on
/// demand via the `skill` tool.
///
/// No-op when `skills` is empty.
pub fn inject_skill_summaries(mut messages: Vec<Message>, skills: &[Skill]) -> Vec<Message> {
    if skills.is_empty() {
        return messages;
    }
    let body = render_skills_block(skills);
    let block = MessageBlock::Text { text: body };
    match messages.last_mut() {
        Some(m) if m.role == Role::User => {
            m.content.push(block);
        }
        _ => {
            messages.push(Message {
                role: Role::User,
                content: vec![block],
            });
        }
    }
    messages
}

fn render_skills_block(skills: &[Skill]) -> String {
    use crate::agent::tools::xml_escape;
    let mut out = String::with_capacity(skills.len() * 96);
    out.push_str("<available_skills>\n");
    for s in skills {
        out.push_str("  <skill name=\"");
        out.push_str(&xml_escape(&s.name));
        out.push_str("\" location=\"");
        out.push_str(&xml_escape(&s.location));
        out.push_str("\">");
        // Newlines inside the description are folded to spaces so each
        // skill stays on one logical XML block.
        let desc = s.description.replace(['\n', '\r'], " ");
        out.push_str(&xml_escape(&desc));
        out.push_str("</skill>\n");
    }
    out.push_str("</available_skills>");
    out
}

fn render_plan_block(plan: &Plan, warnings: &[PlanWarning]) -> String {
    let plan_md = crate::plans::render(plan);
    let mut out = String::with_capacity(plan_md.len() + 128);
    out.push_str("<current_plan>\n");
    out.push_str(&plan_md);
    if !plan_md.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("</current_plan>");
    if !warnings.is_empty() {
        out.push_str("\n<plan_warnings>\n");
        for w in warnings {
            out.push_str("- ");
            out.push_str(&w.scope);
            out.push_str(": ");
            out.push_str(&w.message);
            out.push('\n');
        }
        out.push_str("</plan_warnings>");
    }
    out
}

/// Replay metadata for a single tool dispatch performed in the active
/// agent run. Attached to the journal entry by id so subsequent loop
/// iterations can rehydrate the matching tool_use + tool_result pair.
#[derive(Debug, Clone)]
pub struct ToolCallTrace {
    pub entry_id: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub tool_result_xml: String,
    pub is_error: bool,
    /// True once `dedupe_unchanged_reads` collapsed this trace's XML
    /// into a stub. Stubbed traces are never picked as dedupe survivors
    /// and never compared again, which keeps the pass idempotent across
    /// loop iterations.
    pub superseded: bool,
}

/// Collapse the body of duplicate `read` / `glob` / `grep` / `skill`
/// traces so the model never receives the same payload twice — without
/// needlessly rewriting conversation history, which would invalidate
/// the provider's prompt cache (a prefix match over exact bytes).
///
/// Direction is decided by content, not recency:
///
/// - **Content unchanged** (the common case — the model re-reads a file
///   it already has): the *newer* trace is collapsed into an
///   `<…_unchanged same_as="…"/>` stub and the oldest full payload
///   stays where it is. The prefix is untouched, so the cached span
///   keeps hitting.
/// - **Content changed**: newest wins, as before. The old survivor (and
///   any intermediate `_unchanged` stubs for the key) collapse into
///   `<…_superseded by="…"/>` stubs pointing at the new payload. This
///   rewrites history once — the cache re-bills from that message — but
///   stale content must not be the copy the model trusts.
///
/// Operates on `&mut` because callers thread the trace list through
/// the multi-iteration loop and we want the savings to persist into
/// subsequent turns, not just the current `build_messages` pass.
///
/// Only `read` / `glob` / `grep` / `skill` are deduped — tools whose
/// results are pure content. Write tools, plan, and backlog are
/// deliberately untouched: their result XMLs are small and carry
/// semantics (status, refs, error type) the agent may need. Error
/// results never participate (the model needs to see what failed).
pub fn dedupe_unchanged_reads(traces: &mut [ToolCallTrace]) {
    if traces.len() < 2 {
        return;
    }
    // Survivor per key = index of the trace currently holding the full
    // payload. Single forward pass; comparisons are against the
    // survivor's XML, which by construction is never a stub.
    let mut survivor_by_key: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for i in 0..traces.len() {
        let Some(key) = dedupe_key(&traces[i]) else {
            continue;
        };
        if traces[i].is_error || traces[i].superseded {
            continue;
        }
        let Some(&s) = survivor_by_key.get(&key) else {
            survivor_by_key.insert(key, i);
            continue;
        };
        if traces[i].tool_result_xml == traces[s].tool_result_xml {
            // Re-fetch of identical content: collapse the newer copy,
            // keep the prefix byte-stable.
            traces[i].tool_result_xml =
                render_unchanged_stub(&traces[i].tool_name, &key, &traces[s].tool_use_id);
            traces[i].superseded = true;
        } else {
            // Content changed: the new payload becomes the survivor;
            // the old one and any intermediate `_unchanged` stubs for
            // this key re-point at it. That span of history is being
            // rewritten anyway, so the re-pointing is free in cache
            // terms and keeps every "see toolu_X" reference resolvable.
            let new_id = traces[i].tool_use_id.clone();
            traces[s].superseded = true;
            for t in traces[..i].iter_mut() {
                if t.superseded && !t.is_error && dedupe_key(t).as_deref() == Some(key.as_str()) {
                    t.tool_result_xml = render_superseded_stub(&t.tool_name, &key, &new_id);
                }
            }
            survivor_by_key.insert(key, i);
        }
    }
}

/// Stable dedupe key for a trace. `None` means "do not dedupe."
fn dedupe_key(trace: &ToolCallTrace) -> Option<String> {
    match trace.tool_name.as_str() {
        "read" => {
            let path = trace.tool_input.get("path")?.as_str()?;
            // Range matters: read(path, range=[10,20]) and read(path)
            // are not the same call. Include the raw range JSON if
            // present so we don't collapse a partial read into a full
            // one (or vice versa).
            let range = trace
                .tool_input
                .get("range")
                .map(|v| v.to_string())
                .unwrap_or_default();
            Some(format!("read::{path}::{range}"))
        }
        "glob" => {
            let pat = trace.tool_input.get("pattern")?.as_str()?;
            Some(format!("glob::{pat}"))
        }
        "grep" => {
            let pat = trace.tool_input.get("pattern")?.as_str()?;
            let path = trace
                .tool_input
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Some(format!("grep::{pat}::{path}"))
        }
        // A skill load returns the full SKILL.md body verbatim;
        // re-loading the same skill would otherwise duplicate the whole
        // body in context.
        "skill" => {
            let name = trace.tool_input.get("name")?.as_str()?;
            Some(format!("skill::{name}"))
        }
        _ => None,
    }
}

fn render_superseded_stub(tool_name: &str, key: &str, survivor_id: &str) -> String {
    // Stable, terse XML the model can recognise as "already shown".
    // Tag name mirrors the rendered tool output so a quick scan still
    // reads naturally; the `superseded_by` attribute is the contract.
    format!("<{tool_name}_superseded by=\"{survivor_id}\" key=\"{key}\"/>")
}

/// Stub for a later call that returned byte-identical content to an
/// earlier one: "you already have this, see `same_as`". Distinct shape
/// from `_superseded` ("a newer call replaced this") so the model knows
/// which direction to look.
fn render_unchanged_stub(tool_name: &str, key: &str, survivor_id: &str) -> String {
    format!("<{tool_name}_unchanged same_as=\"{survivor_id}\" key=\"{key}\"/>")
}

/// Translate V1 audit events into provider messages.
pub(crate) fn build_messages(
    entries: &[ContextAuditEvent],
    traces: &[ToolCallTrace],
) -> Vec<Message> {
    let out: Vec<Message> = Vec::new();
    let mut pending_user: Vec<MessageBlock> = Vec::new();

    // An emergency reduction replaces only the provider-facing prefix. The
    // source journal is never shortened; entries after the recorded boundary
    // remain visible after the validated summary.
    let reduction = entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, entry)| match &entry.event {
            AuditEvent::ContextReduced {
                mode: ContextReductionMode::EmergencyCompaction,
                summary,
                boundary_entry_id,
                ..
            } => Some((i, summary.clone(), boundary_entry_id.clone())),
            _ => None,
        });
    if let Some((_, summary, boundary)) = reduction {
        if let Some(start) = entries
            .iter()
            .position(|entry| entry.id == boundary)
            .map(|i| i + 1)
        {
            pending_user.push(MessageBlock::Text { text: summary });
            // The marker itself is an audit record, not provider context: F
            // already replaces it. Every entry after the boundary is retained once.
            let post = entries[start..]
                .iter()
                .filter(|entry| {
                    !matches!(
                        entry.event,
                        AuditEvent::ContextReduced {
                            mode: ContextReductionMode::EmergencyCompaction,
                            ..
                        }
                    )
                })
                .cloned()
                .collect::<Vec<_>>();
            return build_messages_from(&post, traces, out, pending_user);
        }
    }
    build_messages_from(entries, traces, out, pending_user)
}

fn build_messages_from(
    entries: &[ContextAuditEvent],
    traces: &[ToolCallTrace],
    mut out: Vec<Message>,
    mut pending_user: Vec<MessageBlock>,
) -> Vec<Message> {
    #[derive(Default)]
    struct ProviderBatch {
        calls: Vec<(String, String, serde_json::Value)>,
        results: HashMap<String, (String, bool)>,
    }

    let mut provider_batches: HashMap<String, ProviderBatch> = HashMap::new();
    let mut batch_start_by_entry: HashMap<&str, String> = HashMap::new();
    let mut hidden_primary_entries: HashSet<String> = HashSet::new();
    for entry in entries {
        let AuditEvent::ToolCall { tool, args, .. } = &entry.event else {
            continue;
        };
        if tool == PROVIDER_BATCH_START {
            let Some(batch_id) = args.get("batch_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let calls = args
                .get("calls")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|call| {
                    Some((
                        call.get("id")?.as_str()?.to_string(),
                        call.get("name")?.as_str()?.to_string(),
                        call.get("input")?.clone(),
                    ))
                })
                .collect();
            provider_batches.insert(
                batch_id.to_string(),
                ProviderBatch {
                    calls,
                    results: HashMap::new(),
                },
            );
            batch_start_by_entry.insert(entry.id.as_str(), batch_id.to_string());
        } else if tool == PROVIDER_BATCH_RESULT {
            let Some(batch_id) = args.get("batch_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(tool_id) = args.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("<tool_result_missing_content>")
                .to_string();
            let is_error = args
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if let Some(primary) = args.get("primary_entry_id").and_then(|v| v.as_str()) {
                hidden_primary_entries.insert(primary.to_string());
            }
            provider_batches
                .entry(batch_id.to_string())
                .or_default()
                .results
                .insert(tool_id.to_string(), (content, is_error));
        }
    }
    let mut trace_by_id: HashMap<&str, &ToolCallTrace> = HashMap::new();
    for t in traces {
        trace_by_id.insert(t.entry_id.as_str(), t);
    }
    let flush_user = |out: &mut Vec<Message>, pending: &mut Vec<MessageBlock>| {
        if !pending.is_empty() {
            out.push(Message {
                role: Role::User,
                content: std::mem::take(pending),
            });
        }
    };
    let mut i = 0;
    while i < entries.len() {
        let e = &entries[i];

        if let Some(batch_id) = batch_start_by_entry.get(e.id.as_str()) {
            if let Some(batch) = provider_batches.get(batch_id) {
                flush_user(&mut out, &mut pending_user);
                out.push(Message {
                    role: Role::Assistant,
                    content: batch
                        .calls
                        .iter()
                        .map(|(id, name, input)| MessageBlock::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        })
                        .collect(),
                });
                pending_user.extend(batch.calls.iter().map(|(id, _, _)| {
                    let (content, is_error) = batch
                        .results
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| ("<tool_result_pending />".into(), true));
                    MessageBlock::ToolResult {
                        tool_use_id: id.clone(),
                        content,
                        is_error,
                    }
                }));
            }
            i += 1;
            continue;
        }
        if matches!(&e.event, AuditEvent::ToolCall { tool, .. } if matches!(
            tool.as_str(),
            PROVIDER_BATCH_RESULT | PROVIDER_BATCH_COMPLETED
        )) || hidden_primary_entries.contains(&e.id)
        {
            i += 1;
            continue;
        }

        // The provider's id is authoritative for every tool dispatched by the
        // agent. This must run before the journal-kind match: CellExec has a
        // synthetic id for user-initiated cells, but a provider cell_run must
        // use the id Hub gave us so its deferred result can be matched.
        if let Some(t) = trace_by_id.get(e.id.as_str()) {
            flush_user(&mut out, &mut pending_user);
            out.push(Message {
                role: Role::Assistant,
                content: vec![MessageBlock::ToolUse {
                    id: t.tool_use_id.clone(),
                    name: t.tool_name.clone(),
                    input: t.tool_input.clone(),
                }],
            });
            pending_user.push(MessageBlock::ToolResult {
                tool_use_id: t.tool_use_id.clone(),
                content: t.tool_result_xml.clone(),
                is_error: t.is_error,
            });
            i += 1;
            continue;
        }

        match &e.event {
            AuditEvent::UserIntent { text } => {
                pending_user.push(MessageBlock::Text { text: text.clone() });
            }
            AuditEvent::AgentText { text } | AuditEvent::AgentReasoning { text } => {
                flush_user(&mut out, &mut pending_user);
                out.push(Message {
                    role: Role::Assistant,
                    content: vec![MessageBlock::Text { text: text.clone() }],
                });
            }
            AuditEvent::CellStarted { .. } => {
                // The matching cell_exec carries the full code + envelope;
                // skip the start-marker on its own.
            }
            AuditEvent::CellExec {
                cell_id,
                code,
                envelope,
                ..
            } => {
                flush_user(&mut out, &mut pending_user);
                // Assistant turn: model called the cell_run tool.
                out.push(Message {
                    role: Role::Assistant,
                    content: vec![MessageBlock::ToolUse {
                        id: tool_use_id_for(cell_id),
                        name: "cell_run".into(),
                        input: serde_json::json!({ "code": code }),
                    }],
                });
                // Tool result: render the cell_exec entry as XML.
                let xml = render_audit_event(&e.id, &e.event);
                pending_user.push(MessageBlock::ToolResult {
                    tool_use_id: tool_use_id_for(cell_id),
                    content: xml,
                    is_error: matches!(
                        envelope.status,
                        crate::fs::session_log::CellStatus::Error
                            | crate::fs::session_log::CellStatus::Aborted
                    ),
                });
            }
            AuditEvent::AgentTurn { .. } => {
                // Pure telemetry; not visible to the model.
            }
            AuditEvent::FileRead { .. }
            | AuditEvent::Glob { .. }
            | AuditEvent::Grep { .. }
            | AuditEvent::FileCreated { .. }
            | AuditEvent::FileEdited { .. }
            | AuditEvent::FileDeleted { .. }
            | AuditEvent::FileMoved { .. }
            | AuditEvent::PlanCreated { .. }
            | AuditEvent::PlanUpdated { .. }
            | AuditEvent::PlanFinished { .. }
            | AuditEvent::BacklogAdded { .. }
            | AuditEvent::BacklogDropped { .. }
            | AuditEvent::BacklogRead { .. }
            | AuditEvent::SkillLoaded { .. } => {
                // Without an active trace, only the rendered journal summary
                // is available. This is the lossy session-resume fallback.
                pending_user.push(MessageBlock::Text {
                    text: render_audit_event(&e.id, &e.event),
                });
            }
            _ => {
                // Everything else gets folded into the next user message as XML.
                pending_user.push(MessageBlock::Text {
                    text: render_audit_event(&e.id, &e.event),
                });
            }
        }
        i += 1;
    }
    flush_user(&mut out, &mut pending_user);
    out
}

/// Stable tool_use id derived from the cell_id. Anthropic requires the id on
/// the assistant tool_use to match the id on the subsequent user tool_result.
pub fn tool_use_id_for(cell_id: &str) -> String {
    format!("toolu_cell_{cell_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::session_log::{CellEnvelope, CellStatus};

    fn e(event: AuditEvent) -> ContextAuditEvent {
        ContextAuditEvent {
            id: uuid::Uuid::now_v7().to_string(),
            event,
        }
    }

    #[test]
    fn user_intent_becomes_user_message() {
        let msgs = build_messages(
            &[e(AuditEvent::UserIntent {
                text: "hello".into(),
            })],
            &[],
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, Role::User);
        assert!(matches!(msgs[0].content[0], MessageBlock::Text { .. }));
    }

    #[test]
    fn emergency_reduction_uses_summary_and_post_boundary_entries() {
        let old = ContextAuditEvent {
            id: "old".into(),
            event: AuditEvent::UserIntent {
                text: "old context".into(),
            },
        };
        let boundary = ContextAuditEvent {
            id: "boundary".into(),
            event: AuditEvent::AgentText {
                text: "old answer".into(),
            },
        };
        let reduced = ContextAuditEvent {
            id: "reduced".into(),
            event: AuditEvent::ContextReduced {
                mode: ContextReductionMode::EmergencyCompaction,
                handoff_id: "h".into(),
                boundary_entry_id: "boundary".into(),
                artifact: "handoffs/h.json".into(),
                summary: "# Objective\nvalidated".into(),
                successor_session_id: None,
            },
        };
        let after = ContextAuditEvent {
            id: "after".into(),
            event: AuditEvent::UserIntent {
                text: "new context".into(),
            },
        };
        let rendered =
            serde_json::to_string(&build_messages(&[old, boundary, reduced, after], &[])).unwrap();
        assert!(rendered.contains("validated") && rendered.contains("new context"));
        assert!(!rendered.contains("old context") && !rendered.contains("old answer"));
        assert_eq!(rendered.matches("validated").count(), 1);
    }

    #[test]
    fn provider_batch_rebuilds_one_ordered_assistant_turn() {
        let calls = vec![
            (
                "call_a".into(),
                "read".into(),
                serde_json::json!({"path": "a"}),
            ),
            (
                "call_b".into(),
                "glob".into(),
                serde_json::json!({"pattern": "b"}),
            ),
        ];
        let start = ContextAuditEvent {
            id: "batch".into(),
            event: provider_batch_start("batch-1", &calls),
        };
        let primary_a = ContextAuditEvent {
            id: "primary-a".into(),
            event: AuditEvent::ToolCall {
                tool: "read".into(),
                args: serde_json::json!({"path": "a"}),
                result: None,
            },
        };
        let primary_b = ContextAuditEvent {
            id: "primary-b".into(),
            event: AuditEvent::ToolCall {
                tool: "glob".into(),
                args: serde_json::json!({"pattern": "b"}),
                result: None,
            },
        };
        let result_a = ContextAuditEvent {
            id: "result-a".into(),
            event: provider_batch_result(
                "batch-1",
                "call_a",
                "read",
                &calls[0].2,
                Some("primary-a"),
                "<read>a</read>",
                false,
            ),
        };
        let result_b = ContextAuditEvent {
            id: "result-b".into(),
            event: provider_batch_result(
                "batch-1",
                "call_b",
                "glob",
                &calls[1].2,
                Some("primary-b"),
                "<glob>b</glob>",
                false,
            ),
        };
        let messages = build_messages(&[start, primary_a, result_a, primary_b, result_b], &[]);
        assert_eq!(messages.len(), 2);
        assert!(matches!(messages[0].role, Role::Assistant));
        assert!(matches!(messages[1].role, Role::User));
        assert!(
            matches!(messages[0].content[0], MessageBlock::ToolUse { ref id, .. } if id == "call_a")
        );
        assert!(
            matches!(messages[0].content[1], MessageBlock::ToolUse { ref id, .. } if id == "call_b")
        );
        assert!(
            matches!(messages[1].content[0], MessageBlock::ToolResult { ref tool_use_id, .. } if tool_use_id == "call_a")
        );
        assert!(
            matches!(messages[1].content[1], MessageBlock::ToolResult { ref tool_use_id, .. } if tool_use_id == "call_b")
        );
    }

    #[test]
    fn malformed_emergency_boundary_keeps_the_full_journal_visible() {
        let original = ContextAuditEvent {
            id: "original".into(),
            event: AuditEvent::UserIntent {
                text: "do not hide this".into(),
            },
        };
        let malformed = ContextAuditEvent {
            id: "reduced".into(),
            event: AuditEvent::ContextReduced {
                mode: ContextReductionMode::EmergencyCompaction,
                handoff_id: "h".into(),
                boundary_entry_id: "missing".into(),
                artifact: "handoffs/h.json".into(),
                summary: "untrusted summary".into(),
                successor_session_id: None,
            },
        };
        let rendered = serde_json::to_string(&build_messages(&[original, malformed], &[]))
            .unwrap_or_else(|error| panic!("serialize messages: {error}"));
        assert!(rendered.contains("do not hide this"));
        assert!(rendered.contains("untrusted summary"));
    }

    #[test]
    fn cell_exec_maps_to_tool_use_and_result() {
        let env = CellEnvelope {
            status: CellStatus::Ok,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: Some(1),
            result: None,
            introspection: None,
            displays: Vec::new(),
        };
        let msgs = build_messages(
            &[
                e(AuditEvent::UserIntent {
                    text: "compute".into(),
                }),
                e(AuditEvent::CellStarted {
                    cell_id: "c1".into(),
                    language: "python".into(),
                    code: "1+1".into(),
                }),
                e(AuditEvent::CellExec {
                    cell_id: "c1".into(),
                    language: "python".into(),
                    code: "1+1".into(),
                    envelope: Box::new(env),
                }),
            ],
            &[],
        );
        // user, assistant (tool_use), user (tool_result)
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].role, Role::Assistant);
        assert!(matches!(msgs[1].content[0], MessageBlock::ToolUse { .. }));
        assert_eq!(msgs[2].role, Role::User);
        assert!(matches!(
            msgs[2].content[0],
            MessageBlock::ToolResult { .. }
        ));
    }

    #[test]
    fn traced_cell_exec_preserves_provider_tool_id() {
        let env = CellEnvelope {
            status: CellStatus::Ok,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: Some(1),
            result: None,
            introspection: None,
            displays: Vec::new(),
        };
        let entry = e(AuditEvent::CellExec {
            cell_id: "c1".into(),
            language: "python".into(),
            code: "1+1".into(),
            envelope: Box::new(env),
        });
        let trace = ToolCallTrace {
            entry_id: entry.id.clone(),
            tool_use_id: "toolu_provider_cell".into(),
            tool_name: "cell_run".into(),
            tool_input: serde_json::json!({"code": "1+1"}),
            tool_result_xml: "<cell_exec/>".into(),
            is_error: false,
            superseded: false,
        };

        let msgs = build_messages(&[entry], &[trace]);
        assert!(matches!(
            &msgs[0].content[0],
            MessageBlock::ToolUse { id, .. } if id == "toolu_provider_cell"
        ));
        assert!(matches!(
            &msgs[1].content[0],
            MessageBlock::ToolResult { tool_use_id, .. } if tool_use_id == "toolu_provider_cell"
        ));
    }

    #[test]
    fn agent_turn_is_not_visible() {
        let msgs = build_messages(
            &[
                e(AuditEvent::UserIntent { text: "hi".into() }),
                e(AuditEvent::AgentTurn {
                    model: "m".into(),
                    input_tokens: None,
                    output_tokens: None,
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                    duration_ms: 1,
                    stop_reason: None,
                    tool_calls: None,
                    tool_errors: None,
                }),
            ],
            &[],
        );
        // Just the user message; AgentTurn omitted.
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn plan_created_rehydrates_from_trace() {
        let entry = e(AuditEvent::PlanCreated {
            goal: "x".into(),
            step_count: 1,
            version: 1,
            replaced_previous: false,
        });
        let trace = ToolCallTrace {
            entry_id: entry.id.clone(),
            tool_use_id: "toolu_plan_1".into(),
            tool_name: "plan".into(),
            tool_input: serde_json::json!({"op": "create", "goal": "x"}),
            tool_result_xml: "<plan_created/>".into(),
            is_error: false,
            superseded: false,
        };
        let msgs = build_messages(
            &[e(AuditEvent::UserIntent { text: "go".into() }), entry],
            &[trace],
        );
        // user, assistant(tool_use), user(tool_result)
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[1].content[0], MessageBlock::ToolUse { .. }));
        assert!(matches!(
            msgs[2].content[0],
            MessageBlock::ToolResult { .. }
        ));
    }

    #[test]
    fn backlog_added_rehydrates_from_trace() {
        let entry = e(AuditEvent::BacklogAdded {
            id: "B1".into(),
            item: "x".into(),
            source: None,
        });
        let trace = ToolCallTrace {
            entry_id: entry.id.clone(),
            tool_use_id: "toolu_b_1".into(),
            tool_name: "backlog".into(),
            tool_input: serde_json::json!({"op": "add", "item": "x"}),
            tool_result_xml: "<backlog_added/>".into(),
            is_error: false,
            superseded: false,
        };
        let msgs = build_messages(
            &[e(AuditEvent::UserIntent { text: "go".into() }), entry],
            &[trace],
        );
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[1].content[0], MessageBlock::ToolUse { .. }));
    }

    #[test]
    fn backlog_read_rehydrates_from_trace() {
        // Regression: BacklogRead used to fall through to the catch-all
        // arm and render as a self-closing <backlog_read/> summary with
        // no tool_result, which caused the model to re-call backlog
        // every turn (doom-loop).
        let entry = e(AuditEvent::BacklogRead {
            open: 1,
            dropped: 0,
        });
        let trace = ToolCallTrace {
            entry_id: entry.id.clone(),
            tool_use_id: "toolu_b_r_1".into(),
            tool_name: "backlog".into(),
            tool_input: serde_json::json!({"op": "read"}),
            tool_result_xml:
                "<backlog open=\"1\" dropped=\"0\">\n  <open>\n    <item id=\"B1\">x</item>\n  </open>\n</backlog>"
                    .into(),
            is_error: false,
            superseded: false,
        };
        let msgs = build_messages(
            &[e(AuditEvent::UserIntent { text: "go".into() }), entry],
            &[trace],
        );
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[1].content[0], MessageBlock::ToolUse { .. }));
        assert!(matches!(
            msgs[2].content[0],
            MessageBlock::ToolResult { .. }
        ));
    }

    #[test]
    fn file_read_rehydrates_from_trace() {
        let entry = e(AuditEvent::FileRead {
            path: "src/main.rs".into(),
            range_start: None,
            range_end: None,
            total_lines: 10,
            returned_lines: 10,
            truncated: false,
        });
        let trace = ToolCallTrace {
            entry_id: entry.id.clone(),
            tool_use_id: "toolu_read_1".into(),
            tool_name: "read".into(),
            tool_input: serde_json::json!({"path": "src/main.rs"}),
            tool_result_xml: "<read path=\"src/main.rs\">fn main() {}</read>".into(),
            is_error: false,
            superseded: false,
        };
        let msgs = build_messages(
            &[e(AuditEvent::UserIntent { text: "hi".into() }), entry],
            &[trace],
        );
        // user, assistant(tool_use), user(tool_result)
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[1].content[0], MessageBlock::ToolUse { .. }));
        assert!(matches!(
            msgs[2].content[0],
            MessageBlock::ToolResult { .. }
        ));
    }

    #[test]
    fn inject_plan_appends_to_last_user_message() {
        use crate::plans::{Plan, PlanStep, StepStatus};
        let plan = Plan {
            goal: "find baseline".into(),
            steps: vec![PlanStep {
                id: "01_a".into(),
                status: StepStatus::Approved,
                question: "q".into(),
                method: "m".into(),
                risks: "—".into(),
                result: String::new(),
                refs: Vec::new(),
                reason: String::new(),
                commit_sha: String::new(),
                sync_commit_sha: String::new(),
            }],
            ..Default::default()
        };
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text {
                text: "hello".into(),
            }],
        }];
        let out = super::inject_plan(msgs, &plan, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, Role::User);
        assert_eq!(out[0].content.len(), 2);
        match &out[0].content[1] {
            MessageBlock::Text { text } => {
                assert!(text.contains("<current_plan>"), "got: {text}");
                assert!(text.contains("Goal: find baseline"), "got: {text}");
                assert!(text.contains("### 01_a"), "got: {text}");
                assert!(!text.contains("<plan_warnings>"), "no warnings");
            }
            other => panic!("expected Text block, got {other:?}"),
        }
    }

    #[test]
    fn inject_skill_summaries_appends_block() {
        use crate::skills::{Skill, SkillSource};
        let skill = Skill {
            name: "audit-data".into(),
            description: "Audit a tabular dataset before any modelling.".into(),
            license: None,
            compatibility: None,
            metadata: Default::default(),
            allowed_tools: vec![],
            source: SkillSource::Workspace,
            location: ".agent/skills/audit-data".into(),
            body: "body".into(),
        };
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text {
                text: "hello".into(),
            }],
        }];
        let out = super::inject_skill_summaries(msgs, &[skill]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content.len(), 2);
        let MessageBlock::Text { text } = &out[0].content[1] else {
            panic!("expected text")
        };
        assert!(text.contains("<available_skills>"), "got: {text}");
        assert!(text.contains("name=\"audit-data\""), "got: {text}");
        assert!(
            text.contains("location=\".agent/skills/audit-data\""),
            "got: {text}"
        );
        assert!(text.contains("Audit a tabular"), "got: {text}");
    }

    #[test]
    fn inject_skill_summaries_noop_when_empty() {
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }];
        let out = super::inject_skill_summaries(msgs, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].content.len(), 1);
    }

    #[test]
    fn inject_skill_summaries_escapes_xml_meta_chars() {
        // The names that reach this renderer would normally have been
        // rejected by `skills::parse::validate_name`; the test exercises
        // the escaper as defense-in-depth in case a malformed name ever
        // sneaks past discovery via a future code path.
        use crate::skills::{Skill, SkillSource};
        let skill = Skill {
            name: "weird<&>name".into(),
            description: "desc with < and >".into(),
            license: None,
            compatibility: None,
            metadata: Default::default(),
            allowed_tools: vec![],
            source: SkillSource::Workspace,
            location: "loc<&>".into(),
            body: String::new(),
        };
        let out = super::inject_skill_summaries(vec![], &[skill]);
        let MessageBlock::Text { text } = &out[0].content[0] else {
            panic!("expected text")
        };
        assert!(
            text.contains("name=\"weird&lt;&amp;&gt;name\""),
            "got: {text}"
        );
        assert!(
            text.contains("location=\"loc&lt;&amp;&gt;\""),
            "got: {text}"
        );
        assert!(text.contains("desc with &lt; and &gt;"), "got: {text}");
    }

    #[test]
    fn inject_plan_skips_empty_plan() {
        use crate::plans::Plan;
        let plan = Plan::default();
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }];
        let out = super::inject_plan(msgs, &plan, &[]);
        assert_eq!(out.len(), 1, "no extra message appended");
        assert_eq!(out[0].content.len(), 1, "no extra block appended");
        match &out[0].content[0] {
            MessageBlock::Text { text } => assert_eq!(text, "hi"),
            other => panic!("expected unchanged text block, got {other:?}"),
        }
    }

    #[test]
    fn inject_plan_includes_warnings_block() {
        use crate::plans::{Plan, PlanWarning};
        let plan = Plan {
            goal: "g".into(),
            ..Default::default()
        };
        let warns = vec![PlanWarning::new("step:01_a", "missing Method")];
        let out = super::inject_plan(vec![], &plan, &warns);
        let MessageBlock::Text { text } = &out[0].content[0] else {
            panic!("expected text")
        };
        assert!(text.contains("<plan_warnings>"), "got: {text}");
        assert!(text.contains("step:01_a: missing Method"), "got: {text}");
    }

    #[test]
    fn inject_env_block_prepends_to_first_user_text() {
        let msgs = vec![
            Message {
                role: Role::User,
                content: vec![MessageBlock::Text {
                    text: "hello".into(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![MessageBlock::Text {
                    text: "world".into(),
                }],
            },
        ];
        let out = super::inject_env_block(msgs, "<env>X</env>");
        let MessageBlock::Text { text } = &out[0].content[0] else {
            panic!("expected text")
        };
        assert!(text.starts_with("<env>X</env>"), "got: {text}");
        assert!(text.ends_with("hello"), "got: {text}");
        // Second message untouched.
        let MessageBlock::Text { text } = &out[1].content[0] else {
            panic!("expected text")
        };
        assert_eq!(text, "world");
    }

    #[test]
    fn inject_env_block_noop_when_empty_xml() {
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }];
        let out = super::inject_env_block(msgs, "");
        let MessageBlock::Text { text } = &out[0].content[0] else {
            panic!("expected text")
        };
        assert_eq!(text, "hi");
    }

    #[test]
    fn inject_env_block_noop_when_no_user_message() {
        let msgs = vec![Message {
            role: Role::Assistant,
            content: vec![MessageBlock::Text { text: "x".into() }],
        }];
        let out = super::inject_env_block(msgs, "<env>X</env>");
        // Assistant message unmodified; no synthetic user appended.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].role, Role::Assistant);
        let MessageBlock::Text { text } = &out[0].content[0] else {
            panic!("expected text")
        };
        assert_eq!(text, "x");
    }

    #[test]
    fn inject_env_block_skips_non_user_messages_first() {
        // First message is assistant; the second (user) gets the env.
        let msgs = vec![
            Message {
                role: Role::Assistant,
                content: vec![MessageBlock::Text { text: "a".into() }],
            },
            Message {
                role: Role::User,
                content: vec![MessageBlock::Text { text: "u".into() }],
            },
        ];
        let out = super::inject_env_block(msgs, "<env>X</env>");
        let MessageBlock::Text { text } = &out[0].content[0] else {
            panic!("expected text")
        };
        assert_eq!(text, "a", "assistant untouched");
        let MessageBlock::Text { text } = &out[1].content[0] else {
            panic!("expected text")
        };
        assert!(text.starts_with("<env>X</env>"), "got: {text}");
    }

    #[test]
    fn inject_env_block_keeps_tool_result_first() {
        // First user message leads with a tool_result (user ran a cell
        // directly before prompting). Env text must NOT push in front of
        // it — Anthropic requires tool_result to be the first block in a
        // tool-responding user message.
        let msgs = vec![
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
                content: vec![
                    MessageBlock::ToolResult {
                        tool_use_id: "toolu_cell_c1".into(),
                        content: "<cell_exec/>".into(),
                        is_error: false,
                    },
                    MessageBlock::Text {
                        text: "ok improve it".into(),
                    },
                ],
            },
        ];
        let out = super::inject_env_block(msgs, "<env>X</env>");
        // The user message must still START with the tool_result.
        assert!(
            matches!(out[1].content[0], MessageBlock::ToolResult { .. }),
            "tool_result must remain first; got {:?}",
            out[1].content[0]
        );
        // Env text was merged into the following text block.
        let MessageBlock::Text { text } = &out[1].content[1] else {
            panic!("expected text after tool_result")
        };
        assert!(text.starts_with("<env>X</env>"), "got: {text}");
        assert!(text.contains("ok improve it"), "got: {text}");
    }

    fn read_trace(entry_id: &str, tool_use_id: &str, path: &str, body: &str) -> ToolCallTrace {
        ToolCallTrace {
            entry_id: entry_id.into(),
            tool_use_id: tool_use_id.into(),
            tool_name: "read".into(),
            tool_input: serde_json::json!({ "path": path }),
            tool_result_xml: body.into(),
            is_error: false,
            superseded: false,
        }
    }

    #[test]
    fn dedupe_collapses_earlier_read_when_content_changed() {
        let mut traces = vec![
            read_trace("e1", "toolu_r1", "src/foo.rs", "<read>OLD</read>"),
            read_trace("e2", "toolu_r2", "src/foo.rs", "<read>NEW</read>"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert!(
            traces[0].tool_result_xml.contains("read_superseded"),
            "got: {}",
            traces[0].tool_result_xml
        );
        assert!(traces[0].tool_result_xml.contains("by=\"toolu_r2\""));
        assert_eq!(
            traces[1].tool_result_xml, "<read>NEW</read>",
            "newest left intact"
        );
    }

    #[test]
    fn dedupe_collapses_newer_read_when_content_identical() {
        // The cache-preserving hot path: re-reading an unchanged file
        // must stub the NEWER trace and leave the earlier payload (the
        // cached prefix) byte-identical.
        let mut traces = vec![
            read_trace("e1", "toolu_r1", "src/foo.rs", "<read>SAME</read>"),
            read_trace("e2", "toolu_r2", "src/foo.rs", "<read>SAME</read>"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert_eq!(
            traces[0].tool_result_xml, "<read>SAME</read>",
            "oldest full payload intact"
        );
        assert!(
            traces[1].tool_result_xml.contains("read_unchanged"),
            "got: {}",
            traces[1].tool_result_xml
        );
        assert!(traces[1].tool_result_xml.contains("same_as=\"toolu_r1\""));
        assert!(traces[1].superseded);
        assert!(!traces[0].superseded);
    }

    #[test]
    fn dedupe_is_idempotent_and_keeps_oldest_survivor_across_passes() {
        let mut traces = vec![
            read_trace("e1", "toolu_r1", "src/foo.rs", "<read>SAME</read>"),
            read_trace("e2", "toolu_r2", "src/foo.rs", "<read>SAME</read>"),
            read_trace("e3", "toolu_r3", "src/foo.rs", "<read>SAME</read>"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        let snapshot: Vec<String> = traces.iter().map(|t| t.tool_result_xml.clone()).collect();
        // Both later reads point at the oldest survivor, not at each other.
        assert_eq!(traces[0].tool_result_xml, "<read>SAME</read>");
        assert!(traces[1].tool_result_xml.contains("same_as=\"toolu_r1\""));
        assert!(traces[2].tool_result_xml.contains("same_as=\"toolu_r1\""));
        // A second pass (next loop iteration) must change nothing.
        super::dedupe_unchanged_reads(&mut traces);
        let after: Vec<String> = traces.iter().map(|t| t.tool_result_xml.clone()).collect();
        assert_eq!(snapshot, after);
    }

    #[test]
    fn dedupe_repoints_unchanged_stubs_when_content_changes() {
        let mut traces = vec![
            read_trace("e1", "toolu_r1", "src/foo.rs", "<read>V1</read>"),
            read_trace("e2", "toolu_r2", "src/foo.rs", "<read>V1</read>"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert!(traces[1].tool_result_xml.contains("same_as=\"toolu_r1\""));
        // The file changes on disk; a third read returns new content.
        traces.push(read_trace(
            "e3",
            "toolu_r3",
            "src/foo.rs",
            "<read>V2</read>",
        ));
        super::dedupe_unchanged_reads(&mut traces);
        // New content survives; the old survivor and the intermediate
        // `_unchanged` stub both re-point at it.
        assert_eq!(traces[2].tool_result_xml, "<read>V2</read>");
        assert!(
            traces[0].tool_result_xml.contains("read_superseded")
                && traces[0].tool_result_xml.contains("by=\"toolu_r3\""),
            "got: {}",
            traces[0].tool_result_xml
        );
        assert!(
            traces[1].tool_result_xml.contains("by=\"toolu_r3\""),
            "got: {}",
            traces[1].tool_result_xml
        );
    }

    #[test]
    fn dedupe_collapses_repeated_skill_loads() {
        let skill_trace = |entry_id: &str, tool_use_id: &str, body: &str| ToolCallTrace {
            entry_id: entry_id.into(),
            tool_use_id: tool_use_id.into(),
            tool_name: "skill".into(),
            tool_input: serde_json::json!({ "name": "audit-data" }),
            tool_result_xml: body.into(),
            is_error: false,
            superseded: false,
        };
        let mut traces = vec![
            skill_trace("e1", "toolu_s1", "loaded skill\n# audit-data\nbody"),
            skill_trace("e2", "toolu_s2", "loaded skill\n# audit-data\nbody"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert_eq!(
            traces[0].tool_result_xml,
            "loaded skill\n# audit-data\nbody"
        );
        assert!(
            traces[1].tool_result_xml.contains("skill_unchanged"),
            "got: {}",
            traces[1].tool_result_xml
        );
        assert!(traces[1]
            .tool_result_xml
            .contains("key=\"skill::audit-data\""));
    }

    #[test]
    fn dedupe_preserves_different_paths() {
        let mut traces = vec![
            read_trace("e1", "toolu_r1", "src/foo.rs", "<read>foo</read>"),
            read_trace("e2", "toolu_r2", "src/bar.rs", "<read>bar</read>"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert_eq!(traces[0].tool_result_xml, "<read>foo</read>");
        assert_eq!(traces[1].tool_result_xml, "<read>bar</read>");
    }

    #[test]
    fn dedupe_keeps_range_specific_reads_separate() {
        let mut traces = vec![
            ToolCallTrace {
                entry_id: "e1".into(),
                tool_use_id: "toolu_r1".into(),
                tool_name: "read".into(),
                tool_input: serde_json::json!({"path": "src/foo.rs", "range": [10, 20]}),
                tool_result_xml: "<read>slice</read>".into(),
                is_error: false,
                superseded: false,
            },
            ToolCallTrace {
                entry_id: "e2".into(),
                tool_use_id: "toolu_r2".into(),
                tool_name: "read".into(),
                tool_input: serde_json::json!({"path": "src/foo.rs"}),
                tool_result_xml: "<read>full</read>".into(),
                is_error: false,
                superseded: false,
            },
        ];
        super::dedupe_unchanged_reads(&mut traces);
        // Different range/no-range => different calls; both kept.
        assert_eq!(traces[0].tool_result_xml, "<read>slice</read>");
        assert_eq!(traces[1].tool_result_xml, "<read>full</read>");
    }

    #[test]
    fn dedupe_leaves_error_results_alone() {
        let mut traces = vec![
            ToolCallTrace {
                entry_id: "e1".into(),
                tool_use_id: "toolu_r1".into(),
                tool_name: "read".into(),
                tool_input: serde_json::json!({"path": "src/foo.rs"}),
                tool_result_xml: "<tool_error type=\"not-found\"/>".into(),
                is_error: true,
                superseded: false,
            },
            read_trace("e2", "toolu_r2", "src/foo.rs", "<read>NEW</read>"),
        ];
        super::dedupe_unchanged_reads(&mut traces);
        // The errored earlier call is not collapsed; the model needs to
        // see what failed alongside the eventual success.
        assert!(traces[0].tool_result_xml.contains("tool_error"));
        assert_eq!(traces[1].tool_result_xml, "<read>NEW</read>");
    }

    #[test]
    fn dedupe_handles_glob_and_grep() {
        let mut traces = vec![
            ToolCallTrace {
                entry_id: "e1".into(),
                tool_use_id: "toolu_g1".into(),
                tool_name: "glob".into(),
                tool_input: serde_json::json!({"pattern": "**/*.rs"}),
                tool_result_xml: "<glob>old</glob>".into(),
                is_error: false,
                superseded: false,
            },
            ToolCallTrace {
                entry_id: "e2".into(),
                tool_use_id: "toolu_g2".into(),
                tool_name: "glob".into(),
                tool_input: serde_json::json!({"pattern": "**/*.rs"}),
                tool_result_xml: "<glob>new</glob>".into(),
                is_error: false,
                superseded: false,
            },
            ToolCallTrace {
                entry_id: "e3".into(),
                tool_use_id: "toolu_gr1".into(),
                tool_name: "grep".into(),
                tool_input: serde_json::json!({"pattern": "TODO", "path": "src"}),
                tool_result_xml: "<grep>old</grep>".into(),
                is_error: false,
                superseded: false,
            },
            ToolCallTrace {
                entry_id: "e4".into(),
                tool_use_id: "toolu_gr2".into(),
                tool_name: "grep".into(),
                tool_input: serde_json::json!({"pattern": "TODO", "path": "src"}),
                tool_result_xml: "<grep>new</grep>".into(),
                is_error: false,
                superseded: false,
            },
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert!(traces[0].tool_result_xml.contains("glob_superseded"));
        assert_eq!(traces[1].tool_result_xml, "<glob>new</glob>");
        assert!(traces[2].tool_result_xml.contains("grep_superseded"));
        assert_eq!(traces[3].tool_result_xml, "<grep>new</grep>");
    }

    #[test]
    fn dedupe_ignores_unrelated_tools() {
        // plan/backlog/file_edit traces must never be touched.
        let mut traces = vec![
            ToolCallTrace {
                entry_id: "e1".into(),
                tool_use_id: "toolu_p1".into(),
                tool_name: "plan".into(),
                tool_input: serde_json::json!({"op": "update", "step_id": "01_a"}),
                tool_result_xml: "<plan_updated/>".into(),
                is_error: false,
                superseded: false,
            },
            ToolCallTrace {
                entry_id: "e2".into(),
                tool_use_id: "toolu_p2".into(),
                tool_name: "plan".into(),
                tool_input: serde_json::json!({"op": "update", "step_id": "01_a"}),
                tool_result_xml: "<plan_updated/>".into(),
                is_error: false,
                superseded: false,
            },
        ];
        super::dedupe_unchanged_reads(&mut traces);
        assert_eq!(traces[0].tool_result_xml, "<plan_updated/>");
        assert_eq!(traces[1].tool_result_xml, "<plan_updated/>");
    }

    #[test]
    fn file_read_without_trace_falls_back_to_text() {
        let msgs = build_messages(
            &[
                e(AuditEvent::UserIntent { text: "hi".into() }),
                e(AuditEvent::FileRead {
                    path: "src/main.rs".into(),
                    range_start: None,
                    range_end: None,
                    total_lines: 10,
                    returned_lines: 10,
                    truncated: false,
                }),
            ],
            &[],
        );
        // Both folded into the same user message as text.
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[0].content.len(), 2);
    }
}
