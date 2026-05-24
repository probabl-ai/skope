//! Build a provider conversation from the notebook.
//!
//! Per-entry alternating mapping: user_intent → user message; agent_text /
//! agent_reasoning → assistant text; cell_started/cell_exec → assistant
//! tool_use + user tool_result pair. Everything else is rendered to XML
//! and folded into the most recent user message (or wrapped in one).
//!
//! Read-family tools (`read`, `glob`, `grep`) and other tools whose
//! notebook entries don't store the full payload reconstruct their
//! tool_result blocks from the in-memory `ToolCallTrace` list that the
//! agent run accumulates. The trace is keyed by entry id so we attach
//! the right XML to the right `tool_use_id`.

use std::collections::HashMap;

use crate::agent::provider::{Message, MessageBlock, Role};
use crate::fs::notebook::{Entry, EntryKind};
use crate::fs::render::render_entry;

pub const SYSTEM_PROMPT: &str = include_str!("system.md");

/// Replay metadata for a single tool dispatch performed in the active
/// agent run. Attached to the notebook entry by id so subsequent loop
/// iterations can rehydrate the matching tool_use + tool_result pair.
#[derive(Debug, Clone)]
pub struct ToolCallTrace {
    pub entry_id: String,
    pub tool_use_id: String,
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub tool_result_xml: String,
    pub is_error: bool,
}

/// Translate a sequence of notebook entries into provider messages.
pub fn build_messages(entries: &[Entry], traces: &[ToolCallTrace]) -> Vec<Message> {
    let mut trace_by_id: HashMap<&str, &ToolCallTrace> = HashMap::new();
    for t in traces {
        trace_by_id.insert(t.entry_id.as_str(), t);
    }

    let mut out: Vec<Message> = Vec::new();
    let mut pending_user: Vec<MessageBlock> = Vec::new();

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
        match &e.kind {
            EntryKind::UserIntent { text } => {
                pending_user.push(MessageBlock::Text { text: text.clone() });
            }
            EntryKind::AgentText { text } | EntryKind::AgentReasoning { text } => {
                flush_user(&mut out, &mut pending_user);
                out.push(Message {
                    role: Role::Assistant,
                    content: vec![MessageBlock::Text { text: text.clone() }],
                });
            }
            EntryKind::CellStarted { .. } => {
                // The matching cell_exec carries the full code + envelope;
                // skip the start-marker on its own.
            }
            EntryKind::CellExec {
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
                let xml = render_entry(e);
                pending_user.push(MessageBlock::ToolResult {
                    tool_use_id: tool_use_id_for(cell_id),
                    content: xml,
                    is_error: matches!(
                        envelope.status,
                        crate::fs::notebook::CellStatus::Error
                            | crate::fs::notebook::CellStatus::Aborted
                    ),
                });
            }
            EntryKind::AgentTurn { .. } => {
                // Pure telemetry; not visible to the model.
            }
            EntryKind::FileRead { .. }
            | EntryKind::Glob { .. }
            | EntryKind::Grep { .. }
            | EntryKind::FileCreated { .. }
            | EntryKind::FileEdited { .. }
            | EntryKind::FileDeleted { .. }
            | EntryKind::FileMoved { .. } => {
                // These tool calls store summary metadata on the notebook
                // but the full XML lives in the in-memory trace. Rehydrate
                // the tool_use + tool_result pair if we have the trace;
                // otherwise fall back to the rendered summary (lossy).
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
                } else {
                    pending_user.push(MessageBlock::Text {
                        text: render_entry(e),
                    });
                }
            }
            _ => {
                // Everything else gets folded into the next user message as XML.
                pending_user.push(MessageBlock::Text {
                    text: render_entry(e),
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
    use crate::fs::notebook::{CellEnvelope, CellStatus, EntryKind};

    fn e(kind: EntryKind) -> Entry {
        Entry {
            id: "01TEST".into(),
            ts: "2026-05-24T00:00:00Z".into(),
            kind,
        }
    }

    #[test]
    fn user_intent_becomes_user_message() {
        let msgs = build_messages(
            &[e(EntryKind::UserIntent {
                text: "hello".into(),
            })],
            &[],
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, Role::User);
        assert!(matches!(msgs[0].content[0], MessageBlock::Text { .. }));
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
                e(EntryKind::UserIntent {
                    text: "compute".into(),
                }),
                e(EntryKind::CellStarted {
                    cell_id: "c1".into(),
                    language: "python".into(),
                    code: "1+1".into(),
                }),
                e(EntryKind::CellExec {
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
    fn agent_turn_is_not_visible() {
        let msgs = build_messages(
            &[
                e(EntryKind::UserIntent { text: "hi".into() }),
                e(EntryKind::AgentTurn {
                    model: "m".into(),
                    input_tokens: None,
                    output_tokens: None,
                    duration_ms: 1,
                    stop_reason: None,
                    tool_calls: None,
                }),
            ],
            &[],
        );
        // Just the user message; AgentTurn omitted.
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn file_read_rehydrates_from_trace() {
        let entry = e(EntryKind::FileRead {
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
        };
        let msgs = build_messages(
            &[e(EntryKind::UserIntent { text: "hi".into() }), entry],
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
    fn file_read_without_trace_falls_back_to_text() {
        let msgs = build_messages(
            &[
                e(EntryKind::UserIntent { text: "hi".into() }),
                e(EntryKind::FileRead {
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
