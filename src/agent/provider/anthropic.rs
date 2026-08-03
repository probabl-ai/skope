//! Anthropic Messages API client.
//!
//! Calls `POST /v1/messages` with `stream=true` and translates the SSE
//! stream into `ProviderEvent`s.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Serialize;
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, warn};

use super::http::{classify_http_status, classify_send_error, classify_validate_status};
use super::sse::{find_sse_terminator, sse_data, sse_term_len};
use super::{
    Message, MessageBlock, Provider, ProviderCallContext, ProviderError, ProviderEvent, Role,
    ToolSpec,
};

const API_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;
/// Tight ceiling on the startup credential/model probe. Distinct from
/// the streaming-call timeout so a flaky network on first run doesn't
/// hold the daemon up for five minutes.
const VALIDATE_TIMEOUT_SECS: u64 = 10;

pub struct AnthropicProvider {
    client: Client,
    api_key: String,
    model: String,
    /// Base URL of the Messages API; the `/v1/messages` path is appended
    /// when sending. Configurable so corporate proxies and gateways can
    /// intercept without code changes.
    api_url: String,
    max_tokens: u32,
    thinking_by_context: Arc<Mutex<HashMap<String, Vec<WireBlock>>>>,
}

impl AnthropicProvider {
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
            api_url: format!("{base}/v1/messages"),
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking_by_context: Arc::new(Mutex::new(HashMap::new())),
        })
    }
}

#[derive(Debug, Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    system: Vec<WireSystemBlock<'a>>,
    messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
}

/// `cache_control: {"type": "ephemeral"}` — the only kind Anthropic
/// accepts today. 5-minute TTL; in-run iterations are seconds apart,
/// so the default TTL covers the whole loop including soft resets.
#[derive(Debug, Clone, Copy, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl CacheControl {
    fn ephemeral() -> Self {
        Self { kind: "ephemeral" }
    }
}

/// One block of the `system` array. The system prompt is sent as a
/// single text block carrying a cache marker: render order is
/// tools → system → messages, so this one breakpoint caches the tool
/// definitions and the system prompt together.
#[derive(Debug, Serialize)]
struct WireSystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize)]
struct WireMessage {
    role: &'static str,
    content: Vec<WireBlock>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
enum WireBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "is_false")]
        is_error: bool,
        /// Conversation cache anchor; set by `apply_cache_markers` on
        /// the last ToolResult of the most recent user messages. Never
        /// set on Text/ToolUse — the volatile per-turn blocks (plan,
        /// skills) are Text blocks appended *after* the trailing
        /// ToolResults, so anchoring here keeps them out of the cached
        /// span.
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
}

fn is_false(b: &bool) -> bool {
    !b
}

