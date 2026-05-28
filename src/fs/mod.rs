//! On-disk layout: per-session notebooks plus shared workspace state.
//!
//! See `design/02-notebook-format.md` for the canonical layout.

pub mod daemon;
pub mod notebook;
pub mod render;
pub mod session;
