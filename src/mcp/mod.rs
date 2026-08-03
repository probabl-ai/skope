//! Stateless MCP Streamable HTTP endpoint hosted by the daemon.
//!
//! MCP is deliberately a thin adapter here. The daemon owns the session,
//! journal, approvals, and Python kernel; every request reads that state and
//! dispatches through the same `Op` path as the WebSocket clients.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::core::ops::{dispatch, OpOutcome};
use crate::core::{Daemon, SessionHandle};
use crate::fs::session_log::{AuditEvent, Event as SessionEvent, PermissionDecision};
use crate::plans::Plan;
use crate::transport::proto::{Event, Op, PlanApprovalAction};

pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// HTTP response returned by the MCP adapter.
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

impl Request {
    fn notification(&self) -> bool {
        self.id.is_none()
    }
}

/// Handle one MCP HTTP request. GET is intentionally unsupported: this server
/// has no server-to-client stream and does not need MCP session state.
pub async fn handle(
    daemon: &Daemon,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Response {
    if !valid_origin(headers) {
        return error_response(403, "origin is not allowed");
    }
    if method != "POST" {
        return error_response(405, "only POST is supported at /mcp");
    }
    if let Some(version) = header(headers, "MCP-Protocol-Version") {
        if version != PROTOCOL_VERSION {
            return error_response(400, "unsupported MCP protocol version");
        }
    }

    let request: Request = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => {
            return json_response(400, jsonrpc_error(Value::Null, -32700, error.to_string()))
        }
    };
    let notification = request.notification();
    let id = request.id.clone().unwrap_or(Value::Null);
    let result = match handle_request(daemon, &request).await {
        Some(result) => result,
        None if notification => return accepted_response(),
        None => jsonrpc_error(id, -32601, "method not found"),
    };
    if notification {
        return accepted_response();
    }
    json_response(200, result)
}

async fn handle_request(daemon: &Daemon, request: &Request) -> Option<Value> {
    match request.method.as_str() {
        "initialize" => Some(jsonrpc_result(
            request.id.clone().unwrap_or(Value::Null),
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "skope", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "skope is a persistent Python data-science agent hosted by this daemon. Use task_start for work, task_status to read the complete current state, task_resolve for the pending approval, and task_stop to cancel a run. The daemon owns the Python kernel and the journal."
            }),
        )),
        "notifications/initialized" | "notifications/cancelled" => Some(Value::Null),
        "ping" => Some(jsonrpc_result(
            request.id.clone().unwrap_or(Value::Null),
            json!({}),
        )),
        "tools/list" => Some(jsonrpc_result(
            request.id.clone().unwrap_or(Value::Null),
            json!({ "tools": tool_definitions() }),
        )),
        "tools/call" => Some(tool_call(daemon, request).await),
        _ => None,
    }
}

async fn tool_call(daemon: &Daemon, request: &Request) -> Value {
    let id = request.id.clone().unwrap_or(Value::Null);
    let name = request
        .params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = request
        .params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let result = match dispatch_tool(daemon, name, &args).await {
        Ok(snapshot) => tool_result(snapshot),
        Err(error) => tool_error(error.to_string()),
    };
    jsonrpc_result(id, result)
}

