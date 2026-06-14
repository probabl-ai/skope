//! The tool surface: definitions for `tools/list` and dispatch for
//! `tools/call`. See `design/26-mcp-bridge.md` § *Tools*.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::bridge::Bridge;

/// The full set of tool definitions for `tools/list`.
pub fn definitions() -> Value {
    json!([
        {
            "name": "skope_task",
            "description": "Start a skope run. Returns one checkpoint: a `gate` to \
    decide (resolve with skope_resolve), `done` (run finished, see `summary`), or \
    `stopped`. Refuses if a gate is already pending or the provider is disabled.",
            "inputSchema": {
                "type": "object",
                "properties": { "prompt": { "type": "string", "description": "The task for skope." } },
                "required": ["prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "skope_resolve",
            "description": "Decide the pending gate and advance to the next \
    checkpoint. Plan gates accept approve/deny/edit; permission gates accept \
    allow_once/allow_session/allow_always/deny. `edit` rewrites plan.md and \
    re-returns the same gate (non-terminal); pass the edited markdown in `content`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": { "type": "string", "description": "The gate's request_id." },
                    "decision": {
                        "type": "string",
                        "enum": ["approve", "deny", "edit",
                                 "allow_once", "allow_session", "allow_always"]
                    },
                    "content": {
                        "type": "string",
                        "description": "Edited plan.md markdown; required when decision is `edit`."
                    }
                },
                "required": ["request_id", "decision"],
                "additionalProperties": false
            }
        },
        {
            "name": "skope_cancel",
            "description": "Cancel the in-flight run. Drains to the closing \
    checkpoint and returns a `stopped` outcome.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "skope_read_cell",
            "description": "Full record of one cell (or script) by id: code, \
    stdout, stderr, status. Use when a result looks off or you need the number.",
            "inputSchema": {
                "type": "object",
                "properties": { "cell_id": { "type": "string" } },
                "required": ["cell_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "skope_read_change",
            "description": "The diff (or new-file head) for a changed path, \
    reconstructed from the pre-state snapshot and current bytes.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }
        },
        {
            "name": "skope_get_plan",
            "description": "The full plan.md markdown plus parsed steps and \
    progress.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "skope_changes",
            "description": "The compact change index over a wider window \
    (everything after `since`, or the whole session). Includes git commit SHAs.",
            "inputSchema": {
                "type": "object",
                "properties": { "since": { "type": "string", "description": "Journal entry id (exclusive)." } },
                "additionalProperties": false
            }
        },
        {
            "name": "skope_status",
            "description": "Run state (idle/gated), pending gate, provider/autonomy, \
    plan progress, journal cursor.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "skope_run_cell",
            "description": "Run a Python cell directly on the live kernel (off the \
    plan loop) and return its envelope. Peek at state without a full agent run.",
            "inputSchema": {
                "type": "object",
                "properties": { "code": { "type": "string" } },
                "required": ["code"],
                "additionalProperties": false
            }
        },
        {
            "name": "skope_set_autonomy",
            "description": "Admin: set the session autonomy level (L2 or L3).",
            "inputSchema": {
                "type": "object",
                "properties": { "level": { "type": "string", "enum": ["L2", "L3"] } },
                "required": ["level"],
                "additionalProperties": false
            }
        },
        {
            "name": "skope_reset_kernel",
            "description": "Admin: replace the Python kernel with a fresh process. \
    All in-memory state is lost.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        }
    ])
}

/// Dispatch a `tools/call` to the bridge. Returns the tool's payload
/// `Value` on success; `Err` is surfaced to the host as an `isError`
/// tool result.
pub async fn call(bridge: &mut Bridge, name: &str, args: &Value) -> Result<Value> {
    match name {
        "skope_task" => {
            let prompt = str_arg(args, "prompt")?;
            Ok(json!(bridge.task(prompt).await?))
        }
        "skope_resolve" => {
            let request_id = str_arg(args, "request_id")?;
            let decision = str_arg(args, "decision")?;
            let content = opt_str_arg(args, "content");
            Ok(json!(bridge.resolve(request_id, &decision, content).await?))
        }
        "skope_cancel" => Ok(json!(bridge.cancel().await?)),
        "skope_read_cell" => {
            let cell_id = str_arg(args, "cell_id")?;
            bridge.read_cell(&cell_id)
        }
        "skope_read_change" => {
            let path = str_arg(args, "path")?;
            bridge.read_change(&path)
        }
        "skope_get_plan" => Ok(bridge.get_plan()),
        "skope_changes" => {
            let since = opt_str_arg(args, "since");
            Ok(bridge.changes(since.as_deref()))
        }
        "skope_status" => Ok(bridge.status()),
        "skope_run_cell" => {
            let code = str_arg(args, "code")?;
            bridge.run_cell(code).await
        }
        "skope_set_autonomy" => {
            let level = str_arg(args, "level")?;
            bridge.set_autonomy(level).await
        }
        "skope_reset_kernel" => bridge.reset_kernel().await,
        other => bail!("unknown tool `{other}`"),
    }
}

fn str_arg(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing required string argument `{key}`"))
}

fn opt_str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}
