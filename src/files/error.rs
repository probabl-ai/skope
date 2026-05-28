//! Typed errors for the file tools.
//!
//! The `files::*::execute` functions still return `anyhow::Result` so their
//! signatures and callers stay simple, but path/precondition failures are
//! constructed as a typed [`FileError`] wrapped into the `anyhow` chain.
//! The agent tool layer downcasts to [`FileError`] to map each case onto a
//! stable, discriminable tool-error type instead of pattern-matching on
//! English error strings.

use thiserror::Error;

/// A structured precondition/validation failure from a file tool.
///
/// I/O failures (open/read/write/rename) remain plain `anyhow` errors; this
/// enum only covers the cases the agent layer wants to discriminate.
#[derive(Debug, Error)]
pub enum FileError {
    /// Path is outside the workspace root or not in the writable allow-list.
    #[error("{path} is not allowed for this operation")]
    PathNotAllowed { path: String },

    /// Read path is on the block-list (VCS/build/hidden dirs).
    #[error("{path} is on the read block-list")]
    PathBlocked { path: String },

    /// Path does not exist.
    #[error("{path} does not exist")]
    NotFound { path: String },

    /// Path already exists (create/move destination collision).
    #[error("{path} already exists")]
    AlreadyExists { path: String },

    /// Path exists but is not a regular file.
    #[error("{path} is not a regular file")]
    NotRegular { path: String },

    /// Edit/move requires the file to have been read first.
    #[error("you must read {path} before modifying it")]
    NotReadFirst { path: String },

    /// File changed on disk since it was last read.
    #[error("{path} changed since you last read it; re-read before editing")]
    StaleRead { path: String },

    /// `old_string` matched more than once.
    #[error("old_string is ambiguous: {detail}")]
    Ambiguous { detail: String },

    /// `old_string` did not match.
    #[error("no match for old_string in {path}")]
    NoMatch { path: String },

    /// `old_string` and `new_string` are identical.
    #[error("old_string and new_string must differ")]
    EmptyEdit,
}
