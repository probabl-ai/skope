//! Minimal JSON-RPC 2.0 framing for MCP over stdio.
//!
//! MCP stdio transport is newline-delimited JSON-RPC: one message per line,
//! no embedded newlines (`serde_json::to_string` satisfies this). We
//! implement just the surface the bridge needs — `initialize`, `tools/list`,
//! `tools/call`, `ping` — plus the `notifications/*` no-ops, and we *call*
//! two methods in the other direction (see `host.rs`).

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

    /// The progress token this call asked us to report against, if any. Only
    /// present when the host opted in, so progress stays best-effort.
    pub fn progress_token(&self) -> Option<Value> {
        self.params.get("_meta")?.get("progressToken").cloned()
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

/// Whether the client declared the `elicitation` capability in its
/// `initialize` params. Without it skope never asks the other side anything
/// and the surface reduces to waiting calls plus `skope_status`.
pub fn client_supports_elicitation(params: &Value) -> bool {
    params
        .get("capabilities")
        .and_then(|c| c.get("elicitation"))
        .is_some()
}

/// The `initialize` result. skope declares only `tools`; `elicitation` is a
/// *client* capability, which we read rather than announce.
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

/// Classify one inbound line: a call from the host, or a response to a
/// request we made.
pub enum Inbound {
    /// `{"method": …}` — the host is calling us.
    Call(Request),
    /// `{"id": "skope-N", "result"|"error": …}` — an answer to our request.
    Answer { id: String, result: Value },
    /// Unparseable, or a response we cannot attribute.
    Junk(String),
}

/// Split stdin traffic. A message carrying an id we issued is an answer;
/// anything with a `method` is a call. See `design/30-mcp-schema.md` § 8.
pub fn classify(line: &str) -> Inbound {
    let value: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Inbound::Junk(e.to_string()),
    };
    if value.get("method").is_some() {
        return match serde_json::from_value::<Request>(value) {
            Ok(req) => Inbound::Call(req),
            Err(e) => Inbound::Junk(e.to_string()),
        };
    }
    let id = value.get("id").and_then(Value::as_str).unwrap_or_default();
    if id.starts_with(super::host::ID_PREFIX) {
        // An `error` response means the other side refused; treat it as an
        // empty answer so the caller's "no decision" path runs.
        let result = value.get("result").cloned().unwrap_or_else(|| json!({}));
        return Inbound::Answer {
            id: id.to_string(),
            result,
        };
    }
    Inbound::Junk(format!("unattributable message: {line}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_declares_tools_only() {
        let r = initialize_result();
        assert_eq!(r["capabilities"]["tools"]["listChanged"], false);
        assert!(
            r["capabilities"].get("elicitation").is_none(),
            "elicitation is a client capability, not ours"
        );
        assert_eq!(r["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn elicitation_capability_is_read_from_the_client() {
        assert!(client_supports_elicitation(
            &json!({"capabilities": {"elicitation": {}}})
        ));
        assert!(!client_supports_elicitation(&json!({"capabilities": {}})));
        assert!(!client_supports_elicitation(&json!({})));
    }

    #[test]
    fn a_call_is_classified_as_a_call() {
        match classify(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#) {
            Inbound::Call(req) => {
                assert_eq!(req.method, "tools/list");
                assert!(!req.is_notification());
            }
            _ => panic!("expected a call"),
        }
    }

    #[test]
    fn our_own_id_comes_back_as_an_answer() {
        match classify(r#"{"jsonrpc":"2.0","id":"skope-1","result":{"action":"accept"}}"#) {
            Inbound::Answer { id, result } => {
                assert_eq!(id, "skope-1");
                assert_eq!(result["action"], "accept");
            }
            _ => panic!("expected an answer"),
        }
        // An error response still resolves the wait, with no decision in it.
        match classify(r#"{"jsonrpc":"2.0","id":"skope-2","error":{"code":-1,"message":"no"}}"#) {
            Inbound::Answer { id, result } => {
                assert_eq!(id, "skope-2");
                assert_eq!(result, json!({}));
            }
            _ => panic!("expected an answer"),
        }
    }

    #[test]
    fn a_foreign_response_is_not_mistaken_for_ours() {
        match classify(r#"{"jsonrpc":"2.0","id":"7","result":{}}"#) {
            Inbound::Junk(_) => {}
            _ => panic!("only skope-prefixed ids are ours"),
        }
        match classify("not json") {
            Inbound::Junk(_) => {}
            _ => panic!("expected junk"),
        }
    }

    #[test]
    fn progress_token_is_read_from_meta() {
        let req: Request = serde_json::from_value(json!({
            "id": 1, "method": "tools/call",
            "params": { "name": "skope_start", "_meta": { "progressToken": "abc" } }
        }))
        .expect("parse");
        assert_eq!(req.progress_token(), Some(json!("abc")));

        let plain: Request =
            serde_json::from_value(json!({"id": 2, "method": "tools/call", "params": {}}))
                .expect("parse");
        assert!(plain.progress_token().is_none());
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
