//! Wire types for the script subprocess driver.
//!
//! Scripts are opaque to the daemon: the child prints to fd 1 / fd 2 and
//! exits. There is no equivalent of `KernelEnvelope::Return` /
//! `Display` / `Introspection` — if the agent wants a structured result
//! from a script run, the script writes to a file and the agent reads it.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Outcome reason for a completed (or terminated) script run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScriptStatusWire {
    /// Process exited with code 0.
    Ok,
    /// Process exited with a non-zero code.
    Error,
    /// Daemon enforced wall-clock timeout (`script_run.timeout_s`).
    TimedOut,
    /// User-issued `Op::ScriptCancel`, agent-level cancel, or session
    /// shutdown interrupted the run.
    Aborted,
}

/// Events the [`ScriptHandle`] broadcasts to subscribers.
///
/// [`ScriptHandle`]: super::ScriptHandle
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScriptEnvelope {
    Started {
        script_id: String,
        pid: u32,
        path: PathBuf,
        args: Vec<String>,
    },
    Stdout {
        script_id: String,
        data: String,
    },
    Stderr {
        script_id: String,
        data: String,
    },
    Done {
        script_id: String,
        status: ScriptStatusWire,
        /// Process exit code, when one was produced. `None` for signal
        /// termination (timeout / abort).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        duration_ms: u64,
    },
}
