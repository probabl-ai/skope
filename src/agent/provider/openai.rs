//! OpenAI Chat Completions API client.
//!
//! Calls `POST {base_url}/chat/completions` with `stream=true` and
//! translates the SSE stream into `ProviderEvent`s. Authenticated with a
//! Bearer API key; for users on a pay-per-token OpenAI account.

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::http::{
    classify_http_status, classify_send_error, classify_stream_error_value,
    classify_validate_status,
};
use super::sse::{find_sse_terminator, sse_data, sse_term_len};
use super::{
    Message, MessageBlock, Provider, ProviderCallContext, ProviderError, ProviderEvent, Role,
    ToolSpec,
};

const DEFAULT_MAX_TOKENS: u32 = 8192;
const VALIDATE_TIMEOUT_SECS: u64 = 10;

pub struct OpenAiProvider {
    client: Client,
    api_key: String,
    model: String,
    chat_url: String,
    max_tokens: u32,
}

impl OpenAiProvider {
    pub fn new(api_key: String, model: String, base_url: String) -> Result<Self> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .context("build reqwest client")?;
        let base = base_url.trim_end_matches('/').to_string();
        Ok(Self {
            client,
            api_key,
            model,
            chat_url: format!("{base}/chat/completions"),
            max_tokens: DEFAULT_MAX_TOKENS,
        })
    }
}

#[derive(Debug, Serialize)]
struct Request<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    user: &'a str,
    /// `max_tokens` is deprecated on Chat Completions and rejected by
    /// o-series / newer models; `max_completion_tokens` works on all.
    max_completion_tokens: u32,
    stream: bool,
    stream_options: StreamOptions,
    messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
}

#[derive(Debug, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
struct WireMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireToolCall>,
}

#[derive(Debug, Serialize)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type")]
    ty: &'static str,
    function: WireFunction,
}

#[derive(Debug, Serialize)]
struct WireFunction {
    name: String,
    /// OpenAI takes the function arguments as a JSON-encoded string, not
    /// a JSON value. The wire shape is deliberate.
    arguments: String,
}

#[derive(Debug, Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    function: WireToolFn<'a>,
}

#[derive(Debug, Serialize)]
struct WireToolFn<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn model(&self) -> &str {
        &self.model
    }

    async fn validate(&self) -> Result<(), ProviderError> {
        let body = serde_json::json!({
            "model": self.model,
            "max_completion_tokens": 1,
            "stream": false,
            "user": format!("skope-validation-{}", ulid::Ulid::new()),
            "messages": [{ "role": "user", "content": "ping" }],
        });

        let resp = match tokio::time::timeout(
            std::time::Duration::from_secs(VALIDATE_TIMEOUT_SECS),
            self.client
                .post(&self.chat_url)
                .bearer_auth(&self.api_key)
                .header("content-type", "application/json")
                .json(&body)
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(classify_send_error(&e)),
            Err(_) => {
                return Err(ProviderError::Transient(format!(
                    "validate timed out after {VALIDATE_TIMEOUT_SECS}s",
                )));
            }
        };

        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let headers = resp.headers().clone();
        let body_text = resp.text().await.unwrap_or_default();
        Err(classify_validate_status(status, &headers, &body_text))
    }

    async fn stream(
        &self,
        context: &ProviderCallContext,
        system: &str,
        messages: Vec<Message>,
        tools: Vec<ToolSpec>,
        events: mpsc::Sender<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        let wire_messages = build_wire_messages(system, messages);
        let wire_tools: Vec<WireTool> = tools
            .iter()
            .map(|t| WireTool {
                ty: "function",
                function: WireToolFn {
                    name: &t.name,
                    description: &t.description,
                    parameters: &t.input_schema,
                },
            })
            .collect();
        let body = Request {
            model: &self.model,
            user: &context.run_id,
            max_completion_tokens: self.max_tokens,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            messages: wire_messages,
            tools: wire_tools,
        };

        let resp = self
            .client
            .post(&self.chat_url)
            .bearer_auth(&self.api_key)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .json(&body)
            .send()
            .await
            .map_err(|e| classify_send_error(&e))?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let body = resp.text().await.unwrap_or_default();
            return Err(classify_http_status(status, &headers, &body));
        }

        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        let mut tools: Vec<PartialTool> = Vec::new();
        let mut input_tokens: Option<u32> = None;
        let mut output_tokens: Option<u32> = None;
        let mut stop_reason: Option<String> = None;
        let mut done_sent = false;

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
                let trimmed = data.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "[DONE]" {
                    // Some servers send [DONE] before usage; some after.
                    // Either way it's the terminal marker — flush tools
                    // (in case finish_reason wasn't sent) and emit Done.
                    flush_tools(&mut tools, &events).await?;
                    if !done_sent {
                        let _ = events
                            .send(ProviderEvent::Done {
                                stop_reason: stop_reason.clone().unwrap_or_else(|| "stop".into()),
                                input_tokens,
                                output_tokens,
                                cache_creation_input_tokens: None,
                                cache_read_input_tokens: None,
                            })
                            .await;
                        done_sent = true;
                    }
                    continue;
                }
                handle_sse_data(
                    trimmed,
                    &events,
                    &mut tools,
                    &mut input_tokens,
                    &mut output_tokens,
                    &mut stop_reason,
                )
                .await?;
            }
        }

        if !done_sent && !events.is_closed() {
            flush_tools(&mut tools, &events).await?;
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
        Ok(())
    }
}

