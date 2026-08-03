//! On-disk layout: per-session journals plus shared workspace state.
//!
//! See `design/02-journal-format.md` for the canonical layout.

pub mod daemon;
pub mod render;
pub mod session;
pub mod session_log;
