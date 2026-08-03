//! Wire types between the Rust host and the Python kernel.
//!
//! Both directions are newline-delimited JSON on the child's stdin/stdout.
//! Variants are tagged via `cmd` (host → kernel) and `kind` (kernel → host).

use serde::{Deserialize, Serialize};

/// Command sent from the host to the kernel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum KernelCommand {
    /// Run a cell. The kernel emits `Started`, zero or more
    /// `Stdout`/`Stderr`, an optional `Return`, and a final `Done`.
    Run { cell_id: String, code: String },
    /// Cooperative cancel placeholder. SIGINT is the real cancel signal
    /// because in-progress `Run` cannot read stdin.
    Cancel { cell_id: String },
    /// Clean shutdown.
    Shutdown,
}

/// Envelope emitted by the kernel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KernelEnvelope {
    /// Emitted once at boot, before the kernel reads any commands.
    Ready { python: String, platform: String },
    /// Emitted when a `Run` command begins executing.
    Started { cell_id: String },
    /// stdout chunk produced by user code.
    Stdout { cell_id: String, data: String },
    /// stderr chunk produced by user code.
    Stderr { cell_id: String, data: String },
    /// The cell's final value. Carries the human preview (`ResultPayload`)
    /// and the structured introspection (`introspection`, opaque JSON).
    Return {
        cell_id: String,
        result: ResultPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        introspection: Option<serde_json::Value>,
    },
    /// A rich display payload emitted during the cell (e.g. matplotlib
    /// figure as PNG). `data` is base64-encoded; absent if `truncated`.
    Display {
        cell_id: String,
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "is_false_proto")]
        truncated: bool,
    },
    /// Cell raised. `data` is the formatted traceback. A `Done` follows.
    Error { cell_id: String, data: String },
    /// Terminal envelope for a `Run`.
    Done {
        cell_id: String,
        status: CellStatusWire,
        duration_ms: u64,
    },
    /// Free-form diagnostic (bad command, internal failure). Not tied to
    /// any cell.
    Diagnostic { message: String },
    /// Synthetic, host-side envelope: the kernel process is gone (the
    /// protocol pipe hit EOF or a read error). **Never** emitted by the
    /// Python side — the protocol driver fabricates it just before it
    /// exits so a `cell_run` blocked on the envelope channel learns the
    /// kernel died instead of waiting out `cell_timeout_s`. (An in-flight
    /// `cell_run` holds a clone of the handle, keeping the broadcast
    /// sender alive, so it would otherwise never see `RecvError::Closed`.)
    Exited,
}

/// Mirror of `fs::session_log::CellStatus` on the wire to avoid a cross-layer
/// dependency. Translated to the journal type in `core`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CellStatusWire {
    Ok,
    Error,
    Aborted,
}

/// Human-facing cell return preview. Sent by the kernel; the host attaches
/// it verbatim to `fs::session_log::ResultValue`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResultPayload {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub preview_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_estimate: Option<u64>,
}

fn is_false(b: &bool) -> bool {
    !b
}

fn is_false_proto(b: &bool) -> bool {
    !b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_roundtrip() {
        for cmd in [
            KernelCommand::Run {
                cell_id: "c1".into(),
                code: "1+1".into(),
            },
            KernelCommand::Cancel {
                cell_id: "c1".into(),
            },
            KernelCommand::Shutdown,
        ] {
            let s = serde_json::to_string(&cmd).unwrap();
            let parsed: KernelCommand = serde_json::from_str(&s).unwrap();
            assert_eq!(parsed, cmd);
        }
    }

    #[test]
    fn envelope_roundtrip() {
        let cases = vec![
            KernelEnvelope::Ready {
                python: "3.12.4".into(),
                platform: "darwin".into(),
            },
            KernelEnvelope::Started {
                cell_id: "c1".into(),
            },
            KernelEnvelope::Stdout {
                cell_id: "c1".into(),
                data: "hi\n".into(),
            },
            KernelEnvelope::Stderr {
                cell_id: "c1".into(),
                data: "warn\n".into(),
            },
            KernelEnvelope::Return {
                cell_id: "c1".into(),
                result: ResultPayload {
                    ty: "int".into(),
                    title: None,
                    preview: Some("2".into()),
                    preview_truncated: false,
                    bytes_estimate: None,
                },
                introspection: Some(serde_json::json!({"kind":"scalar","value":2})),
            },
            KernelEnvelope::Error {
                cell_id: "c1".into(),
                data: "Traceback…".into(),
            },
            KernelEnvelope::Done {
                cell_id: "c1".into(),
                status: CellStatusWire::Ok,
                duration_ms: 3,
            },
            KernelEnvelope::Diagnostic {
                message: "bad json".into(),
            },
        ];
        for ev in cases {
            let s = serde_json::to_string(&ev).unwrap();
            let parsed: KernelEnvelope = serde_json::from_str(&s).unwrap();
            assert_eq!(parsed, ev);
        }
    }

    #[test]
    fn command_discriminator_is_cmd() {
        let s = serde_json::to_string(&KernelCommand::Shutdown).unwrap();
        assert!(s.contains("\"cmd\":\"shutdown\""), "got {s}");
    }

    #[test]
    fn envelope_discriminator_is_kind() {
        let s = serde_json::to_string(&KernelEnvelope::Started {
            cell_id: "c1".into(),
        })
        .unwrap();
        assert!(s.contains("\"kind\":\"started\""), "got {s}");
    }
}
