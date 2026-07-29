//! Minimal JSON-RPC 2.0 framing for MCP over stdio.
//!
//! MCP stdio transport is newline-delimited JSON-RPC: one message per line,
//! no embedded newlines (`serde_json::to_string` satisfies this). We
//! implement just the surface the bridge needs — `initialize`, `tools/list`,
//! `tools/call`, `ping` — plus the `notifications/*` no-ops. Nothing is sent in
//! the other direction: no portable mechanism reaches a host's model, and the
//! ones that reach a human are deprecated (`design/29` § *Callbacks*).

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
    pub const INVALID_PARAMS: i64 = -32602;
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

/// The `initialize` result. skope declares only `tools` — it never calls back
/// into the client, so it needs nothing from it.
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "skope",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "skope is a persistent Python data-science agent on this \
    machine, in one of three states: idle, running, gate. skope_start gives it \
    work — call it again for each new task — and waits until there is news: a gate \
    to answer or the run finishing. At a gate, answer with skope_resolve (approve, \
    deny, or edit the plan) or the run stays parked. skope_status answers at once \
    with everything readable: state, the pending gate, what changed, and the plan \
    with every step's status and result — after a run finishes that is the whole \
    report, so do not ask for logs. A failed step brings its own output tail in \
    since.errors[]. skope_stop cancels the run. The kernel and the journal survive \
    restarts of this bridge.",
    })
}

/// A successful `tools/call`: the envelope as `structuredContent`, mirrored
/// as JSON text for clients that ignore structured output (the spec asks for
/// both).
pub fn tool_result(value: &Value) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [ { "type": "text", "text": text } ],
        "structuredContent": value,
        "isError": false,
    })
}

/// A failed tool call. MCP convention: report tool errors as a result with
/// `isError: true` (not a protocol-level error), so the model sees and can
/// recover from them.
pub fn tool_error(message: impl std::fmt::Display) -> Value {
    json!({
        "content": [ { "type": "text", "text": message.to_string() } ],
        "isError": true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_declares_tools_only() {
        let r = initialize_result();
        assert_eq!(r["capabilities"]["tools"]["listChanged"], false);
        assert!(
            r["capabilities"].as_object().map(|c| c.len()) == Some(1),
            "skope declares tools and nothing else: {r}"
        );
        assert_eq!(r["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn a_request_and_a_notification_are_told_apart() {
        let req: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .expect("parse");
        assert_eq!(req.method, "tools/list");
        assert!(!req.is_notification());

        let note: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .expect("parse");
        assert!(note.is_notification());
    }

    #[test]
    fn tool_result_carries_structured_and_text() {
        let r = tool_result(&json!({"state":"idle"}));
        assert_eq!(r["structuredContent"]["state"], "idle");
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("idle"));
        assert_eq!(r["isError"], false);
    }
}
