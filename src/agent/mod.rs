//! LLM agent: a per-request task that:
//! 1. Builds context from the journal (per-entry alternating messages).
//! 2. Calls a `Provider` (Anthropic for now) with streaming.
//! 3. Dispatches tool calls (currently just `cell_run`).
//! 4. Loops until the model stops or a hard cap is reached.
//!
//! The agent is stateless across `Op::AgentRun` invocations: every run
//! re-bootstraps from `journal.jsonl`. This matches `design/04`.

pub mod backlog_tool;
pub mod context;
pub mod doom;
pub mod env_block;
pub mod plan_tool;
pub mod provider;
pub mod reducer;
pub mod run;
pub mod skill_tool;
pub mod tools;
pub mod util;

pub use provider::{AnthropicProvider, ChatGptProvider, OpenAiProvider, Provider, ProviderError};
pub use run::{run_agent, AgentConfig};