/// A tool call assembled across multiple SSE deltas. OpenAI streams
/// `function.arguments` as a JSON string in pieces; we concatenate per
/// `index` and parse on flush.
#[derive(Debug, Default, Clone)]
struct PartialTool {
    id: String,
    name: String,
    args_buf: String,
}

async fn flush_tools(
    tools: &mut Vec<PartialTool>,
    events: &mpsc::Sender<ProviderEvent>,
) -> Result<(), ProviderError> {
    for t in tools.drain(..) {
        // A tool_call delta sequence that never delivered `id` or `name`
        // is unusable downstream: the dispatcher needs both. Treat as a
        // truncated stream and let the retry layer take another swing.
        if t.id.is_empty() || t.name.is_empty() {
            warn!(
                tool = %t.name,
                id = %t.id,
                "tool_call delta missing id or name; retrying stream"
            );
            return Err(ProviderError::Transient(
                "openai stream: tool_call missing id or name".into(),
            ));
        }
        // Empty args buffer is valid (zero-arg tool); parse to {}.
        let input: serde_json::Value = if t.args_buf.trim().is_empty() {
            serde_json::json!({})
        } else {
            match serde_json::from_str(&t.args_buf) {
                Ok(v) => v,
                Err(e) => {
                    // The accumulated argument JSON is malformed —
                    // almost always a truncated SSE stream. Surface as
                    // Transient so `stream_with_retry` re-issues the
                    // call instead of dispatching the tool with `{}`
                    // (which would misattribute the failure to the
                    // model's tool-input).
                    warn!(
                        error = %e,
                        tool = %t.name,
                        "tool arguments JSON parse failed; retrying stream"
                    );
                    return Err(ProviderError::Transient(format!(
                        "openai stream: tool_call arguments parse failed: {e}"
                    )));
                }
            }
        };
        let _ = events
            .send(ProviderEvent::ToolUse {
                id: t.id,
                name: t.name,
                input,
            })
            .await;
    }
    Ok(())
}

