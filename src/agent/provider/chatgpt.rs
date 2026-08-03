//! ChatGPT (Codex backend) provider.
//!
//! Talks to the private `chatgpt.com/backend-api/codex/responses`
//! endpoint that the OpenAI Codex CLI uses. Authenticated by the
//! `ChatGptAuth` token bundle established via `skope login chatgpt`;
//! refreshes the access token on demand under a per-process lock.
//!
//! Wire shape is the OpenAI **Responses** API (not Chat Completions):
//! `instructions`, `input` items, `function_call` / `function_call_output`,
//! reasoning, all streamed via SSE events typed `response.*`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde::Serialize;
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, warn};

use super::chatgpt_auth::ChatGptAuth;
use super::http::{classify_http_status, classify_send_error};
use super::sse::{find_sse_terminator, sse_data, sse_term_len};
use super::{
    Message, MessageBlock, Provider, ProviderCallContext, ProviderError, ProviderEvent, Role,
    ToolSpec,
};

const ORIGINATOR: &str = "codex_cli_rs";
const OPENAI_BETA: &str = "responses=experimental";

pub struct ChatGptProvider {
    client: Client,
    auth: Arc<Mutex<ChatGptAuth>>,
    model: String,
    responses_url: String,
    auth_base_url: String,
    response_ids: Arc<Mutex<HashMap<String, String>>>,
    input_lengths: Arc<Mutex<HashMap<String, usize>>>,
}

