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

/// Identity carried with one provider turn. `run_id` identifies one top-level
/// task; `context_id` identifies the live provider-context generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCallContext {
    pub run_id: String,
    pub context_id: String,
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
    ///
    /// The cache counters split the prompt-side accounting: `input_tokens`
    /// is the uncached remainder billed at full price, the cache fields
    /// are what was written to / served from the provider's prompt cache.
    /// Providers without explicit cache reporting leave them `None`.
    Done {
        stop_reason: String,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        cache_creation_input_tokens: Option<u32>,
        cache_read_input_tokens: Option<u32>,
    },
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("transient provider error: {0}")]
    Transient(String),
    #[error("permanent provider error: {0}")]
    Permanent(String),
    /// The provider refused the call because a rate or usage limit was
    /// hit (HTTP 429 or an equivalent in-stream error). Carries whatever
    /// reset timing the provider disclosed so the retry loop can wait
    /// exactly that long — or give up immediately when the limit won't
    /// lift for hours.
    #[error("{}", .0.human_message())]
    RateLimited(RateLimitInfo),
    #[error("cancelled")]
    Cancelled,
}

impl ProviderError {
    /// Worth a blind exponential retry. `RateLimited` is deliberately
    /// not transient: the retry loop handles it with its own arm that
    /// respects the provider's advertised reset timing.
    pub fn is_transient(&self) -> bool {
        matches!(self, ProviderError::Transient(_))
    }
}

/// Parsed rate-limit / usage-limit details, provider-agnostic.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RateLimitInfo {
    /// Raw provider message ("The usage limit has been reached").
    pub message: String,
    /// Machine kind from the error envelope: `usage_limit_reached`,
    /// `insufficient_quota`, `rate_limit_error`, `rate_limit_exceeded`, …
    pub kind: Option<String>,
    /// Unix seconds when the limit resets (body `resets_at`,
    /// now + `resets_in_seconds`, or `anthropic-ratelimit-*-reset`).
    pub resets_at: Option<u64>,
    /// Short-window wait from a `Retry-After` header or a
    /// "try again in Ns" message hint.
    pub retry_after: Option<std::time::Duration>,
}

/// What the retry loop is allowed to do with a rate-limited call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitRetry {
    /// Wait this long, then retry once more.
    After(std::time::Duration),
    /// No timing information; fall back to normal exponential backoff.
    Unknown,
    /// Don't retry: the limit won't lift soon (or ever, for billing).
    FailFast,
}

/// Longest advertised wait the retry loop will sit through. Anything
/// beyond this fails fast and surfaces to the user instead.
pub const RATE_LIMIT_MAX_RETRY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

impl RateLimitInfo {
    /// Best-known wait before the limit lifts: `Retry-After` wins, else
    /// `resets_at - now` clamped to ≥ 0. `None` means no information.
    pub fn wait_hint(&self, now_unix: u64) -> Option<std::time::Duration> {
        if let Some(d) = self.retry_after {
            return Some(d);
        }
        self.resets_at
            .map(|at| std::time::Duration::from_secs(at.saturating_sub(now_unix)))
    }

    pub fn retry_decision(&self, now_unix: u64) -> RateLimitRetry {
        // Billing quotas never reset on a clock, whatever the timing
        // fields claim.
        if self.kind.as_deref() == Some("insufficient_quota") {
            return RateLimitRetry::FailFast;
        }
        match self.wait_hint(now_unix) {
            Some(wait) if wait <= RATE_LIMIT_MAX_RETRY_WAIT => {
                RateLimitRetry::After(wait.max(std::time::Duration::from_secs(1)))
            }
            Some(_) => RateLimitRetry::FailFast,
            None => RateLimitRetry::Unknown,
        }
    }

    /// "usage limit reached — resets 2026-07-08 14:13 UTC (in 29d 12h)".
    pub fn human_message(&self) -> String {
        self.human_message_at(unix_now())
    }

