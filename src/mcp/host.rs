//! The server→host direction: one shared stdout, plus the two calls skope
//! makes *into* the client.
//!
//! - `elicitation/create` — standard MCP, capability-gated. The one method
//!   that both states something and gets an answer back (`design/29` §
//!   *Callbacks*).
//! - `notifications/progress` — best-effort liveness for a waiting call.
//!
//! stdout is behind a mutex because two writers share it: tool replies from
//! the stdio loop and these calls from the pump. Responses to our requests
//! arrive on stdin interleaved with the host's own calls, so every id we
//! issue is prefixed `skope-` and routed back here.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncWriteExt, Stdout};
use tokio::sync::{oneshot, Mutex};
use tracing::{debug, warn};

/// Prefix on every JSON-RPC id skope issues. A message arriving on stdin
/// with such an id is a *response to us*, never a call.
pub const ID_PREFIX: &str = "skope-";

/// How long an unanswered elicitation is kept before it is dropped. The
/// dialog may sit open indefinitely; this only stops the pending map from
/// growing without bound.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3600);

pub struct Host {
    out: Mutex<Stdout>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    /// Whether the client declared `elicitation` at `initialize`.
    elicitation: bool,
}

impl Host {
    pub fn new(out: Stdout) -> Self {
        Self {
            out: Mutex::new(out),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            elicitation: false,
        }
    }

    /// Record what the client said it supports. Called once, from
    /// `initialize`, before any tool can run.
    pub fn set_elicitation(&mut self, supported: bool) {
        self.elicitation = supported;
    }

    pub fn supports_elicitation(&self) -> bool {
        self.elicitation
    }

    /// Write one JSON-RPC message as a line on stdout.
    pub async fn write(&self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value).context("serialize message")?;
        line.push('\n');
        let mut out = self.out.lock().await;
        out.write_all(line.as_bytes())
            .await
            .context("write stdout")?;
        out.flush().await.context("flush stdout")
    }

    /// Ask the other side something and wait for the answer. `None` when the
    /// client can't be asked, the request fails, or nobody answers.
    ///
    /// The answer comes from a person (or their `Elicitation` hook) — never
    /// from the host's model. See `design/29` § *Callbacks*.
    pub async fn elicit(&self, message: String, schema: Value) -> Option<Value> {
        if !self.elicitation {
            debug!("client declared no elicitation capability; not asking");
            return None;
        }
        let id = format!("{ID_PREFIX}{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "elicitation/create",
            "params": { "message": message, "requestedSchema": schema },
        });
        if let Err(e) = self.write(&req).await {
            warn!(error = %e, "failed to send elicitation");
            self.pending.lock().await.remove(&id);
            return None;
        }

        match tokio::time::timeout(ANSWER_TIMEOUT, rx).await {
            Ok(Ok(result)) => Some(result),
            Ok(Err(_)) => None, // sender dropped
            Err(_) => {
                warn!(%id, "elicitation went unanswered");
                self.pending.lock().await.remove(&id);
                None
            }
        }
    }

    /// Route a response that arrived on stdin. Returns false when the id is
    /// not one of ours — the caller then treats the message as a host call.
    pub async fn resolve(&self, id: &str, result: Value) -> bool {
        match self.pending.lock().await.remove(id) {
            Some(tx) => {
                let _ = tx.send(result);
                true
            }
            None => false,
        }
    }

    /// One progress tick for a call that carried a `progressToken`.
    pub async fn progress(&self, token: &Value, elapsed_s: u64, total_s: u64, message: &str) {
        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": {
                "progressToken": token,
                "progress": elapsed_s,
                "total": total_s,
                "message": message,
            },
        });
        if let Err(e) = self.write(&note).await {
            debug!(error = %e, "progress notification dropped");
        }
    }
}

/// The `requestedSchema` for a gate decision. Flat and primitive-typed, as
/// the spec requires.
pub fn decision_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "decision": { "type": "string", "enum": ["approve", "deny"],
                          "description": "approve lets skope continue; deny refuses this step." }
        },
        "required": ["decision"],
    })
}

/// Read `{"action":"accept","content":{"decision":"…"}}` out of an
/// elicitation result. Anything else — `decline`, `cancel`, a malformed
/// answer — is *not* an approval, and the two are distinguished because
/// declining denies while cancelling leaves the gate pending.
pub fn answered_decision(result: &Value) -> Answer {
    match result.get("action").and_then(Value::as_str) {
        Some("accept") => match result
            .get("content")
            .and_then(|c| c.get("decision"))
            .and_then(Value::as_str)
        {
            Some("approve") => Answer::Approve,
            Some("deny") => Answer::Deny,
            _ => Answer::None,
        },
        Some("decline") => Answer::Deny,
        _ => Answer::None,
    }
}

/// What the other side said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Approve,
    Deny,
    /// Cancelled, unanswered, or unreadable: leave the gate pending.
    None,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_carries_the_decision() {
        assert_eq!(
            answered_decision(&json!({"action":"accept","content":{"decision":"approve"}})),
            Answer::Approve
        );
        assert_eq!(
            answered_decision(&json!({"action":"accept","content":{"decision":"deny"}})),
            Answer::Deny
        );
    }

    #[test]
    fn declining_denies_but_cancelling_leaves_it_pending() {
        assert_eq!(
            answered_decision(&json!({"action":"decline"})),
            Answer::Deny
        );
        assert_eq!(answered_decision(&json!({"action":"cancel"})), Answer::None);
        assert_eq!(answered_decision(&json!({})), Answer::None);
        // Accepted but unreadable content is not an approval.
        assert_eq!(
            answered_decision(&json!({"action":"accept","content":{}})),
            Answer::None
        );
    }

    #[tokio::test]
    async fn elicit_is_silent_without_the_capability() {
        let host = Host::new(tokio::io::stdout());
        assert!(!host.supports_elicitation());
        assert!(host.elicit("hi".into(), decision_schema()).await.is_none());
    }

    #[tokio::test]
    async fn resolve_ignores_ids_we_did_not_issue() {
        let host = Host::new(tokio::io::stdout());
        assert!(!host.resolve("42", json!({})).await);
    }
}