async fn dispatch_tool(daemon: &Daemon, name: &str, args: &Value) -> Result<Value> {
    let state = daemon.current();
    match name {
        "task_start" => {
            let prompt = string_arg(args, "prompt")?;
            if prompt.trim().is_empty() {
                bail!("prompt is empty");
            }
            if pending_gate(&state).is_some() || state.agent_busy() {
                bail!("busy: call task_status or task_stop");
            }
            if state.provider().is_none() {
                bail!("the agent provider is disabled; configure credentials first");
            }
            dispatch_checked(daemon, Op::AgentRun { prompt }).await?;
        }
        "task_status" => {}
        "task_resolve" => {
            let gate = pending_gate(&state).context("no gate pending")?;
            let decision = string_arg(args, "decision")?;
            match decision.as_str() {
                "edit" => {
                    if !gate.is_plan() {
                        bail!("edit applies to plan gates only");
                    }
                    let plan = string_arg(args, "plan")?;
                    dispatch_checked(
                        daemon,
                        Op::EditPlan {
                            request_id: gate.request_id,
                            content: plan,
                        },
                    )
                    .await?;
                }
                "approve" | "deny" => {
                    let approve = decision == "approve";
                    let op = if gate.is_plan() {
                        Op::ApprovePlan {
                            request_id: gate.request_id,
                            action: if approve {
                                PlanApprovalAction::Approve
                            } else {
                                PlanApprovalAction::Deny
                            },
                        }
                    } else {
                        Op::ApprovePermission {
                            request_id: gate.request_id,
                            decision: if approve {
                                PermissionDecision::AllowSession
                            } else {
                                PermissionDecision::Deny
                            },
                        }
                    };
                    dispatch_checked(daemon, op).await?;
                }
                _ => bail!("decision must be approve, deny, or edit"),
            }
        }
        "task_stop" => {
            dispatch_checked(daemon, Op::AgentCancel).await?;
        }
        _ => bail!("unknown tool `{name}`"),
    }
    Ok(snapshot(&daemon.current()))
}

async fn dispatch_checked(daemon: &Daemon, op: Op) -> Result<()> {
    if let OpOutcome::Send(events) = dispatch(daemon, op).await {
        if let Some(Event::Error { message, .. }) = events
            .into_iter()
            .find(|event| matches!(event, Event::Error { .. }))
        {
            bail!("{message}");
        }
    }
    Ok(())
}

fn snapshot(state: &SessionHandle) -> Value {
    let records = state.replay_records().unwrap_or_else(|error| {
        tracing::warn!(%error, "read session records for MCP snapshot failed");
        Vec::new()
    });
    let gate = pending_gate(state);
    let running = state.agent_busy();
    let (plan, _) = state.plan_store().current().unwrap_or_default();
    let mut value = json!({
        "state": if gate.is_some() { "gate" } else if running { "running" } else { "idle" },
        "session": { "id": state.session_id().to_string() },
        "plan": plan_view(&plan),
        "context": context_view(&state.context_status()),
    });
    if let Some(gate) = gate {
        value["gate"] = serde_json::to_value(gate).unwrap_or_default();
    }
    if let Some(text) = latest_agent_text(&records) {
        value["note"] = json!(text);
        if !running && value["state"] == "idle" {
            value["summary"] = json!(text);
        }
    }
    if let Some(error) = records
        .iter()
        .rev()
        .find_map(|record| match record.event() {
            SessionEvent::Audit {
                event: AuditEvent::Error { message, .. },
                ..
            } => Some(message.clone()),
            _ => None,
        })
    {
        value["error"] = json!(error);
    }
    value
}

fn context_view(context: &crate::agent::reducer::ContextStatus) -> Value {
    serde_json::to_value(context).unwrap_or_default()
}

fn latest_agent_text(records: &[crate::fs::session_log::ValidatedRecord]) -> Option<String> {
    records
        .iter()
        .rev()
        .find_map(|record| match record.event() {
            SessionEvent::Audit {
                event: AuditEvent::AgentText { text },
                ..
            } => Some(text.clone()),
            _ => None,
        })
}

fn plan_view(plan: &Plan) -> Value {
    json!({
        "progress": progress_line(plan),
        "steps": plan.steps.iter().map(|step| json!({
            "id": step.id,
            "status": step.status.as_str(),
            "question": step.question,
            "result": (!step.result.is_empty()).then_some(step.result.clone()),
            "reason": (!step.reason.is_empty()).then_some(step.reason.clone()),
            "refs": step.refs,
            "commit": (!step.commit_sha.is_empty()).then_some(step.commit_sha.clone()),
        })).collect::<Vec<_>>(),
        "markdown": crate::plans::render(plan),
    })
}

fn progress_line(plan: &Plan) -> String {
    let (done, in_progress, planned, abandoned) = plan.progress();
    let mut parts = vec![
        format!("{done} done"),
        format!("{in_progress} in_progress"),
        format!("{planned} planned"),
    ];
    if abandoned > 0 {
        parts.push(format!("{abandoned} abandoned"));
    }
    parts.join(" · ")
}

