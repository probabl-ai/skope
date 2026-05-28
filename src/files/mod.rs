//! File-system tools for the agent: read, glob, grep.
//!
//! Path safety is the central concern. Every external path goes through
//! `paths::canonicalize_within(root, candidate)`, which rejects symlink
//! escapes and refuses to leave the workspace root.
//!
//! Read tools auto-allow at L2/L3 (read-only); their results populate the
//! per-session `read_cache`, which `file_edit` consults later to enforce
//! the read-before-edit rule.

pub mod create;
pub mod delete;
pub mod edit;
pub mod error;
pub mod glob;
pub mod grep;
pub mod movefile;
pub mod paths;
pub mod read;
pub mod read_cache;

pub use error::FileError;
pub use read_cache::{ReadCache, ReadRecord};