async fn handle_sse_data(
    data: &str,
    events: &mpsc::Sender<ProviderEvent>,
    tools: &mut Vec<PartialTool>,
    input_tokens: &mut Option<u32>,
    output_tokens: &mut Option<u32>,
    stop_reason: &mut Option<String>,
) -> Result<(), ProviderError> {
    let value: serde_json::Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "bad SSE json");
            return Ok(());
        }
    };
    if let Some(error) = value.get("error") {
        return Err(match classify_stream_error_value(error) {
            ProviderError::Transient(message) => {
                ProviderError::Transient(format!("openai stream: {message}"))
            }
            ProviderError::Permanent(message) => {
                ProviderError::Permanent(format!("openai stream: {message}"))
            }
            other => other,
        });
    }
    // Usage chunks may have an empty choices array.
    if let Some(usage) = value.get("usage") {
        *input_tokens = usage
            .get("prompt_tokens")
            .and_then(|t| t.as_u64())
            .map(|t| t as u32);
        *output_tokens = usage
            .get("completion_tokens")
            .and_then(|t| t.as_u64())
            .map(|t| t as u32);
    }
    let Some(choice) = value.get("choices").and_then(|c| c.get(0)) else {
        return Ok(());
    };
    if let Some(reason) = choice.get("finish_reason").and_then(|r| r.as_str()) {
        *stop_reason = Some(reason.to_string());
        // finish_reason ends the assistant message; flush any accumulated
        // tool calls so the agent loop sees them before we send Done.
        flush_tools(tools, events).await?;
    }
    let Some(delta) = choice.get("delta") else {
        return Ok(());
    };
    if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
        if !text.is_empty() {
            let _ = events
                .send(ProviderEvent::TextDelta {
                    delta: text.to_string(),
                })
                .await;
        }
    }
    if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
        for call in calls {
            let idx = call
                .get("index")
                .and_then(|i| i.as_u64())
                .map(|i| i as usize)
                .unwrap_or(0);
            while tools.len() <= idx {
                tools.push(PartialTool::default());
            }
            let entry = &mut tools[idx];
            if let Some(id) = call.get("id").and_then(|s| s.as_str()) {
                if !id.is_empty() {
                    entry.id = id.to_string();
                }
            }
            if let Some(func) = call.get("function") {
                if let Some(name) = func.get("name").and_then(|s| s.as_str()) {
                    if !name.is_empty() {
                        entry.name = name.to_string();
                    }
                }
                if let Some(args) = func.get("arguments").and_then(|s| s.as_str()) {
                    entry.args_buf.push_str(args);
                }
            }
        }
    }
    Ok(())
}

fn build_wire_messages(system: &str, messages: Vec<Message>) -> Vec<WireMessage> {
    let mut out = Vec::with_capacity(messages.len() + 1);
    if !system.is_empty() {
        out.push(WireMessage {
            role: "system",
            content: Some(system.to_string()),
            tool_call_id: None,
            tool_calls: Vec::new(),
        });
    }
    for m in messages {
        match m.role {
            Role::User => translate_user(m.content, &mut out),
            Role::Assistant => translate_assistant(m.content, &mut out),
        }
    }
    out
}

fn translate_user(blocks: Vec<MessageBlock>, out: &mut Vec<WireMessage>) {
    // OpenAI's Chat Completions schema mixes user-text and tool-result on
    // different role values: text rides on `role: "user"`, each
    // tool-result emits its own `role: "tool"` message. The API requires
    // every `role:"tool"` message to directly follow the assistant
    // message carrying the matching tool_calls, so tool results are
    // emitted first (in order) and any user text after them — flushing
    // text first would wedge a user message between the assistant turn
    // and its tool results and get rejected with a 400.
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
                out.push(WireMessage {
                    role: "tool",
                    content: Some(content),
                    tool_call_id: Some(tool_use_id),
                    tool_calls: Vec::new(),
                });
            }
            MessageBlock::ToolUse { .. } => {
                // Invariant: tool_use blocks only appear on assistant
                // messages. Skipping is the safe response if the journal
                // is ever inconsistent.
            }
        }
    }
    if !text_buf.is_empty() {
        out.push(WireMessage {
            role: "user",
            content: Some(text_buf),
            tool_call_id: None,
            tool_calls: Vec::new(),
        });
    }
}