#[derive(Debug, Serialize)]
struct WireTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a serde_json::Value,
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn model(&self) -> &str {
        &self.model
    }

    /// Validate the API key and model id with a `max_tokens: 1` probe.
    /// Anthropic charges for the input tokens (a handful) but the call
    /// returns in well under a second on a healthy connection.
    async fn validate(&self) -> Result<(), ProviderError> {
        let body = serde_json::json!({
            "model": self.model,
            "max_tokens": 1,
            "stream": false,
            "messages": [
                { "role": "user", "content": "ping" }
            ],
        });

        let resp = match tokio::time::timeout(
            std::time::Duration::from_secs(VALIDATE_TIMEOUT_SECS),
            self.client
                .post(&self.api_url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", API_VERSION)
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
        let mut wire_messages: Vec<WireMessage> =
            messages.into_iter().map(to_wire_message).collect();
        if let Some(blocks) = self
            .thinking_by_context
            .lock()
            .await
            .get(&context.context_id)
            .cloned()
        {
            restore_thinking_blocks(&mut wire_messages, blocks);
        }
        apply_cache_markers(&mut wire_messages);
        let wire_tools: Vec<WireTool> = tools
            .iter()
            .map(|t| WireTool {
                name: &t.name,
                description: &t.description,
                input_schema: &t.input_schema,
            })
            .collect();
        let body = Request {
            model: &self.model,
            max_tokens: self.max_tokens,
            stream: true,
            system: vec![WireSystemBlock {
                kind: "text",
                text: system,
                cache_control: Some(CacheControl::ephemeral()),
            }],
            messages: wire_messages,
            tools: wire_tools,
        };

        let resp = self
            .client
            .post(&self.api_url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json")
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
        let mut current_tool: Option<PartialTool> = None;
        let mut current_thinking: Option<PartialThinking> = None;
        let mut thinking_blocks = Vec::new();
        let mut usage = UsageAcc::default();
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
                // Drain the terminator (2 or 4 bytes).
                let term_len = sse_term_len(&buf);
                buf.drain(..term_len);
                let block = match std::str::from_utf8(&raw) {
                    Ok(s) => s,
                    Err(e) => {
                        warn!(error = %e, "non-utf8 SSE block");
                        continue;
                    }
                };
                if let Some(data) = sse_data(block) {
                    if data.trim().is_empty() {
                        continue;
                    }
                    handle_sse_data_with_thinking(
                        &data,
                        &events,
                        &mut current_tool,
                        &mut current_thinking,
                        &mut thinking_blocks,
                        &mut usage,
                        &mut done_sent,
                    )
                    .await?;
                }
            }
        }
        // Fallback for streams that never carried a stop_reason. Guarded
        // by `done_sent` so a normal turn doesn't emit a second Done —
        // the run loop accumulates token counts from every Done, so a
        // duplicate would double-count usage and clobber the real
        // stop_reason with "end_of_stream".
        if !done_sent && !events.is_closed() {
            let _ = events.send(usage.done("end_of_stream".into())).await;
        }
        if !thinking_blocks.is_empty() {
            self.thinking_by_context
                .lock()
                .await
                .insert(context.context_id.clone(), thinking_blocks);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct PartialTool {
    id: String,
    name: String,
    json_buf: String,
}

#[derive(Debug, Default)]
struct PartialThinking {
    content: String,
    signature: String,
    redacted: bool,
}

/// Usage counters accumulated across the SSE stream. `message_start`
/// carries the prompt-side counters (uncached input + cache write/read
/// split); `message_delta` carries the output count.
#[derive(Debug, Clone, Copy, Default)]
struct UsageAcc {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
}

impl UsageAcc {
    fn done(self, stop_reason: String) -> ProviderEvent {
        ProviderEvent::Done {
            stop_reason,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
        }
    }
}

fn usage_u32(usage: &serde_json::Value, field: &str) -> Option<u32> {
    usage.get(field).and_then(|t| t.as_u64()).map(|t| t as u32)
}

async fn handle_sse_data_with_thinking(
    data: &str,
    events: &mpsc::Sender<ProviderEvent>,
    current_tool: &mut Option<PartialTool>,
    current_thinking: &mut Option<PartialThinking>,
    thinking_blocks: &mut Vec<WireBlock>,
    usage_acc: &mut UsageAcc,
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
        "message_start" => {
            if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                usage_acc.input_tokens = usage_u32(usage, "input_tokens");
                usage_acc.cache_creation_input_tokens =
                    usage_u32(usage, "cache_creation_input_tokens");
                usage_acc.cache_read_input_tokens = usage_u32(usage, "cache_read_input_tokens");
            }
        }
        "content_block_start" => {
            let block = value.get("content_block");
            let kind = block
                .and_then(|b| b.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            if kind == "tool_use" {
                let id = block
                    .and_then(|b| b.get("id"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .and_then(|b| b.get("name"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                *current_tool = Some(PartialTool {
                    id,
                    name,
                    json_buf: String::new(),
                });
            } else if kind == "thinking" || kind == "redacted_thinking" {
                *current_thinking = Some(PartialThinking {
                    redacted: kind == "redacted_thinking",
                    ..PartialThinking::default()
                });
                if let Some(text) = block
                    .and_then(|b| b.get("thinking"))
                    .and_then(|t| t.as_str())
                {
                    if let Some(thinking) = current_thinking.as_mut() {
                        thinking.content.push_str(text);
                    }
                }
                if let Some(data) = block.and_then(|b| b.get("data")).and_then(|d| d.as_str()) {
                    if let Some(thinking) = current_thinking.as_mut() {
                        thinking.content.push_str(data);
                    }
                }
            }
        }
        "content_block_delta" => {
            let delta = value.get("delta");
            let kind = delta
                .and_then(|d| d.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            match kind {
                "text_delta" => {
                    if let Some(text) = delta.and_then(|d| d.get("text")).and_then(|t| t.as_str()) {
                        let _ = events
                            .send(ProviderEvent::TextDelta {
                                delta: text.to_string(),
                            })
                            .await;
                    }
                }
                "input_json_delta" => {
                    if let (Some(tool), Some(partial)) = (
                        current_tool.as_mut(),
                        delta
                            .and_then(|d| d.get("partial_json"))
                            .and_then(|t| t.as_str()),
                    ) {
                        tool.json_buf.push_str(partial);
                    }
                }
                "thinking_delta" => {
                    if let Some(thinking) = current_thinking.as_mut() {
                        if let Some(text) = delta
                            .and_then(|d| d.get("thinking"))
                            .and_then(|t| t.as_str())
                        {
                            thinking.content.push_str(text);
                        }
                        if let Some(signature) = delta
                            .and_then(|d| d.get("signature"))
                            .and_then(|s| s.as_str())
                        {
                            thinking.signature.push_str(signature);
                        }
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            if let Some(thinking) = current_thinking.take() {
                thinking_blocks.push(if thinking.redacted {
                    WireBlock::RedactedThinking {
                        data: thinking.content,
                    }
                } else {
                    WireBlock::Thinking {
                        thinking: thinking.content,
                        signature: thinking.signature,
                    }
                });
            }
            if let Some(tool) = current_tool.take() {
                // A tool_use block that never received id or name from
                // content_block_start is unusable downstream. Surface
                // as Transient and let the retry layer re-stream.
                if tool.id.is_empty() || tool.name.is_empty() {
                    warn!(
                        tool = %tool.name,
                        id = %tool.id,
                        "tool_use missing id or name; retrying stream"
                    );
                    return Err(ProviderError::Transient(
                        "anthropic stream: tool_use missing id or name".into(),
                    ));
                }
                let input = if tool.json_buf.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    match serde_json::from_str(&tool.json_buf) {
                        Ok(v) => v,
                        Err(e) => {
                            // Truncated SSE stream — `partial_json` deltas
                            // didn't complete a valid JSON value. Surface
                            // as Transient so the retry layer re-streams
                            // instead of silently dispatching `{}` (which
                            // would misattribute the error to the model).
                            warn!(
                                error = %e,
                                tool = %tool.name,
                                "tool input JSON parse failed; retrying stream"
                            );
                            return Err(ProviderError::Transient(format!(
                                "anthropic stream: tool input parse failed: {e}"
                            )));
                        }
                    }
                };
                let _ = events
                    .send(ProviderEvent::ToolUse {
                        id: tool.id,
                        name: tool.name,
                        input,
                    })
                    .await;
            }
        }
        "message_delta" => {
            if let Some(usage) = value.get("usage") {
                usage_acc.output_tokens = usage_u32(usage, "output_tokens");
            }
            if let Some(stop) = value
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(|s| s.as_str())
            {
                let _ = events.send(usage_acc.done(stop.to_string())).await;
                *done_sent = true;
            }
        }
        "message_stop" => {
            // Some streams omit message_delta's stop_reason. Make sure we
            // emit a terminal Done at least once.
            // Handled by stream-end fallback in the caller; ignore here.
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn handle_sse_data(
    data: &str,
    events: &mpsc::Sender<ProviderEvent>,
    current_tool: &mut Option<PartialTool>,
    usage_acc: &mut UsageAcc,
    done_sent: &mut bool,
) -> Result<(), ProviderError> {
    handle_sse_data_with_thinking(
        data,
        events,
        current_tool,
        &mut None,
        &mut Vec::new(),
        usage_acc,
        done_sent,
    )
    .await
}

fn to_wire_message(m: Message) -> WireMessage {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content = m
        .content
        .into_iter()
        .map(|b| match b {
            MessageBlock::Text { text } => WireBlock::Text { text },
            MessageBlock::ToolUse { id, name, input } => WireBlock::ToolUse { id, name, input },
            MessageBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => WireBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                cache_control: None,
            },
        })
        .collect();
    WireMessage { role, content }
}

/// Place sliding conversation cache anchors: a marker on the last
/// ToolResult block of each of the last two user messages that carry
/// ToolResults.
///
/// Why two: the newer anchor extends the cache to cover this request's
/// tail; the older anchor sits exactly where the *previous* request's
/// newest anchor was, so it is a guaranteed read point even when one
/// iteration appended more than the 20-content-block lookback window
/// (large parallel tool batches). Worst case a single batch is billed
/// uncached once.
///
/// First request of a session has no ToolResults — no anchors, the
/// system breakpoint alone applies. Together with the system marker
/// this uses 3 of Anthropic's 4 breakpoints per request.
fn apply_cache_markers(messages: &mut [WireMessage]) {
    let mut marked = 0usize;
    for msg in messages.iter_mut().rev() {
        if marked == 2 {
            break;
        }
        if msg.role != "user" {
            continue;
        }
        let last_tool_result = msg
            .content
            .iter_mut()
            .rev()
            .find(|b| matches!(b, WireBlock::ToolResult { .. }));
        if let Some(WireBlock::ToolResult { cache_control, .. }) = last_tool_result {
            *cache_control = Some(CacheControl::ephemeral());
            marked += 1;
        }
    }
}

fn restore_thinking_blocks(messages: &mut [WireMessage], blocks: Vec<WireBlock>) {
    if let Some(message) = messages
        .iter_mut()
        .rev()
        .find(|message| message.role == "assistant")
    {
        let mut content = blocks;
        content.append(&mut message.content);
        message.content = content;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn truncated_tool_input_propagates_transient() {
        // content_block_start opens a tool_use with id+name; one
        // input_json_delta arrives with a partial object; then
        // content_block_stop fires before the JSON completes. Without
        // the propagation fix, the agent would dispatch the tool with
        // `{}`; with the fix, the stream must surface Transient.
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tool: Option<PartialTool> = None;
        let mut usage = UsageAcc::default();
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_1","name":"plan"}}"#,
            &tx, &mut tool, &mut usage, &mut ds,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"action\":"}}"#,
            &tx, &mut tool, &mut usage, &mut ds,
        ).await.unwrap();
        let err = handle_sse_data(
            r#"{"type":"content_block_stop"}"#,
            &tx,
            &mut tool,
            &mut usage,
            &mut ds,
        )
        .await
        .expect_err("stop with truncated json must error");
        assert!(matches!(err, ProviderError::Transient(_)));
    }

    #[test]
    fn thinking_blocks_are_restored_before_assistant_tool_blocks() {
        let mut messages = vec![WireMessage {
            role: "assistant",
            content: vec![WireBlock::ToolUse {
                id: "toolu_1".into(),
                name: "read".into(),
                input: serde_json::json!({}),
            }],
        }];
        restore_thinking_blocks(
            &mut messages,
            vec![WireBlock::Thinking {
                thinking: "inspect first".into(),
                signature: "sig".into(),
            }],
        );
        assert!(matches!(messages[0].content[0], WireBlock::Thinking { .. }));
        assert!(matches!(messages[0].content[1], WireBlock::ToolUse { .. }));
    }

    #[tokio::test]
    async fn tool_use_missing_id_propagates_transient() {
        // Defensive: content_block_start arrives without an id field.
        // The stop event must refuse rather than dispatch with id="".
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tool: Option<PartialTool> = None;
        let mut usage = UsageAcc::default();
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","name":"plan"}}"#,
            &tx,
            &mut tool,
            &mut usage,
            &mut ds,
        )
        .await
        .unwrap();
        let err = handle_sse_data(
            r#"{"type":"content_block_stop"}"#,
            &tx,
            &mut tool,
            &mut usage,
            &mut ds,
        )
        .await
        .expect_err("missing id must error");
        assert!(matches!(err, ProviderError::Transient(_)));
    }

    #[tokio::test]
    async fn zero_arg_tool_dispatches_with_empty_object() {
        // Regression: a tool that takes no arguments will have an empty
        // json_buf at stop. We should dispatch with `{}` (legitimate
        // zero-arg call), not error.
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tool: Option<PartialTool> = None;
        let mut usage = UsageAcc::default();
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_z","name":"finish"}}"#,
            &tx, &mut tool, &mut usage, &mut ds,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"content_block_stop"}"#,
            &tx,
            &mut tool,
            &mut usage,
            &mut ds,
        )
        .await
        .unwrap();
        match rx.try_recv().expect("expected ToolUse") {
            ProviderEvent::ToolUse { id, name, input } => {
                assert_eq!(id, "toolu_z");
                assert_eq!(name, "finish");
                assert_eq!(input, serde_json::json!({}));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn message_delta_done_sets_done_sent_and_carries_stop_reason() {
        // Regression: the caller's stream-end fallback must not emit a
        // second Done after message_delta already delivered one — the
        // run loop accumulates tokens from every Done, so a duplicate
        // double-counts usage and clobbers the real stop_reason.
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tool: Option<PartialTool> = None;
        let mut usage = UsageAcc {
            input_tokens: Some(7u32),
            ..Default::default()
        };
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
            &tx, &mut tool, &mut usage, &mut ds,
        ).await.unwrap();
        assert!(ds, "done_sent must be set after message_delta's Done");
        match rx.try_recv().expect("expected Done") {
            ProviderEvent::Done {
                stop_reason,
                input_tokens,
                output_tokens,
                ..
            } => {
                assert_eq!(stop_reason, "tool_use");
                assert_eq!(input_tokens, Some(7));
                assert_eq!(output_tokens, Some(42));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn message_start_captures_cache_usage_fields() {
        // The cache split arrives on message_start alongside
        // input_tokens; message_delta's Done must carry all of it.
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tool: Option<PartialTool> = None;
        let mut usage = UsageAcc::default();
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":120,"cache_creation_input_tokens":800,"cache_read_input_tokens":11000}}}"#,
            &tx, &mut tool, &mut usage, &mut ds,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#,
            &tx, &mut tool, &mut usage, &mut ds,
        ).await.unwrap();
        match rx.try_recv().expect("expected Done") {
            ProviderEvent::Done {
                input_tokens,
                output_tokens,
                cache_creation_input_tokens,
                cache_read_input_tokens,
                ..
            } => {
                assert_eq!(input_tokens, Some(120));
                assert_eq!(output_tokens, Some(9));
                assert_eq!(cache_creation_input_tokens, Some(800));
                assert_eq!(cache_read_input_tokens, Some(11000));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn text_block(text: &str) -> WireBlock {
        WireBlock::Text { text: text.into() }
    }

    fn tool_result_block(id: &str) -> WireBlock {
        WireBlock::ToolResult {
            tool_use_id: id.into(),
            content: "<ok/>".into(),
            is_error: false,
            cache_control: None,
        }
    }

    fn marker_count(messages: &[WireMessage]) -> usize {
        messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| {
                matches!(
                    b,
                    WireBlock::ToolResult {
                        cache_control: Some(_),
                        ..
                    }
                )
            })
            .count()
    }

    #[test]
    fn cache_markers_land_on_last_tool_result_of_last_two_user_messages() {
        let mut messages = vec![
            WireMessage {
                role: "user",
                content: vec![text_block("intent")],
            },
            WireMessage {
                role: "assistant",
                content: vec![text_block("calling")],
            },
            WireMessage {
                role: "user",
                content: vec![tool_result_block("toolu_1"), tool_result_block("toolu_2")],
            },
            WireMessage {
                role: "assistant",
                content: vec![text_block("again")],
            },
            WireMessage {
                role: "user",
                content: vec![
                    tool_result_block("toolu_3"),
                    // Volatile plan/skills blocks appended after the
                    // trailing ToolResults must never carry a marker.
                    text_block("<current_plan>…</current_plan>"),
                ],
            },
        ];
        apply_cache_markers(&mut messages);
        assert_eq!(marker_count(&messages), 2);
        // Newest anchor: toolu_3 (last TR of the last user message).
        match &messages[4].content[0] {
            WireBlock::ToolResult {
                tool_use_id,
                cache_control,
                ..
            } => {
                assert_eq!(tool_use_id, "toolu_3");
                assert!(cache_control.is_some());
            }
            other => panic!("unexpected: {other:?}"),
        }
        // Older anchor: toolu_2 — the *last* TR of that message, not the first.
        match &messages[2].content[1] {
            WireBlock::ToolResult {
                tool_use_id,
                cache_control,
                ..
            } => {
                assert_eq!(tool_use_id, "toolu_2");
                assert!(cache_control.is_some());
            }
            other => panic!("unexpected: {other:?}"),
        }
        match &messages[2].content[0] {
            WireBlock::ToolResult { cache_control, .. } => assert!(cache_control.is_none()),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn cache_markers_skip_conversations_without_tool_results() {
        let mut messages = vec![WireMessage {
            role: "user",
            content: vec![text_block("first prompt")],
        }];
        apply_cache_markers(&mut messages);
        assert_eq!(marker_count(&messages), 0);
        // Serialized JSON must omit cache_control entirely on unmarked blocks.
        let json = serde_json::to_string(&messages).unwrap();
        assert!(!json.contains("cache_control"), "{json}");
    }

    #[test]
    fn cache_marker_single_anchor_when_one_tool_result_message() {
        let mut messages = vec![
            WireMessage {
                role: "user",
                content: vec![text_block("intent")],
            },
            WireMessage {
                role: "assistant",
                content: vec![text_block("calling")],
            },
            WireMessage {
                role: "user",
                content: vec![tool_result_block("toolu_1")],
            },
        ];
        apply_cache_markers(&mut messages);
        assert_eq!(marker_count(&messages), 1);
    }

    #[test]
    fn system_serializes_as_cached_text_block_array() {
        let body = Request {
            model: "claude-test",
            max_tokens: 8192,
            stream: true,
            system: vec![WireSystemBlock {
                kind: "text",
                text: "you are skope",
                cache_control: Some(CacheControl::ephemeral()),
            }],
            messages: vec![],
            tools: vec![],
        };
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(
            json["system"],
            serde_json::json!([{
                "type": "text",
                "text": "you are skope",
                "cache_control": {"type": "ephemeral"}
            }])
        );
    }
}
