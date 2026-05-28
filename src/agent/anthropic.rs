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

use crate::agent::provider::{
    Message, MessageBlock, Provider, ProviderError, ProviderEvent, Role, ToolSpec,
};

const API_URL: &str = "https://api.anthropic.com/v1/messages";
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
    max_tokens: u32,
}

impl AnthropicProvider {
    pub fn new(api_key: String, model: String) -> Result<Self> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()
            .context("build reqwest client")?;
        Ok(Self {
            client,
            api_key,
            model,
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
                .post(API_URL)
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
        let body_text = resp.text().await.unwrap_or_default();
        Err(classify_validate_status(status, &body_text))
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
            .post(API_URL)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| classify_send_error(&e))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(classify_http_status(status, &body));
        }

        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        let mut current_tool: Option<PartialTool> = None;
        let mut input_tokens: Option<u32> = None;
        let mut output_tokens: Option<u32> = None;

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
                    )
                    .await;
                }
            }
        }
        // Emit any straggling done.
        if !events.is_closed() {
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
) {
    let value: serde_json::Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "bad SSE json");
            return;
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
                let input =
                    serde_json::from_str(&tool.json_buf).unwrap_or_else(|_| serde_json::json!({}));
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
            }
        }
        "message_stop" => {
            // Some streams omit message_delta's stop_reason. Make sure we
            // emit a terminal Done at least once.
            // Handled by stream-end fallback in the caller; ignore here.
        }
        _ => {}
    }
}

fn find_sse_terminator(buf: &[u8]) -> Option<usize> {
    // SSE blocks end with "\n\n" or "\r\n\r\n".
    if let Some(p) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some(p);
    }
    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(p);
    }
    None
}

fn sse_term_len(buf: &[u8]) -> usize {
    if buf.starts_with(b"\r\n\r\n") {
        4
    } else if buf.starts_with(b"\n\n") {
        2
    } else {
        // Caller already trimmed up to the block boundary; this is a defensive default.
        2
    }
}

fn sse_data(block: &str) -> Option<String> {
    let mut data = String::new();
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
            data.push('\n');
        }
    }
    if data.is_empty() {
        None
    } else {
        Some(data.trim_end_matches('\n').to_string())
    }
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

fn classify_send_error(e: &reqwest::Error) -> ProviderError {
    if e.is_timeout() || e.is_connect() {
        ProviderError::Transient(format!("{e}"))
    } else {
        ProviderError::Permanent(format!("{e}"))
    }
}

/// Truncate to at most `max` bytes on a UTF-8 char boundary so error
/// bodies (which may contain non-ASCII) never panic when sliced.
fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn classify_http_status(status: reqwest::StatusCode, body: &str) -> ProviderError {
    let truncated = truncate_on_char_boundary(body, 512);
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        ProviderError::Transient(format!("HTTP {status}: {truncated}"))
    } else {
        ProviderError::Permanent(format!("HTTP {status}: {truncated}"))
    }
}

/// Classify the response to the startup validation probe. Same shape
/// as `classify_http_status` but with a friendlier prefix when the
/// failure looks like a bad key or bad model id, so the log line tells
/// the user what to fix.
fn classify_validate_status(status: reqwest::StatusCode, body: &str) -> ProviderError {
    let truncated = truncate_on_char_boundary(body, 512);
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return ProviderError::Transient(format!("HTTP {status}: {truncated}"));
    }
    let hint = if status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
    {
        "invalid or unauthorized API key"
    } else if status == reqwest::StatusCode::NOT_FOUND
        || (status == reqwest::StatusCode::BAD_REQUEST && truncated.contains("model"))
    {
        "unknown or unsupported model id"
    } else {
        "validation failed"
    };
    ProviderError::Permanent(format!("{hint} (HTTP {status}): {truncated}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_handles_multibyte_at_boundary() {
        // "é" is 2 bytes; a string of them straddles any even/odd cut.
        let s = "é".repeat(400); // 800 bytes
        let out = truncate_on_char_boundary(&s, 513);
        assert!(out.len() <= 513);
        // Must be valid UTF-8 (would panic on a raw byte slice).
        assert!(s.starts_with(out));
    }

    #[test]
    fn truncate_shorter_than_max_is_identity() {
        assert_eq!(truncate_on_char_boundary("hi", 512), "hi");
    }

    #[test]
    fn classify_http_status_does_not_panic_on_unicode_body() {
        let body = "错误".repeat(500);
        let _ = classify_http_status(reqwest::StatusCode::BAD_REQUEST, &body);
        let _ = classify_validate_status(reqwest::StatusCode::BAD_REQUEST, &body);
    }
}
