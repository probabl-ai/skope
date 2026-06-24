//! Minimal JSON-RPC 2.0 framing for MCP over stdio.
//!
//! MCP stdio transport is newline-delimited JSON-RPC: one message per
//! line, no embedded newlines (`serde_json::to_string` satisfies this).
//! We implement just the surface the bridge needs — `initialize`,
//! `tools/list`, `tools/call`, `ping` — plus the `notifications/*` no-ops.

use serde::Deserialize;
use serde_json::{json, Value};

/// The MCP protocol revision we speak.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// A decoded client→server message. An absent `id` marks a notification
/// (no response expected).
#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    pub fn is_notification(&self) -> bool {
        self.id.is_none()
    }
}

/// JSON-RPC error codes we use.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const METHOD_NOT_FOUND: i64 = -32601;
}

/// `{"jsonrpc":"2.0","id":<id>,"result":<result>}`
pub fn result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// `{"jsonrpc":"2.0","id":<id>,"error":{...}}`
pub fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

/// The `initialize` result: advertise the tools capability and identify
/// the server.
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "skope",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "skope is a persistent, sandboxed Python agent you drive \
    step by step. Call skope_task to start a run; it returns a checkpoint \
    (`gate`, `done`, or `stopped`). At a `gate`, decide with skope_resolve and \
    it advances to the next checkpoint. Pull bodies on demand with \
    skope_read_cell / skope_read_change; never dump everything. The kernel \
    persists across gates.",
    })
}

/// Wrap a successful tool payload in the MCP `tools/call` result shape:
/// a single JSON text block.
pub fn tool_text(value: &Value) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({ "content": [ { "type": "text", "text": text } ], "isError": false })
}

/// A failed tool call. MCP convention: report tool errors as a result
/// with `isError: true` (not a protocol-level error), so the model sees
/// and can recover from them.
pub fn tool_error(message: impl std::fmt::Display) -> Value {
    json!({
        "content": [ { "type": "text", "text": message.to_string() } ],
        "isError": true,
    })
}