impl ChatGptProvider {
    pub fn new(
        auth: ChatGptAuth,
        model: String,
        base_url: String,
        auth_base_url: String,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .context("build reqwest client")?;
        let base = base_url.trim_end_matches('/').to_string();
        Ok(Self {
            client,
            auth: Arc::new(Mutex::new(auth)),
            model,
            responses_url: format!("{base}/responses"),
            auth_base_url,
            response_ids: Arc::new(Mutex::new(HashMap::new())),
            input_lengths: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Acquire current credentials, refreshing if needed. Returns
    /// `(access_token, account_id)` cloned out from under the lock.
    /// Refresh errors carry their own transient/permanent classification
    /// (see `ChatGptAuth::refresh_if_needed`).
    async fn current_creds(&self) -> Result<(String, String), ProviderError> {
        let mut guard = self.auth.lock().await;
        guard
            .refresh_if_needed(&self.client, &self.auth_base_url)
            .await?;
        Ok((guard.access_token.clone(), guard.account_id.clone()))
    }
}

#[derive(Debug, Serialize)]
struct Request<'a> {
    model: &'a str,
    instructions: &'a str,
    input: Vec<InputItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    reasoning: Reasoning,
    stream: bool,
    store: bool,
    prompt_cache_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct Reasoning {
    effort: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
enum InputItem {
    #[serde(rename = "message")]
    Message {
        role: &'static str,
        content: Vec<ContentPart>,
    },
    #[serde(rename = "function_call")]
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    #[serde(rename = "function_call_output")]
    FunctionCallOutput { call_id: String, output: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
enum ContentPart {
    #[serde(rename = "input_text")]
    InputText { text: String },
    #[serde(rename = "output_text")]
    OutputText { text: String },
}

#[derive(Debug, Clone, Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
}

#[async_trait]
impl Provider for ChatGptProvider {
    fn model(&self) -> &str {
        &self.model
    }

    async fn validate(&self) -> Result<(), ProviderError> {
        // The official codex_cli_rs does NOT preflight /responses. Every
        // attempt we made to mirror that endpoint with a "ping" probe
        // drifted from stream()'s real request — stream:false,
        // max_output_tokens, intermittent transient timeouts — and the
        // daemon kept reporting the agent disabled while real prompts
        // worked fine. The only meaningful boot check is "is the OAuth
        // token usable"; current_creds() proves that via refresh_if_needed,
        // whose errors carry transient/permanent classification: a
        // definitive token rejection disables the agent via
        // run_provider_validation's Permanent arm, while a network blip
        // is inconclusive and keeps the provider configured. Bad model /
        // account / backend state surfaces on the user's first prompt,
        // same place official Codex surfaces it.
        self.current_creds().await?;
        Ok(())
    }

    async fn stream(
        &self,
        context: &ProviderCallContext,
        system: &str,
        messages: Vec<Message>,
        tools: Vec<ToolSpec>,
        events: mpsc::Sender<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        let input = build_input_items(messages);
        let wire_tools: Vec<WireTool> = tools
            .iter()
            .map(|t| WireTool {
                ty: "function",
                name: &t.name,
                description: &t.description,
                parameters: &t.input_schema,
            })
            .collect();
        // Up to two attempts: if the first comes back 401, refresh the
        // token forcefully and retry once.
        let mut refreshed_once = false;
        let mut native_fallback_once = false;
        loop {
            let previous_response_id = self
                .response_ids
                .lock()
                .await
                .get(&context.context_id)
                .cloned();
            let request_input = if previous_response_id.is_some() {
                let start = self
                    .input_lengths
                    .lock()
                    .await
                    .get(&context.context_id)
                    .copied()
                    .unwrap_or(0);
                input
                    .iter()
                    .skip(start)
                    .filter(|item| {
                        matches!(
                            item,
                            InputItem::Message { role: "user", .. }
                                | InputItem::FunctionCallOutput { .. }
                        )
                    })
                    .cloned()
                    .collect()
            } else {
                input.clone()
            };
            let body = Request {
                model: &self.model,
                instructions: system,
                input: request_input,
                tools: wire_tools.clone(),
                reasoning: Reasoning { effort: "medium" },
                stream: true,
                store: false,
                prompt_cache_key: &context.context_id,
                previous_response_id,
            };
            let (access_token, account_id) = self.current_creds().await?;
            let send_result = self
                .client
                .post(&self.responses_url)
                .bearer_auth(&access_token)
                .header("chatgpt-account-id", &account_id)
                .header("OpenAI-Beta", OPENAI_BETA)
                .header("originator", ORIGINATOR)
                .header("session_id", &context.context_id)
                .header("accept", "text/event-stream")
                .header("content-type", "application/json")
                .json(&body)
                .send()
                .await;

            let resp = match send_result {
                Ok(r) => r,
                Err(e) => return Err(classify_send_error(&e)),
            };
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && !refreshed_once {
                warn!("chatgpt 401; forcing token refresh and retrying");
                {
                    let mut guard = self.auth.lock().await;
                    // Force-expire so refresh_if_needed actually fires.
                    guard.expires_at = String::new();
                }
                refreshed_once = true;
                continue;
            }
            if !status.is_success() {
                let headers = resp.headers().clone();
                let body = resp.text().await.unwrap_or_default();
                if !native_fallback_once
                    && status.is_client_error()
                    && body.contains("previous_response_id")
                {
                    self.response_ids.lock().await.remove(&context.context_id);
                    self.input_lengths.lock().await.remove(&context.context_id);
                    native_fallback_once = true;
                    continue;
                }
                return Err(classify_http_status(status, &headers, &body));
            }

            return consume_stream(
                resp,
                events,
                context.context_id.clone(),
                self.response_ids.clone(),
                self.input_lengths.clone(),
                input.len(),
            )
            .await;
        }
    }
}

async fn consume_stream(
    resp: reqwest::Response,
    events: mpsc::Sender<ProviderEvent>,
    context_id: String,
    response_ids: Arc<Mutex<HashMap<String, String>>>,
    input_lengths: Arc<Mutex<HashMap<String, usize>>>,
    input_length: usize,
) -> Result<(), ProviderError> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut tools: HashMap<String, PartialTool> = HashMap::new();
    let mut tool_order: Vec<String> = Vec::new();
    let mut emitted_items: HashSet<String> = HashSet::new();
    let mut input_tokens: Option<u32> = None;
    let mut output_tokens: Option<u32> = None;
    let mut stop_reason: Option<String> = None;
    let mut done_sent = false;
    let mut pending_response_id: Option<String> = None;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            if e.is_timeout() {
                ProviderError::Transient(format!("stream timeout: {e}"))
            } else {
                ProviderError::Transient(format!("stream chunk: {e}"))
            }
        })?;
        if events.is_closed() {
            debug!("event channel closed; cancelling");
            return Err(ProviderError::Cancelled);
        }
        buf.extend_from_slice(&chunk);

        while let Some(idx) = find_sse_terminator(&buf) {
            let raw = buf.drain(..idx).collect::<Vec<u8>>();
            let term_len = sse_term_len(&buf);
            buf.drain(..term_len);
            let block = match std::str::from_utf8(&raw) {
                Ok(s) => s,
                Err(e) => {
                    warn!(error = %e, "non-utf8 SSE block");
                    continue;
                }
            };
            let Some(data) = sse_data(block) else {
                continue;
            };
            if data.trim().is_empty() {
                continue;
            }
            handle_sse_data_with_state(
                &data,
                &events,
                &mut pending_response_id,
                &mut tools,
                &mut tool_order,
                &mut emitted_items,
                &mut input_tokens,
                &mut output_tokens,
                &mut stop_reason,
                &mut done_sent,
            )
            .await?;
        }
    }

    if !done_sent && !events.is_closed() {
        let _ = events
            .send(ProviderEvent::Done {
                stop_reason: stop_reason.unwrap_or_else(|| "end_of_stream".into()),
                input_tokens,
                output_tokens,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            })
            .await;
    }
    if let Some(response_id) = pending_response_id {
        response_ids
            .lock()
            .await
            .insert(context_id.clone(), response_id);
        input_lengths.lock().await.insert(context_id, input_length);
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
struct PartialTool {
    call_id: String,
    name: String,
    args_buf: String,
}

#[allow(clippy::too_many_arguments)]
async fn handle_sse_data_with_state(
    data: &str,
    events: &mpsc::Sender<ProviderEvent>,
    pending_response_id: &mut Option<String>,
    tools: &mut HashMap<String, PartialTool>,
    tool_order: &mut Vec<String>,
    emitted_items: &mut HashSet<String>,
    input_tokens: &mut Option<u32>,
    output_tokens: &mut Option<u32>,
    stop_reason: &mut Option<String>,
    done_sent: &mut bool,
) -> Result<(), ProviderError> {
    let value: serde_json::Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "bad SSE json");
            return Ok(());
        }
    };
    let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "response.output_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(|d| d.as_str()) {
                if !delta.is_empty() {
                    let _ = events
                        .send(ProviderEvent::TextDelta {
                            delta: delta.to_string(),
                        })
                        .await;
                }
            }
        }
        "response.output_item.added" => {
            let Some(item) = value.get("item") else {
                return Ok(());
            };
            let item_ty = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if item_ty != "function_call" {
                return Ok(());
            }
            let item_id = item
                .get("id")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            if item_id.is_empty() {
                return Err(ProviderError::Transient(
                    "chatgpt stream: function_call missing item id".into(),
                ));
            }
            let call_id = item
                .get("call_id")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let name = item
                .get("name")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let initial_args = item
                .get("arguments")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            tool_order.push(item_id.clone());
            tools.insert(
                item_id,
                PartialTool {
                    call_id,
                    name,
                    args_buf: initial_args,
                },
            );
        }
        "response.function_call_arguments.delta" => {
            let item_id = value.get("item_id").and_then(|s| s.as_str()).unwrap_or("");
            if let Some(delta) = value.get("delta").and_then(|d| d.as_str()) {
                if let Some(t) = tools.get_mut(item_id) {
                    t.args_buf.push_str(delta);
                }
            }
        }
        "response.output_item.done" => {
            let Some(item) = value.get("item") else {
                return Ok(());
            };
            let item_ty = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if item_ty != "function_call" {
                return Ok(());
            }
            let item_id = item
                .get("id")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            if item_id.is_empty() {
                return Err(ProviderError::Transient(
                    "chatgpt stream: function_call missing item id".into(),
                ));
            }
            if !emitted_items.insert(item_id.clone()) {
                return Ok(());
            }
            // Prefer the final `arguments` from the done event if present
            // (some streams omit per-token deltas for very short args).
            let final_args = item.get("arguments").and_then(|s| s.as_str());
            if let Some(t) = tools.get_mut(&item_id) {
                if let Some(args) = final_args {
                    if !args.is_empty() {
                        t.args_buf = args.to_string();
                    }
                }
                // Also refresh call_id / name from the done event (more
                // authoritative than the added event).
                if let Some(cid) = item.get("call_id").and_then(|s| s.as_str()) {
                    if !cid.is_empty() {
                        t.call_id = cid.to_string();
                    }
                }
                if let Some(n) = item.get("name").and_then(|s| s.as_str()) {
                    if !n.is_empty() {
                        t.name = n.to_string();
                    }
                }
                let tool = t.clone();
                if tool.call_id.is_empty() || tool.name.is_empty() {
                    warn!(
                        tool = %tool.name,
                        call_id = %tool.call_id,
                        "function_call missing call_id or name; retrying stream"
                    );
                    return Err(ProviderError::Transient(
                        "chatgpt stream: function_call missing call_id or name".into(),
                    ));
                }
                let input: serde_json::Value = if tool.args_buf.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    match serde_json::from_str(&tool.args_buf) {
                        Ok(v) => v,
                        Err(e) => {
                            // Truncated SSE stream — accumulated arguments
                            // are not valid JSON. Surface as Transient so
                            // the retry layer re-streams instead of
                            // silently dispatching `{}`.
                            warn!(
                                error = %e,
                                tool = %tool.name,
                                "tool arguments JSON parse failed; retrying stream"
                            );
                            return Err(ProviderError::Transient(format!(
                                "chatgpt stream: function_call arguments parse failed: {e}"
                            )));
                        }
                    }
                };
                let _ = events
                    .send(ProviderEvent::ToolUse {
                        id: tool.call_id,
                        name: tool.name,
                        input,
                    })
                    .await;
            }
        }
        "response.completed" | "response.incomplete" => {
            // response.completed carries usage + final status.
            if let Some(resp) = value.get("response") {
                if ty == "response.completed" {
                    if let Some(response_id) = resp.get("id").and_then(|id| id.as_str()) {
                        *pending_response_id = Some(response_id.to_string());
                    }
                }
                if let Some(usage) = resp.get("usage") {
                    *input_tokens = usage
                        .get("input_tokens")
                        .and_then(|t| t.as_u64())
                        .map(|t| t as u32);
                    *output_tokens = usage
                        .get("output_tokens")
                        .and_then(|t| t.as_u64())
                        .map(|t| t as u32);
                }
                let status = resp
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("completed");
                *stop_reason = Some(status.to_string());
            }
            let _ = events
                .send(ProviderEvent::Done {
                    stop_reason: stop_reason.clone().unwrap_or_else(|| "completed".into()),
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                })
                .await;
            *done_sent = true;
        }
        "response.failed" | "error" => {
            let err = value.get("error");
            let msg = err
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("response.failed");
            warn!(error = %msg, "chatgpt response failed");
            // The backend delivers usage-limit errors inside the SSE
            // stream after a 200 — same envelope as a 429 body. Surface
            // those as RateLimited so the retry layer can honor (or
            // refuse) the advertised reset instead of blind backoff.
            if let Some(info) = err.and_then(|e| {
                super::http::rate_limit_from_error_value(e, crate::agent::provider::unix_now())
            }) {
                let is_limit = matches!(
                    info.kind.as_deref(),
                    Some("usage_limit_reached" | "rate_limit_exceeded" | "insufficient_quota")
                ) || info.resets_at.is_some();
                if is_limit {
                    return Err(ProviderError::RateLimited(info));
                }
            }
            // Surface as an error so the retry layer fires and, past its
            // attempts, the run loop journals a visible provider error.
            // Returning Ok here would make a failed response look like a
            // completed turn and the agent would silently stop mid-task.
            return Err(ProviderError::Transient(format!(
                "chatgpt response failed: {msg}"
            )));
        }
        _ => {
            // Other events (response.created, response.in_progress,
            // response.output_item.added for non-function items, reasoning
            // summaries, etc.) are not surfaced today. Future work can
            // add reasoning rendering by handling
            // `response.reasoning_summary.text.delta`.
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
async fn handle_sse_data(
    data: &str,
    events: &mpsc::Sender<ProviderEvent>,
    tools: &mut HashMap<String, PartialTool>,
    tool_order: &mut Vec<String>,
    input_tokens: &mut Option<u32>,
    output_tokens: &mut Option<u32>,
    stop_reason: &mut Option<String>,
    done_sent: &mut bool,
) -> Result<(), ProviderError> {
    let mut pending_response_id = None;
    let mut emitted_items = HashSet::new();
    handle_sse_data_with_state(
        data,
        events,
        &mut pending_response_id,
        tools,
        tool_order,
        &mut emitted_items,
        input_tokens,
        output_tokens,
        stop_reason,
        done_sent,
    )
    .await
}

fn build_input_items(messages: Vec<Message>) -> Vec<InputItem> {
    let mut out = Vec::with_capacity(messages.len());
    for m in messages {
        match m.role {
            Role::User => translate_user(m.content, &mut out),
            Role::Assistant => translate_assistant(m.content, &mut out),
        }
    }
    out
}

fn translate_user(blocks: Vec<MessageBlock>, out: &mut Vec<InputItem>) {
    // Coalesce contiguous text blocks into a single message item; emit
    // tool results as their own function_call_output items in journal
    // order.
    let mut text_buf = String::new();
    for block in blocks {
        match block {
            MessageBlock::Text { text } => {
                if !text_buf.is_empty() {
                    text_buf.push('\n');
                }
                text_buf.push_str(&text);
            }
            MessageBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                if !text_buf.is_empty() {
                    out.push(InputItem::Message {
                        role: "user",
                        content: vec![ContentPart::InputText {
                            text: std::mem::take(&mut text_buf),
                        }],
                    });
                }
                out.push(InputItem::FunctionCallOutput {
                    call_id: tool_use_id,
                    output: content,
                });
            }
            MessageBlock::ToolUse { .. } => {}
        }
    }
    if !text_buf.is_empty() {
        out.push(InputItem::Message {
            role: "user",
            content: vec![ContentPart::InputText { text: text_buf }],
        });
    }
}

