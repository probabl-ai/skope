//! Anthropic Messages API client.
//!
//! Calls `POST /v1/messages` with `stream=true` and translates the SSE
//! stream into `ProviderEvent`s.

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::http::{classify_http_status, classify_send_error, classify_validate_status};
use super::sse::{find_sse_terminator, sse_data, sse_term_len};
use super::{Message, MessageBlock, Provider, ProviderError, ProviderEvent, Role, ToolSpec};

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
        })
    }
}

#[derive(Debug, Serialize)]
struct Request<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    system: &'a str,
    messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
}

#[derive(Debug, Serialize)]
struct WireMessage {
    role: &'static str,
    content: Vec<WireBlock>,
}

#[derive(Debug, Serialize)]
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
    },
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
        system: &str,
        messages: Vec<Message>,
        tools: Vec<ToolSpec>,
        events: mpsc::Sender<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        let wire_messages: Vec<WireMessage> = messages.into_iter().map(to_wire_message).collect();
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
            system,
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
        let mut input_tokens: Option<u32> = None;
        let mut output_tokens: Option<u32> = None;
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
                    handle_sse_data(
                        &data,
                        &events,
                        &mut current_tool,
                        &mut input_tokens,
                        &mut output_tokens,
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
            let _ = events
                .send(ProviderEvent::Done {
                    stop_reason: "end_of_stream".into(),
                    input_tokens,
                    output_tokens,
                })
                .await;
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

async fn handle_sse_data(
    data: &str,
    events: &mpsc::Sender<ProviderEvent>,
    current_tool: &mut Option<PartialTool>,
    input_tokens: &mut Option<u32>,
    output_tokens: &mut Option<u32>,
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
                *input_tokens = usage
                    .get("input_tokens")
                    .and_then(|t| t.as_u64())
                    .map(|t| t as u32);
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
                _ => {}
            }
        }
        "content_block_stop" => {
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
                *output_tokens = usage
                    .get("output_tokens")
                    .and_then(|t| t.as_u64())
                    .map(|t| t as u32);
            }
            if let Some(stop) = value
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(|s| s.as_str())
            {
                let _ = events
                    .send(ProviderEvent::Done {
                        stop_reason: stop.to_string(),
                        input_tokens: *input_tokens,
                        output_tokens: *output_tokens,
                    })
                    .await;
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
            },
        })
        .collect();
    WireMessage { role, content }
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
        let mut it = None;
        let mut ot = None;
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_1","name":"plan"}}"#,
            &tx, &mut tool, &mut it, &mut ot, &mut ds,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"action\":"}}"#,
            &tx, &mut tool, &mut it, &mut ot, &mut ds,
        ).await.unwrap();
        let err = handle_sse_data(
            r#"{"type":"content_block_stop"}"#,
            &tx,
            &mut tool,
            &mut it,
            &mut ot,
            &mut ds,
        )
        .await
        .expect_err("stop with truncated json must error");
        assert!(matches!(err, ProviderError::Transient(_)));
    }

    #[tokio::test]
    async fn tool_use_missing_id_propagates_transient() {
        // Defensive: content_block_start arrives without an id field.
        // The stop event must refuse rather than dispatch with id="".
        let (tx, _rx) = mpsc::channel::<ProviderEvent>(8);
        let mut tool: Option<PartialTool> = None;
        let mut it = None;
        let mut ot = None;
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","name":"plan"}}"#,
            &tx,
            &mut tool,
            &mut it,
            &mut ot,
            &mut ds,
        )
        .await
        .unwrap();
        let err = handle_sse_data(
            r#"{"type":"content_block_stop"}"#,
            &tx,
            &mut tool,
            &mut it,
            &mut ot,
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
        let mut it = None;
        let mut ot = None;
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_z","name":"finish"}}"#,
            &tx, &mut tool, &mut it, &mut ot, &mut ds,
        ).await.unwrap();
        handle_sse_data(
            r#"{"type":"content_block_stop"}"#,
            &tx,
            &mut tool,
            &mut it,
            &mut ot,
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
        let mut it = Some(7u32);
        let mut ot = None;
        let mut ds = false;
        handle_sse_data(
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
            &tx, &mut tool, &mut it, &mut ot, &mut ds,
        ).await.unwrap();
        assert!(ds, "done_sent must be set after message_delta's Done");
        match rx.try_recv().expect("expected Done") {
            ProviderEvent::Done {
                stop_reason,
                input_tokens,
                output_tokens,
            } => {
                assert_eq!(stop_reason, "tool_use");
                assert_eq!(input_tokens, Some(7));
                assert_eq!(output_tokens, Some(42));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
