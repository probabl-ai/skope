//! Workspace-scoped backlog of ideas.
//!
//! On-disk source of truth is `<workspace>/backlog.md`. The agent
//! adds parked ideas via `backlog.add`, tombstones them via
//! `backlog.drop`, and reads them back via `backlog.read`. The file
//! is human-readable markdown with two sections (`Open` and
//! `Dropped`); see `design/17-backlog.md`.
//!
//! Layout mirrors `src/plans/`:
//! - `types`: `Backlog`, `BacklogItem`, `BacklogWarning`.
//! - `parse`: lenient markdown parser.
//! - `render`: deterministic markdown writer.
//! - `store`: `BacklogStore` wraps the on-disk file with atomic
//!   writes and mtime-based stale-read detection.

mod parse;
mod render;
mod store;
mod types;

pub use parse::{parse, ParseResult};
pub use render::render;
pub use store::{BacklogStore, BacklogStoreError};
pub use types::{Backlog, BacklogItem, BacklogWarning};