fn translate_assistant(blocks: Vec<MessageBlock>, out: &mut Vec<WireMessage>) {
    // An assistant turn collapses to a single OpenAI message: optional
    // content text plus an array of tool_calls (each being a complete
    // tool invocation from a prior turn).
    let mut text_buf = String::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block {
            MessageBlock::Text { text } => {
                if !text_buf.is_empty() {
                    text_buf.push('\n');
                }
                text_buf.push_str(&text);
            }
            MessageBlock::ToolUse { id, name, input } => {
                tool_calls.push(WireToolCall {
                    id,
                    ty: "function",
                    function: WireFunction {
                        name,
                        arguments: input.to_string(),
                    },
                });
            }
            MessageBlock::ToolResult { .. } => {
                // Invariant: tool_result blocks only appear on user
                // messages.
            }
        }
    }
    out.push(WireMessage {
        role: "assistant",
        content: if text_buf.is_empty() {
            None
        } else {
            Some(text_buf)
        },
        tool_call_id: None,
        tool_calls,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_text_translates_to_single_user_message() {
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::Text { text: "hi".into() }],
        }];
        let wire = build_wire_messages("sys", msgs);
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0].role, "system");
        assert_eq!(wire[1].role, "user");
        assert_eq!(wire[1].content.as_deref(), Some("hi"));
    }

    #[test]
    fn request_includes_conversation_id() {
        let request = Request {
            model: "skore-agent",
            user: "skope-run-123",
            max_completion_tokens: 1,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            messages: Vec::new(),
            tools: Vec::new(),
        };
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["user"], "skope-run-123");
    }

    #[test]
    fn user_tool_result_translates_to_tool_message_with_call_id() {
        let msgs = vec![Message {
            role: Role::User,
            content: vec![MessageBlock::ToolResult {
                tool_use_id: "call_123".into(),
                content: "<glob/>".into(),
                is_error: false,
            }],
        }];
        let wire = build_wire_messages("", msgs);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0].role, "tool");
        assert_eq!(wire[0].tool_call_id.as_deref(), Some("call_123"));
        assert_eq!(wire[0].content.as_deref(), Some("<glob/>"));
    }

    #[test]
    fn assistant_text_plus_tool_use_collapses_to_one_message() {
        let msgs = vec![Message {
            role: Role::Assistant,
            content: vec![
                MessageBlock::Text { text: "ok".into() },
                MessageBlock::ToolUse {
                    id: "call_abc".into(),
                    name: "plan".into(),
                    input: serde_json::json!({"action": "list"}),
                },
            ],
        }];
        let wire = build_wire_messages("", msgs);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0].role, "assistant");
        assert_eq!(wire[0].content.as_deref(), Some("ok"));
        assert_eq!(wire[0].tool_calls.len(), 1);
        assert_eq!(wire[0].tool_calls[0].id, "call_abc");
        assert_eq!(wire[0].tool_calls[0].function.name, "plan");
        assert_eq!(
            wire[0].tool_calls[0].function.arguments,
            r#"{"action":"list"}"#
        );
    }

    #[test]
    fn user_tool_result_is_emitted_before_user_text() {
        // role:"tool" messages must directly follow the assistant message
        // carrying the matching tool_calls; user text in the same journal
        // turn (e.g. a doom-loop corrective injection) goes after.
        let msgs = vec![Message {
            role: Role::User,
            content: vec![
                MessageBlock::Text {
                    text: "do it".into(),
                },
                MessageBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "<ok/>".into(),
                    is_error: false,
                },
            ],
        }];
        let wire = build_wire_messages("", msgs);
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0].role, "tool");
        assert_eq!(wire[1].role, "user");
        assert_eq!(wire[1].content.as_deref(), Some("do it"));
    }

    #[tokio::test]
    async fn streaming_tool_call_accumulates_across_deltas() {
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools: Vec<PartialTool> = Vec::new();
        let mut input_tokens = None;
        let mut output_tokens = None;
        let mut stop_reason = None;

        // First delta: id + name appear, arguments begin.
        handle_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"plan","arguments":"{\""}}]}}]}"#,
            &tx, &mut tools, &mut input_tokens, &mut output_tokens, &mut stop_reason,
        ).await.unwrap();
        // Second delta: only argument fragment.
        handle_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"action\":\"list\"}"}}]}}]}"#,
            &tx, &mut tools, &mut input_tokens, &mut output_tokens, &mut stop_reason,
        ).await.unwrap();
        // finish_reason flushes tools.
        handle_sse_data(
            r#"{"choices":[{"finish_reason":"tool_calls","delta":{}}]}"#,
            &tx,
            &mut tools,
            &mut input_tokens,
            &mut output_tokens,
            &mut stop_reason,
        )
        .await
        .unwrap();

        let ev = rx.try_recv().expect("expected one ToolUse event");
        match ev {
            ProviderEvent::ToolUse { id, name, input } => {
                assert_eq!(id, "call_x");
                assert_eq!(name, "plan");
                assert_eq!(input, serde_json::json!({"action": "list"}));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
        assert_eq!(stop_reason.as_deref(), Some("tool_calls"));
    }

    #[tokio::test]
    async fn streaming_text_delta_emits_event() {
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        handle_sse_data(
            r#"{"choices":[{"delta":{"content":"Hello"}}]}"#,
            &tx,
            &mut tools,
            &mut it,
            &mut ot,
            &mut sr,
        )
        .await
        .unwrap();
        match rx.try_recv().unwrap() {
            ProviderEvent::TextDelta { delta } => assert_eq!(delta, "Hello"),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn streaming_error_returns_provider_error() {
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = Vec::new();
        let mut input_tokens = None;
        let mut output_tokens = None;
        let mut stop_reason = None;
        let err = handle_sse_data(
            r#"{"error":{"message":"upstream model failed","code":"provider_error"}}"#,
            &tx,
            &mut tools,
            &mut input_tokens,
            &mut output_tokens,
            &mut stop_reason,
        )
        .await
        .expect_err("error envelope must fail the provider call");
        assert!(
            matches!(err, ProviderError::Permanent(message) if message.contains("upstream model failed"))
        );
    }

    #[tokio::test]
    async fn truncated_tool_arguments_propagate_transient_error() {
        // Stream cut off mid-arguments: id + name + a partial JSON object,
        // then finish_reason. The flush must surface a Transient error
        // rather than silently dispatching the tool with `{}`.
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools: Vec<PartialTool> = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        handle_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_y","type":"function","function":{"name":"plan","arguments":"{\"action\":\"li"}}]}}]}"#,
            &tx, &mut tools, &mut it, &mut ot, &mut sr,
        ).await.unwrap();
        let err = handle_sse_data(
            r#"{"choices":[{"finish_reason":"tool_calls","delta":{}}]}"#,
            &tx,
            &mut tools,
            &mut it,
            &mut ot,
            &mut sr,
        )
        .await
        .expect_err("flush of truncated args should error");
        assert!(matches!(err, ProviderError::Transient(_)));
    }

    #[tokio::test]
    async fn tool_call_missing_id_propagates_transient_error() {
        // Tool delta arrives with name but never an id; flush must
        // refuse rather than emit a ToolUse with an empty id.
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools: Vec<PartialTool> = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        handle_sse_data(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"type":"function","function":{"name":"plan","arguments":"{}"}}]}}]}"#,
            &tx, &mut tools, &mut it, &mut ot, &mut sr,
        ).await.unwrap();
        let err = handle_sse_data(
            r#"{"choices":[{"finish_reason":"tool_calls","delta":{}}]}"#,
            &tx,
            &mut tools,
            &mut it,
            &mut ot,
            &mut sr,
        )
        .await
        .expect_err("flush without id should error");
        assert!(matches!(err, ProviderError::Transient(_)));
    }

    #[tokio::test]
    async fn usage_chunk_populates_token_counts() {
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tools = Vec::new();
        let mut it = None;
        let mut ot = None;
        let mut sr = None;
        handle_sse_data(
            r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34}}"#,
            &tx,
            &mut tools,
            &mut it,
            &mut ot,
            &mut sr,
        )
        .await
        .unwrap();
        assert_eq!(it, Some(12));
        assert_eq!(ot, Some(34));
    }
}