    fn human_message_at(&self, now_unix: u64) -> String {
        let label = match self.kind.as_deref() {
            Some("usage_limit_reached") => "usage limit reached",
            Some("insufficient_quota") => {
                "usage quota exhausted (billing) — check your provider plan"
            }
            _ => "rate limited",
        };
        if let Some(at) = self.resets_at.filter(|at| *at > now_unix) {
            let rel = fmt_rel(std::time::Duration::from_secs(at - now_unix));
            return format!("{label} — resets {} (in {rel})", fmt_unix_utc(at));
        }
        if let Some(d) = self.retry_after.filter(|d| !d.is_zero()) {
            return format!("{label} — retry in {}", fmt_rel(d));
        }
        if self.message.is_empty() {
            label.to_string()
        } else {
            format!(
                "{label}: {}",
                http::truncate_on_char_boundary(&self.message, 256)
            )
        }
    }
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `2026-07-08 14:13 UTC`. Falls back to the raw timestamp if it does
/// not fit in `OffsetDateTime`'s range.
fn fmt_unix_utc(ts: u64) -> String {
    let fmt = time::macros::format_description!("[year]-[month]-[day] [hour]:[minute] UTC");
    time::OffsetDateTime::from_unix_timestamp(ts as i64)
        .ok()
        .and_then(|dt| dt.format(fmt).ok())
        .unwrap_or_else(|| format!("unix {ts}"))
}

/// Relative duration with at most two units: `29d 12h`, `2h 5m`, `45s`.
fn fmt_rel(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    let (days, hours, mins) = (secs / 86_400, (secs % 86_400) / 3_600, (secs % 3_600) / 60);
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else if mins > 0 {
        let rem = secs % 60;
        if rem > 0 {
            format!("{mins}m {rem}s")
        } else {
            format!("{mins}m")
        }
    } else {
        format!("{secs}s")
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
        context: &ProviderCallContext,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const NOW: u64 = 1_781_041_435; // 2026-06-09 21:43:55 UTC

    #[test]
    fn retry_decision_fail_fast_on_distant_reset() {
        let rl = RateLimitInfo {
            kind: Some("usage_limit_reached".into()),
            resets_at: Some(NOW + 2_548_164), // ~29.5 days
            ..Default::default()
        };
        assert_eq!(rl.retry_decision(NOW), RateLimitRetry::FailFast);
    }

    #[test]
    fn retry_decision_after_short_retry_after() {
        let rl = RateLimitInfo {
            retry_after: Some(Duration::from_secs(20)),
            ..Default::default()
        };
        assert_eq!(
            rl.retry_decision(NOW),
            RateLimitRetry::After(Duration::from_secs(20))
        );
    }

    #[test]
    fn retry_decision_unknown_without_info() {
        let rl = RateLimitInfo::default();
        assert_eq!(rl.retry_decision(NOW), RateLimitRetry::Unknown);
    }

    #[test]
    fn retry_decision_fail_fast_on_insufficient_quota_even_with_short_wait() {
        let rl = RateLimitInfo {
            kind: Some("insufficient_quota".into()),
            retry_after: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        assert_eq!(rl.retry_decision(NOW), RateLimitRetry::FailFast);
    }

    #[test]
    fn past_resets_at_yields_min_wait() {
        let rl = RateLimitInfo {
            resets_at: Some(NOW - 100),
            ..Default::default()
        };
        // Clamped to zero, bumped to the 1s floor.
        assert_eq!(
            rl.retry_decision(NOW),
            RateLimitRetry::After(Duration::from_secs(1))
        );
    }

    #[test]
    fn retry_after_wins_over_resets_at_for_wait() {
        let rl = RateLimitInfo {
            retry_after: Some(Duration::from_secs(10)),
            resets_at: Some(NOW + 1_000_000),
            ..Default::default()
        };
        assert_eq!(
            rl.retry_decision(NOW),
            RateLimitRetry::After(Duration::from_secs(10))
        );
    }

    #[test]
    fn human_message_formats_utc_and_relative() {
        let rl = RateLimitInfo {
            message: "The usage limit has been reached".into(),
            kind: Some("usage_limit_reached".into()),
            resets_at: Some(1_783_589_599),
            ..Default::default()
        };
        let msg = rl.human_message_at(NOW);
        assert!(
            msg.starts_with("usage limit reached — resets 2026-07-09"),
            "{msg}"
        );
        assert!(msg.contains("UTC (in 29d"), "{msg}");
    }

    #[test]
    fn human_message_past_reset_falls_back_to_raw_message() {
        let rl = RateLimitInfo {
            message: "slow down".into(),
            resets_at: Some(NOW - 5),
            ..Default::default()
        };
        assert_eq!(rl.human_message_at(NOW), "rate limited: slow down");
    }

    #[test]
    fn human_message_retry_after_only() {
        let rl = RateLimitInfo {
            retry_after: Some(Duration::from_secs(20)),
            ..Default::default()
        };
        assert_eq!(rl.human_message_at(NOW), "rate limited — retry in 20s");
    }

    #[test]
    fn fmt_rel_shows_at_most_two_units() {
        assert_eq!(fmt_rel(Duration::from_secs(2_548_164)), "29d 11h");
        assert_eq!(fmt_rel(Duration::from_secs(7_500)), "2h 5m");
        assert_eq!(fmt_rel(Duration::from_secs(45)), "45s");
        assert_eq!(fmt_rel(Duration::from_secs(90)), "1m 30s");
    }
}
