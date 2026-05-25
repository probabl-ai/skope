//! Per-session plan.
//!
//! On-disk source of truth is `notebooks/<session-id>/plan.md`. The agent
//! drafts it via the `plan` tool, the user approves it at L2 (auto at L3),
//! and the agent works against it for the rest of the session.
//!
//! Layout:
//! - `types`: `Plan`, `PlanStep`, `StepStatus`, `BacklogItem`,
//!   `PlanWarning`. All `Serialize` so the WS layer can broadcast them.
//! - `parse`: lenient markdown parser. Accepts ragged input, emits
//!   warnings for missing/coerced fields.
//! - `render`: deterministic markdown writer. The output is the input
//!   the parser expects, modulo whitespace.
//! - `store`: `PlanStore` wraps the on-disk file with atomic writes and
//!   mtime-based stale-read detection (mirrors `files::edit`).

mod parse;
mod render;
mod store;
mod types;

pub use parse::{parse, ParseResult};
pub use render::render;
pub use store::{PlanStore, PlanStoreError};
pub use types::{BacklogItem, Plan, PlanStep, PlanWarning, StepStatus};
