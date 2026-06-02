//! Provider abstraction. The trait and the provider-neutral currency
//! (`Message`, `ToolSpec`, `ProviderEvent`) live here; each concrete
//! provider is a submodule that translates to/from its own wire shape.
//! Shared HTTP-error classification (`http`) and SSE framing (`sse`) keep
//! new providers thin.

pub mod anthropic;
pub mod chatgpt;
pub mod chatgpt_auth;
pub mod http;
pub mod openai;
pub mod sse;

pub use anthropic::AnthropicProvider;
pub use chatgpt::ChatGptProvider;
pub use openai::OpenAiProvider;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::mpsc;

/// One message in the provider conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<MessageBlock>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

/// Content blocks within a message. Mirrors Anthropic's content shape; other
/// providers translate to/from this internally.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

/// Tool definition shared with the provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// One streaming event from the provider. The agent loop consumes these and
/// turns them into journal entries / WS events.
#[derive(Debug, Clone)]
pub enum ProviderEvent {
    /// Incremental text from the assistant's response.
    TextDelta { delta: String },
    /// A complete tool call from the assistant.
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    /// End of a single assistant turn. `stop_reason` is provider-specific
    /// ("end_turn", "tool_use", "max_tokens", "stop_sequence", ...).
    Done {
        stop_reason: String,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
    },
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("transient provider error: {0}")]
    Transient(String),
    #[error("permanent provider error: {0}")]
    Permanent(String),
    #[error("cancelled")]
    Cancelled,
}

impl ProviderError {
    pub fn is_transient(&self) -> bool {
        matches!(self, ProviderError::Transient(_))
    }
}

/// Provider interface: one call per assistant turn. Streams events back via
/// `mpsc`. Cancellation is signalled by dropping the receiver (the implementor
/// must observe a closed channel).
#[async_trait]
pub trait Provider: Send + Sync {
    fn model(&self) -> &str;

    async fn stream(
        &self,
        system: &str,
        messages: Vec<Message>,
        tools: Vec<ToolSpec>,
        events: mpsc::Sender<ProviderEvent>,
    ) -> Result<(), ProviderError>;

    /// Cheap, eager probe of the provider's credentials and configured
    /// model. Called once at daemon startup so the agent does not sit
    /// behind a long first-prompt wait to discover a bad key or a bad
    /// model id.
    ///
    /// Contract:
    /// - `Ok(())` → credentials work, model is acceptable.
    /// - `Err(Permanent(..))` → key/model is broken; the daemon
    ///   disables the agent for this session.
    /// - `Err(Transient(..))` → network glitch; the daemon keeps the
    ///   provider configured and lets the user try anyway.
    ///
    /// Default impl returns `Ok(())` so providers that have nothing
    /// useful to probe (or that are added later) don't have to wire
    /// anything in.
    async fn validate(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}