fn pending_gate(state: &SessionHandle) -> Option<crate::mcp::Gate> {
    let mut pending = std::collections::HashMap::new();
    let records = state.replay_records().ok()?;
    for record in records {
        let SessionEvent::Audit { event, .. } = record.event() else {
            continue;
        };
        match event {
            AuditEvent::PermissionRequested {
                request_id,
                tool,
                scope,
                rationale,
            } => {
                pending.insert(
                    request_id.clone(),
                    (tool.clone(), scope.clone(), rationale.clone()),
                );
            }
            AuditEvent::PermissionDecided { request_id, .. } => {
                pending.remove(request_id);
            }
            _ => {}
        }
    }
    let (request_id, (tool, scope, why)) = pending.into_iter().last()?;
    let plan_markdown = if tool.starts_with("plan.") {
        state
            .plan_store()
            .current()
            .ok()
            .map(|(plan, _)| crate::plans::render(&plan))
    } else {
        None
    };
    Some(crate::mcp::Gate {
        kind: if tool.starts_with("plan.") {
            "plan"
        } else {
            "write"
        }
        .into(),
        tool,
        scope,
        why,
        plan_markdown,
        request_id,
    })
}

#[derive(serde::Serialize)]
struct Gate {
    kind: String,
    tool: String,
    scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_markdown: Option<String>,
    #[serde(skip)]
    request_id: String,
}

impl Gate {
    fn is_plan(&self) -> bool {
        self.kind == "plan"
    }
}

fn tool_definitions() -> Value {
    json!([
        { "name": "task_start", "description": "Start one task. Returns the complete current daemon state.", "inputSchema": { "type": "object", "required": ["prompt"], "additionalProperties": false, "properties": { "prompt": { "type": "string" } } } },
        { "name": "task_status", "description": "Read the complete current daemon state. Never blocks.", "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} } },
        { "name": "task_resolve", "description": "Resolve the pending plan or write gate. Approve, deny, or edit a plan.", "inputSchema": { "type": "object", "required": ["decision"], "additionalProperties": false, "properties": { "decision": { "type": "string", "enum": ["approve", "deny", "edit"] }, "plan": { "type": "string" } } } },
        { "name": "task_stop", "description": "Cancel the current agent run.", "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} } }
    ])
}

fn tool_result(value: Value) -> Value {
    json!({ "content": [{ "type": "text", "text": value.to_string() }], "structuredContent": value, "isError": false })
}

fn tool_error(message: String) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

fn string_arg(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("missing required string argument `{key}`"))
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn json_response(status: u16, value: Value) -> Response {
    Response {
        status,
        content_type: "application/json",
        body: serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
    }
}

fn error_response(status: u16, message: &str) -> Response {
    Response {
        status,
        content_type: "text/plain; charset=utf-8",
        body: message.as_bytes().to_vec(),
    }
}

fn accepted_response() -> Response {
    Response {
        status: 202,
        content_type: "text/plain; charset=utf-8",
        body: Vec::new(),
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn valid_origin(headers: &[(String, String)]) -> bool {
    match header(headers, "Origin") {
        None => true,
        Some(origin) => ["http://localhost", "http://127.0.0.1", "http://[::1]"]
            .into_iter()
            .any(|allowed| origin == allowed || origin.starts_with(&format!("{allowed}:"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_snapshot_has_operational_fields() {
        let context = crate::agent::reducer::ContextStatus::new(
            "openrouter/openai/gpt-5.6",
            Some(crate::agent::reducer::ContextUsage {
                observed_tokens: 12_000,
                effective_limit: 1_031_568,
                estimated: false,
            }),
            true,
        );
        let value = context_view(&context);
        assert_eq!(value["model"], "openrouter/openai/gpt-5.6");
        assert_eq!(value["observed_tokens"], 12_000);
        assert_eq!(value["effective_limit_tokens"], 1_031_568);
        assert_eq!(value["rollover_pending"], true);
        assert_eq!(value["rollover_threshold"], json!(1.0 / 3.0));
        assert_eq!(value["compaction_threshold"], json!(3.0 / 7.0));
    }
}
