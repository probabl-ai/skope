//! skope — LLM-native sandboxed Python session with a plan-first agent.
//!
//! The library entry point exists so integration tests and future binaries
//! can reuse the same modules. The crate also ships a `skope` binary
//! (see `src/main.rs`).

pub mod agent;
pub mod auth;
pub mod backlog;
pub mod config;
pub mod core;
pub mod environment;
pub mod files;
pub mod fs;
pub mod git;
pub mod invocation;
pub mod kernel;
pub mod mcp;
pub mod permissions;
pub mod plans;
pub mod platform;
pub mod scripts;
pub mod skills;
pub mod snapshots;
pub mod store;
pub mod transport;
pub mod tui;