fn translate_assistant(blocks: Vec<MessageBlock>, out: &mut Vec<InputItem>) {
    let mut text_buf = String::new();
    let mut pending: Vec<(String, String, String)> = Vec::new(); // (call_id, name, args)
    for block in blocks {
        match block {
            MessageBlock::Text { text } => {
                if !text_buf.is_empty() {
                    text_buf.push('\n');
                }
                text_buf.push_str(&text);
            }
            MessageBlock::ToolUse { id, name, input } => {
                pending.push((id, name, input.to_string()));
            }
            MessageBlock::ToolResult { .. } => {}
        }
    }
    if !text_buf.is_empty() {
        out.push(InputItem::Message {
            role: "assistant",
            content: vec![ContentPart::OutputText { text: text_buf }],
        });
    }
    for (call_id, name, arguments) in pending {
        out.push(InputItem::FunctionCall {
            call_id,
            name,
            arguments,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_to_json(items: &[InputItem]) -> serde_json::Value {
        serde_json::to_value(items).unwrap()
    }

    #[test]
    fn user_text_becomes_message_with_input_text() {
        let items = build_input_items(vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }]);
        let j = input_to_json(&items);
        assert_eq!(j[0]["type"], "message");
        assert_eq!(j[0]["role"], "user");
        assert_eq!(j[0]["content"][0]["type"], "input_text");
        assert_eq!(j[0]["content"][0]["text"], "hi");
    }

    #[test]
    fn user_tool_result_becomes_function_call_output() {
        let items = build_input_items(vec![Message {
            role: Role::User,
            content: vec![MessageBlock::ToolResult {
                tool_use_id: "call_42".into(),
                content: "<glob/>".into(),
                is_error: false,
            }],
        }]);
        let j = input_to_json(&items);
        assert_eq!(j[0]["type"], "function_call_output");
        assert_eq!(j[0]["call_id"], "call_42");
        assert_eq!(j[0]["output"], "<glob/>");
    }

    #[test]
    fn assistant_tool_use_becomes_function_call_with_string_arguments() {
        let items = build_input_items(vec![Message {
            role: Role::Assistant,
            content: vec![MessageBlock::ToolUse {
                id: "call_x".into(),
                name: "plan".into(),
                input: serde_json::json!({"action": "list"}),
            }],
        }]);
        let j = input_to_json(&items);
        assert_eq!(j[0]["type"], "function_call");
        assert_eq!(j[0]["call_id"], "call_x");
        assert_eq!(j[0]["name"], "plan");
        assert_eq!(j[0]["arguments"], r#"{"action":"list"}"#);
    }

    #[tokio::test]
    async fn streaming_function_call_accumulates_args_across_deltas() {
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools: HashMap<String, PartialTool> = HashMap::new();
        let mut tool_order: Vec<String> = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        let mut done = false;

        handle_sse_data(
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"plan","arguments":""}}"#,
            &tx, &mut tools, &mut tool_order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"action\":"}"#,
            &tx, &mut tools, &mut tool_order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"list\"}"}"#,
            &tx, &mut tools, &mut tool_order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"plan"}}"#,
            &tx, &mut tools, &mut tool_order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();

        let ev = rx.try_recv().expect("expected ToolUse event");
        match ev {
            ProviderEvent::ToolUse { id, name, input } => {
                assert_eq!(id, "call_x");
                assert_eq!(name, "plan");
                assert_eq!(input, serde_json::json!({"action": "list"}));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn response_failed_surfaces_as_provider_error() {
        // Regression: response.failed used to be swallowed (Ok with
        // stop_reason="failed"), so a failed response looked like a
        // completed turn and the retry layer never fired.
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = HashMap::new();
        let mut order = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        let mut done = false;
        let err = handle_sse_data(
            r#"{"type":"response.failed","error":{"message":"rate limited"}}"#,
            &tx,
            &mut tools,
            &mut order,
            &mut it,
            &mut ot,
            &mut sr,
            &mut done,
        )
        .await
        .expect_err("response.failed must surface as an error");
        match err {
            ProviderError::Transient(msg) => assert!(msg.contains("rate limited"), "{msg}"),
            other => panic!("expected Transient, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn response_failed_with_usage_limit_surfaces_rate_limited() {
        // The codex backend can deliver the usage-limit error inside the
        // SSE stream after a 200; it must carry the reset timing so the
        // retry loop fails fast instead of backing off blindly.
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = HashMap::new();
        let mut order = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        let mut done = false;
        let err = handle_sse_data(
            r#"{"type":"response.failed","error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":2548164}}"#,
            &tx,
            &mut tools,
            &mut order,
            &mut it,
            &mut ot,
            &mut sr,
            &mut done,
        )
        .await
        .expect_err("usage limit must surface as an error");
        match err {
            ProviderError::RateLimited(info) => {
                assert_eq!(info.kind.as_deref(), Some("usage_limit_reached"));
                assert!(info.resets_at.is_some());
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn text_delta_emits_text_event() {
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = HashMap::new();
        let mut order = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        let mut done = false;
        handle_sse_data(
            r#"{"type":"response.output_text.delta","delta":"Hello"}"#,
            &tx,
            &mut tools,
            &mut order,
            &mut it,
            &mut ot,
            &mut sr,
            &mut done,
        )
        .await
        .unwrap();
        match rx.try_recv().unwrap() {
            ProviderEvent::TextDelta { delta } => assert_eq!(delta, "Hello"),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn response_completed_emits_done_with_usage() {
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = HashMap::new();
        let mut order = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        let mut done = false;
        handle_sse_data(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":10,"output_tokens":20}}}"#,
            &tx, &mut tools, &mut order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();
        assert!(done);
        match rx.try_recv().unwrap() {
            ProviderEvent::Done {
                stop_reason,
                input_tokens,
                output_tokens,
                ..
            } => {
                assert_eq!(stop_reason, "completed");
                assert_eq!(input_tokens, Some(10));
                assert_eq!(output_tokens, Some(20));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn truncated_function_call_arguments_propagate_transient() {
        // Stream cuts off after the open `{` of the arguments — the
        // `output_item.done` event must surface a Transient error
        // instead of silently dispatching the tool with `{}`.
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools: HashMap<String, PartialTool> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        let mut done = false;
        handle_sse_data(
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"plan","arguments":""}}"#,
            &tx, &mut tools, &mut order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"acti"}"#,
            &tx, &mut tools, &mut order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.unwrap();
        let err = handle_sse_data(
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"plan"}}"#,
            &tx, &mut tools, &mut order, &mut it, &mut ot, &mut sr, &mut done,
        ).await.expect_err("truncated args must error");
        assert!(matches!(err, ProviderError::Transient(_)));
    }
}
