//! Tool definitions and dispatch.
//!
//! v0 ships exactly one tool: `cell_run`. The dispatcher takes the model's
//! tool_use input, validates it, calls SessionHandle::cell_run, and returns
//! a string suitable for the user/tool_result message (the rendered
//! `<cell_exec>` XML).

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use ulid::Ulid;

use crate::agent::provider::ToolSpec;
use crate::core::SessionHandle;
use crate::fs::notebook::{CellStatus, Entry, EntryKind};
use crate::fs::render::render_entry;

pub fn registry() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "cell_run".into(),
        description: "Run a Python cell in the user's notebook session. The kernel is persistent: variables and imports survive across calls. Returns stdout, stderr, the value of the last expression (preview + structured introspection), and the cell's duration.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Python source code to execute. Multi-line allowed. The last expression's value, if any, is returned as the cell result."
                }
            },
            "required": ["code"]
        }),
    }]
}

#[derive(Debug, Deserialize)]
struct CellRunInput {
    code: String,
}

/// Outcome of a tool dispatch. The `content` is what we send back as the
/// tool_result content; `is_error` flags it for the provider.
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// Canonical key for doom-loop detection: tool name + normalized args.
    pub doom_key: String,
}

pub async fn dispatch(
    state: &SessionHandle,
    name: &str,
    input: serde_json::Value,
) -> Result<ToolOutcome> {
    match name {
        "cell_run" => run_cell_tool(state, input).await,
        other => Err(anyhow!("unknown tool: {other}")),
    }
}

async fn run_cell_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: CellRunInput =
        serde_json::from_value(input.clone()).context("cell_run requires a `code` string")?;
    let cell_id = Ulid::new().to_string();
    // The agent uses its own concurrency model; ensure we don't trip the
    // session-wide cell flight flag. We hold/release it for the duration.
    if !state.try_acquire_cell() {
        return Ok(ToolOutcome {
            content: "<error>another cell is already running in this session</error>".into(),
            is_error: true,
            doom_key: doom_key(&parsed.code),
        });
    }
    let outcome = state
        .cell_run(cell_id.clone(), "python".into(), parsed.code.clone())
        .await;
    state.release_cell();

    let envelope = match outcome {
        Ok(Some(env)) => env,
        Ok(None) => {
            return Ok(ToolOutcome {
                content: "<error>kernel exited before cell completion</error>".into(),
                is_error: true,
                doom_key: doom_key(&parsed.code),
            });
        }
        Err(e) => {
            return Ok(ToolOutcome {
                content: format!("<error>cell_run failed: {e}</error>"),
                is_error: true,
                doom_key: doom_key(&parsed.code),
            });
        }
    };

    let is_error = matches!(envelope.status, CellStatus::Error | CellStatus::Aborted);

    // Render the persisted cell_exec entry's XML for the model.
    let entry = Entry {
        id: cell_id.clone(),
        ts: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "?".into()),
        kind: EntryKind::CellExec {
            cell_id,
            language: "python".into(),
            code: parsed.code.clone(),
            envelope: Box::new(envelope),
        },
    };
    let xml = render_entry(&entry);
    Ok(ToolOutcome {
        content: xml,
        is_error,
        doom_key: doom_key(&parsed.code),
    })
}

/// Normalize tool args into a stable string for doom-loop detection.
fn doom_key(code: &str) -> String {
    format!("cell_run::{}", code.trim())
}
