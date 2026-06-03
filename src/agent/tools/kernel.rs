//! Kernel-facing tools: `cell_run` and `script_run`.
//!
//! `cell_run` executes Python in the persistent session kernel; `script_run`
//! launches a standalone `.py` file as a fresh subprocess. Both gate through
//! the permission system and render a journal `Entry` into the XML the model
//! sees.

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use ulid::Ulid;

use super::{classify_file_err, parse, run_gated, ToolError, ToolOutcome};
use crate::core::SessionHandle;
use crate::files::paths::canonicalize_within;
use crate::fs::journal::{CellStatus, Entry, EntryKind, ScriptStatus};
use crate::fs::render::render_entry;
use crate::permissions::PermissionRequest;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CellRunInput {
    /// Python source code to execute. Multi-line allowed. The last
    /// expression's value, if any, is returned as the cell result.
    code: String,
    /// If true, force a user-approval prompt before running, even when the
    /// autonomy level would otherwise allow this call. Use for large /
    /// structural changes or when you are uncertain about user intent.
    #[serde(default)]
    require_approval: bool,
    /// Short one-line reason for running this cell. Shown to the user in
    /// approval prompts and in the activity log.
    #[serde(default)]
    rationale: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ScriptRunInput {
    /// Workspace-relative path to a `.py` file. Must exist; must NOT
    /// escape the workspace via `..` or absolute paths.
    path: String,
    /// Optional positional arguments to pass to the script (after
    /// `python <path>`).
    #[serde(default)]
    args: Vec<String>,
    /// Wall-clock timeout in seconds. Defaults to 600 (10 minutes);
    /// clamped to `[1, 7200]`. The daemon SIGINTs the child's process
    /// group when the deadline fires, then SIGTERM, then SIGKILL.
    #[serde(default)]
    timeout_s: Option<u32>,
    /// Short one-line reason for running this script.
    rationale: String,
    /// If true, force a user-approval prompt even when autonomy would
    /// auto-allow. Use for unfamiliar scripts or long-running jobs.
    #[serde(default)]
    require_approval: bool,
}

// --- cell_run -----------------------------------------------------------

pub(super) async fn run_cell_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<CellRunInput>(input, "cell_run") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "cell_run::?".into())),
    };
    let doom = doom_key_cell(&parsed.code);

    let req = PermissionRequest {
        tool: "cell_run".into(),
        scope: "*".into(),
        rationale: parsed.rationale.clone(),
        require_approval: parsed.require_approval,
        ..Default::default()
    };
    let code = parsed.code.clone();

    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let cell_id = Ulid::new().to_string();
        if !state_for_action.try_acquire_cell() {
            return Ok(ToolOutcome::err(ToolError::KernelBusy, doom_for_action));
        }
        let outcome = state_for_action
            .cell_run(cell_id.clone(), "python".into(), code.clone())
            .await;
        state_for_action.release_cell();

        let (envelope, entry_id) = match outcome {
            Ok(Some(r)) => (r.envelope, r.entry_id),
            Ok(None) => return Ok(ToolOutcome::err(ToolError::KernelGone, doom_for_action)),
            Err(e) => {
                return Ok(ToolOutcome::err(
                    ToolError::ExecutionFailed {
                        stage: "cell_run",
                        message: format!("{e:#}"),
                    },
                    doom_for_action,
                ))
            }
        };

        let is_error = matches!(envelope.status, CellStatus::Error | CellStatus::Aborted);

        // Render an XML view of the CellExec entry for the model. The
        // entry itself has already been appended by `session.cell_run`;
        // we just need a presentation shape here.
        let render_only = Entry {
            id: entry_id.clone(),
            ts: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| "?".into()),
            kind: EntryKind::CellExec {
                cell_id,
                language: "python".into(),
                code: code.clone(),
                envelope: Box::new(envelope),
            },
        };
        let xml = render_entry(&render_only);
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
            content: xml,
            is_error,
            doom_key: doom_for_action,
            entry_id: Some(entry_id),
        })
    };

    run_gated(state, req, doom, action).await
}

// --- script_run ---------------------------------------------------------

/// Hard upper bound (2 hours) on `script_run` timeout. Per-call
/// `timeout_s` and the user's `agent.script_timeout_s` default both
/// clamp against this — there's no path to disable it from config.
const SCRIPT_MAX_TIMEOUT_S: u32 = 7200;

pub(super) async fn run_script_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<ScriptRunInput>(input, "script_run") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "script_run::?".into())),
    };
    let doom = doom_key_script(&parsed.path, &parsed.args);

    // Reject non-`.py` early so the agent gets a clear refusal even if
    // path resolution would also fail.
    if !parsed.path.ends_with(".py") {
        return Ok(ToolOutcome::err(
            ToolError::NotPython {
                path: parsed.path.clone(),
            },
            doom,
        ));
    }
    // Canonicalise inside the workspace and require the file to exist.
    let root = state.workspace().root().to_path_buf();
    let path_abs = match canonicalize_within(&root, std::path::Path::new(&parsed.path)) {
        Ok(p) => p,
        Err(e) => {
            return Ok(ToolOutcome::err(classify_file_err("script_run", e), doom));
        }
    };
    if !path_abs.is_file() {
        return Ok(ToolOutcome::err(
            ToolError::NotFound {
                path: parsed.path.clone(),
            },
            doom,
        ));
    }
    let path_relative = crate::files::paths::relative_display(&root, &path_abs);

    let timeout_s = parsed
        .timeout_s
        .unwrap_or_else(|| state.config().agent.script_timeout_s())
        .clamp(1, SCRIPT_MAX_TIMEOUT_S);
    let timeout = std::time::Duration::from_secs(timeout_s as u64);

    let req = PermissionRequest {
        tool: "script_run".into(),
        scope: path_relative.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
        ..Default::default()
    };

    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let args = parsed.args.clone();
    let path_rel = path_relative.clone();
    let action = move || async move {
        if !state_for_action.try_acquire_cell() {
            return Ok(ToolOutcome::err(ToolError::KernelBusy, doom_for_action));
        }
        let result = state_for_action
            .script_run(path_abs, path_rel.clone(), args.clone(), timeout)
            .await;
        state_for_action.release_cell();

        let (envelope, entry_id) = match result {
            Ok(Some(r)) => (r.envelope, r.entry_id),
            Ok(None) => return Ok(ToolOutcome::err(ToolError::ScriptGone, doom_for_action)),
            Err(e) => {
                return Ok(ToolOutcome::err(
                    ToolError::ExecutionFailed {
                        stage: "script_run",
                        message: format!("{e:#}"),
                    },
                    doom_for_action,
                ))
            }
        };
        let is_error = !matches!(envelope.status, ScriptStatus::Ok);
        // Build a render-only Entry mirroring the on-disk one so the
        // model sees the same XML the journal carries.
        let render_only = Entry {
            id: entry_id.clone(),
            ts: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| "?".into()),
            kind: EntryKind::ScriptExec {
                script_id: entry_id.clone(),
                path: path_rel,
                args: args.clone(),
                envelope: Box::new(envelope),
            },
        };
        let xml = render_entry(&render_only);
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
            content: xml,
            is_error,
            doom_key: doom_for_action,
            entry_id: Some(entry_id),
        })
    };

    run_gated(state, req, doom, action).await
}

fn doom_key_script(path: &str, args: &[String]) -> String {
    format!("script_run::{}::{}", path, args.join(" "))
}

fn doom_key_cell(code: &str) -> String {
    format!("cell_run::{}", code.trim())
}
