//! Tool definitions and dispatch.
//!
//! v0 ships exactly one tool: `cell_run`. The dispatcher takes the model's
//! tool_use input, validates it, calls SessionHandle::cell_run, and returns
//! a string suitable for the user/tool_result message (the rendered
//! `<cell_exec>` XML).

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use ulid::Ulid;

use crate::agent::provider::ToolSpec;
use crate::core::session::PermissionOutcome;
use crate::core::SessionHandle;
use crate::files::{create, delete, edit, glob, grep, movefile, read};
use crate::fs::notebook::{CellStatus, Entry, EntryKind};
use crate::fs::render::{render_entry, render_glob, render_grep, render_read};
use crate::permissions::PermissionRequest;

pub fn registry() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "cell_run".into(),
            description: "Run a Python cell in the user's notebook session. The kernel is persistent: variables and imports survive across calls. Returns stdout, stderr, the value of the last expression (preview + structured introspection), and the cell's duration. Set require_approval=true if you want the user to confirm this specific cell before running.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Python source code to execute. Multi-line allowed. The last expression's value, if any, is returned as the cell result."
                    },
                    "require_approval": {
                        "type": "boolean",
                        "description": "If true, force a user-approval prompt before running, even when the autonomy level would otherwise allow this call. Use for large/structural changes or when you are uncertain about user intent."
                    },
                    "rationale": {
                        "type": "string",
                        "description": "Short one-line reason for running this cell. Shown to the user in approval prompts and in the activity log."
                    }
                },
                "required": ["code"]
            }),
        },
        ToolSpec {
            name: "read".into(),
            description: "Read a file from the workspace. Returns up to 64 KB by default; pass `range` to fetch a slice. ALWAYS use this before editing a file: file_edit refuses to modify files you have not read in this session (or that have changed since you read them).".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path to read."
                    },
                    "range": {
                        "type": "object",
                        "description": "Optional 1-indexed inclusive line range.",
                        "properties": {
                            "start": {"type": "integer"},
                            "end": {"type": "integer"}
                        },
                        "required": ["start", "end"]
                    }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "glob".into(),
            description: "List files in the workspace matching a glob pattern. Supports `*` (anything except `/`), `**` (anything), and `?` (one character). Respects .gitignore and skips .git/, target/, node_modules/, .venv/, etc.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern, e.g. `src/**/*.py` or `*.md`."
                    }
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "file_create".into(),
            description: "Create a new file in the workspace. Refuses if the file already exists (use file_edit instead). The path must be inside the writable allow-list (src/**, experiments/**, tests/**, data/README.md, pyproject.toml, .gitignore, notebooks/<session>/**). Pre-create snapshot is recorded so the action is reversible. Set require_approval=true for large/structural creations.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative target path."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full content of the new file."
                    },
                    "rationale": {
                        "type": "string",
                        "description": "Short one-line reason for creating this file."
                    },
                    "require_approval": {
                        "type": "boolean",
                        "description": "If true, force a user prompt before writing."
                    }
                },
                "required": ["path", "content", "rationale"]
            }),
        },
        ToolSpec {
            name: "file_delete".into(),
            description: "Delete a file in the workspace. Dangerous at L2 (always prompts). The file must be in the writable allow-list and must have been `read` first (so the snapshot stores its pre-state for revert). Set require_approval=true on top to force a prompt at L3 too.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path to delete."
                    },
                    "rationale": {
                        "type": "string",
                        "description": "Short one-line reason for removing this file."
                    },
                    "require_approval": {
                        "type": "boolean",
                        "description": "If true, force a user prompt even at L3."
                    }
                },
                "required": ["path", "rationale"]
            }),
        },
        ToolSpec {
            name: "file_move".into(),
            description: "Move (rename) a file inside the workspace. Both source and destination must be in the writable allow-list; the destination must not exist; the source must have been `read`. Two snapshots are stored (pre-delete on source, pre-create on destination) for revert.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "from": {
                        "type": "string",
                        "description": "Workspace-relative source path."
                    },
                    "to": {
                        "type": "string",
                        "description": "Workspace-relative destination path."
                    },
                    "rationale": {
                        "type": "string",
                        "description": "Short one-line reason for moving."
                    },
                    "require_approval": {
                        "type": "boolean",
                        "description": "If true, force a user prompt before applying."
                    }
                },
                "required": ["from", "to", "rationale"]
            }),
        },
        ToolSpec {
            name: "file_edit".into(),
            description: "Replace an exact substring in an existing workspace file. The `old_string` MUST appear exactly once (whitespace/indentation included); ambiguous matches error so you can provide more context. ALWAYS `read` the file first — file_edit refuses to modify files that are not in the read-cache or that have changed since you read them. Pre-edit snapshot is taken for revert. Set require_approval=true for risky edits.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path to edit."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "Exact substring to find. Must be unique in the file."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replacement string. Must differ from old_string."
                    },
                    "rationale": {
                        "type": "string",
                        "description": "Short one-line reason for this edit."
                    },
                    "require_approval": {
                        "type": "boolean",
                        "description": "If true, force a user prompt before applying."
                    }
                },
                "required": ["path", "old_string", "new_string", "rationale"]
            }),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Regex search across the workspace. Returns file paths, line numbers, and matched lines. Capped at 200 matches. Use to find symbols, imports, or strings before reading whole files.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Rust regex (https://docs.rs/regex syntax). e.g. `fn\\s+main`."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional workspace-relative file or directory to scope the search."
                    }
                },
                "required": ["pattern"]
            }),
        },
    ]
}

#[derive(Debug, Deserialize)]
struct CellRunInput {
    code: String,
    #[serde(default)]
    require_approval: bool,
    #[serde(default)]
    rationale: Option<String>,
}

/// Outcome of a tool dispatch. The `content` is what we send back as the
/// tool_result content; `is_error` flags it for the provider.
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// Canonical key for doom-loop detection: tool name + normalized args.
    pub doom_key: String,
    /// Notebook entry id the tool wrote (if any). For tools whose entry
    /// stores summary metadata (read/glob/grep), the run loop attaches a
    /// `ToolCallTrace` keyed by this id so subsequent iterations can
    /// rehydrate the original tool_use + tool_result pair from memory.
    pub entry_id: Option<String>,
}

pub async fn dispatch(
    state: &SessionHandle,
    name: &str,
    input: serde_json::Value,
) -> Result<ToolOutcome> {
    match name {
        "cell_run" => run_cell_tool(state, input).await,
        "read" => run_read_tool(state, input).await,
        "glob" => run_glob_tool(state, input).await,
        "grep" => run_grep_tool(state, input).await,
        "file_create" => run_create_tool(state, input).await,
        "file_edit" => run_edit_tool(state, input).await,
        "file_delete" => run_delete_tool(state, input).await,
        "file_move" => run_move_tool(state, input).await,
        other => Err(anyhow!("unknown tool: {other}")),
    }
}

async fn run_cell_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: CellRunInput =
        serde_json::from_value(input.clone()).context("cell_run requires a `code` string")?;

    let req = PermissionRequest {
        tool: "cell_run".into(),
        scope: "*".into(),
        rationale: parsed.rationale.clone(),
        require_approval: parsed.require_approval,
    };
    let code = parsed.code.clone();

    let state_for_action = state.clone();
    let action = move || async move {
        let cell_id = Ulid::new().to_string();
        // The agent uses its own concurrency model; ensure we don't trip
        // the session-wide cell flight flag. We hold/release it for the
        // duration.
        if !state_for_action.try_acquire_cell() {
            return Ok(ToolOutcome {
                content: "<error>another cell is already running in this session</error>".into(),
                is_error: true,
                doom_key: doom_key(&code),
                entry_id: None,
            });
        }
        let outcome = state_for_action
            .cell_run(cell_id.clone(), "python".into(), code.clone())
            .await;
        state_for_action.release_cell();

        let envelope = match outcome {
            Ok(Some(env)) => env,
            Ok(None) => {
                return Ok(ToolOutcome {
                    content: "<error>kernel exited before cell completion</error>".into(),
                    is_error: true,
                    doom_key: doom_key(&code),
                    entry_id: None,
                });
            }
            Err(e) => {
                return Ok(ToolOutcome {
                    content: format!("<error>cell_run failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom_key(&code),
                    entry_id: None,
                });
            }
        };

        let is_error = matches!(envelope.status, CellStatus::Error | CellStatus::Aborted);

        let entry = Entry {
            id: cell_id.clone(),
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
        let xml = render_entry(&entry);
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
            content: xml,
            is_error,
            doom_key: doom_key(&code),
            entry_id: None,
        })
    };

    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(outcome) => Ok(outcome),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>cell_run blocked: {reason}</denied>"),
            is_error: true,
            doom_key: doom_key(&parsed.code),
            entry_id: None,
        }),
    }
}

// --- read ---------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ReadInput {
    path: String,
    #[serde(default)]
    range: Option<ReadRangeInput>,
}

#[derive(Debug, Deserialize)]
struct ReadRangeInput {
    start: usize,
    end: usize,
}

async fn run_read_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: ReadInput =
        serde_json::from_value(input).context("read requires a `path` string")?;
    let range = parsed.range.as_ref().map(|r| read::ReadRange {
        start: r.start,
        end: r.end,
    });
    let doom = format!(
        "read::{}::{}",
        parsed.path,
        parsed
            .range
            .as_ref()
            .map(|r| format!("{}-{}", r.start, r.end))
            .unwrap_or_default()
    );

    let req = PermissionRequest {
        tool: "read".into(),
        scope: parsed.path.clone(),
        rationale: None,
        require_approval: false,
    };
    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let cache = state_for_action.read_cache().clone();
        let result = match read::execute(&root, &cache, &path, range.clone()) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>read failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let xml = render_read(&result);
        let (range_start, range_end) = match &range {
            Some(r) => (Some(r.start), Some(r.end)),
            None => (None, None),
        };
        let entry = state_for_action
            .append(EntryKind::FileRead {
                path: result.path_relative.clone(),
                range_start,
                range_end,
                total_lines: result.total_lines,
                returned_lines: result.returned_lines,
                truncated: result.truncated,
            })
            .await
            .ok();
        Ok(ToolOutcome {
            content: xml,
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>read blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("read::{}", parsed.path),
            entry_id: None,
        }),
    }
}

// --- glob ---------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct GlobInput {
    pattern: String,
}

async fn run_glob_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: GlobInput =
        serde_json::from_value(input).context("glob requires a `pattern` string")?;
    let doom = format!("glob::{}", parsed.pattern);
    let req = PermissionRequest {
        tool: "glob".into(),
        scope: parsed.pattern.clone(),
        rationale: None,
        require_approval: false,
    };
    let state_for_action = state.clone();
    let pattern = parsed.pattern.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let result = match glob::execute(&root, &pattern) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>glob failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let entry = state_for_action
            .append(EntryKind::Glob {
                pattern: result.pattern.clone(),
                matches: result.matches.len(),
                truncated: result.truncated,
            })
            .await
            .ok();
        Ok(ToolOutcome {
            content: render_glob(&result),
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>glob blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("glob::{}", parsed.pattern),
            entry_id: None,
        }),
    }
}

// --- grep ---------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct GrepInput {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

async fn run_grep_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: GrepInput =
        serde_json::from_value(input).context("grep requires a `pattern` string")?;
    let doom = format!(
        "grep::{}::{}",
        parsed.pattern,
        parsed.path.as_deref().unwrap_or("")
    );
    let req = PermissionRequest {
        tool: "grep".into(),
        scope: parsed.path.clone().unwrap_or_else(|| "*".into()),
        rationale: None,
        require_approval: false,
    };
    let state_for_action = state.clone();
    let pattern = parsed.pattern.clone();
    let scope_path = parsed.path.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let result = match grep::execute(&root, &pattern, scope_path.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>grep failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let entry = state_for_action
            .append(EntryKind::Grep {
                pattern: result.pattern.clone(),
                path: scope_path.clone(),
                matches: result.matches.len(),
                truncated: result.truncated,
            })
            .await
            .ok();
        Ok(ToolOutcome {
            content: render_grep(&result),
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>grep blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("grep::{}", parsed.pattern),
            entry_id: None,
        }),
    }
}

// --- file_create --------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CreateInput {
    path: String,
    content: String,
    rationale: String,
    #[serde(default)]
    require_approval: bool,
}

async fn run_create_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: CreateInput = serde_json::from_value(input)
        .context("file_create requires path, content, rationale strings")?;
    let doom = format!("file_create::{}", parsed.path);

    let req = PermissionRequest {
        tool: "file_create".into(),
        scope: parsed.path.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
    };

    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let content = parsed.content.clone();
    let rationale = parsed.rationale.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let snapshots = state_for_action.snapshots().clone();
        let session = state_for_action.session_id().clone();
        let result = match create::execute(&root, &session, &snapshots, &path, &content) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>file_create failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let entry = state_for_action
            .append(EntryKind::FileCreated {
                path: result.path_relative.clone(),
                bytes_written: result.bytes_written,
                snapshot_step: result.snapshot_step.clone(),
                lines_added: result.lines_added,
                rationale: Some(rationale.clone()),
            })
            .await
            .ok();
        if let Some(e) = entry.as_ref() {
            snapshots.attach_entry_id(&result.snapshot_step, &e.id).ok();
        }
        let xml = format!(
            "<file_created path=\"{}\" bytes=\"{}\" snapshot=\"{}\"/>",
            xml_escape(&result.path_relative),
            result.bytes_written,
            xml_escape(&result.snapshot_step),
        );
        Ok(ToolOutcome {
            content: xml,
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>file_create blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("file_create::{}", parsed.path),
            entry_id: None,
        }),
    }
}

// --- file_edit ----------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EditInput {
    path: String,
    old_string: String,
    new_string: String,
    rationale: String,
    #[serde(default)]
    require_approval: bool,
}

async fn run_edit_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: EditInput = serde_json::from_value(input)
        .context("file_edit requires path, old_string, new_string, rationale")?;
    let doom = format!("file_edit::{}::{}", parsed.path, parsed.old_string);

    let req = PermissionRequest {
        tool: "file_edit".into(),
        scope: parsed.path.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
    };

    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let old_string = parsed.old_string.clone();
    let new_string = parsed.new_string.clone();
    let rationale = parsed.rationale.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let session = state_for_action.session_id().clone();
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let result = match edit::execute(
            &root,
            &session,
            &snapshots,
            &cache,
            &path,
            &old_string,
            &new_string,
        ) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>file_edit failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let entry = state_for_action
            .append(EntryKind::FileEdited {
                path: result.path_relative.clone(),
                bytes_before: result.bytes_before,
                bytes_after: result.bytes_after,
                snapshot_step: result.snapshot_step.clone(),
                lines_added: result.lines_added,
                lines_removed: result.lines_removed,
                rationale: Some(rationale.clone()),
            })
            .await
            .ok();
        if let Some(e) = entry.as_ref() {
            snapshots.attach_entry_id(&result.snapshot_step, &e.id).ok();
        }
        let xml = format!(
            "<file_edited path=\"{}\" bytes_before=\"{}\" bytes_after=\"{}\" snapshot=\"{}\"/>",
            xml_escape(&result.path_relative),
            result.bytes_before,
            result.bytes_after,
            xml_escape(&result.snapshot_step),
        );
        Ok(ToolOutcome {
            content: xml,
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>file_edit blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("file_edit::{}", parsed.path),
            entry_id: None,
        }),
    }
}

// --- file_delete --------------------------------------------------------

#[derive(Debug, Deserialize)]
struct DeleteInput {
    path: String,
    rationale: String,
    #[serde(default)]
    require_approval: bool,
}

async fn run_delete_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: DeleteInput =
        serde_json::from_value(input).context("file_delete requires path + rationale")?;
    let doom = format!("file_delete::{}", parsed.path);

    let req = PermissionRequest {
        tool: "file_delete".into(),
        scope: parsed.path.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
    };

    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let rationale = parsed.rationale.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let session = state_for_action.session_id().clone();
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let result = match delete::execute(&root, &session, &snapshots, &cache, &path) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>file_delete failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let entry = state_for_action
            .append(EntryKind::FileDeleted {
                path: result.path_relative.clone(),
                bytes_removed: result.bytes_removed,
                snapshot_step: result.snapshot_step.clone(),
                lines_removed: result.lines_removed,
                rationale: Some(rationale.clone()),
            })
            .await
            .ok();
        if let Some(e) = entry.as_ref() {
            snapshots.attach_entry_id(&result.snapshot_step, &e.id).ok();
        }
        let xml = format!(
            "<file_deleted path=\"{}\" bytes=\"{}\" snapshot=\"{}\"/>",
            xml_escape(&result.path_relative),
            result.bytes_removed,
            xml_escape(&result.snapshot_step),
        );
        Ok(ToolOutcome {
            content: xml,
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>file_delete blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("file_delete::{}", parsed.path),
            entry_id: None,
        }),
    }
}

// --- file_move ----------------------------------------------------------

#[derive(Debug, Deserialize)]
struct MoveInput {
    from: String,
    to: String,
    rationale: String,
    #[serde(default)]
    require_approval: bool,
}

async fn run_move_tool(state: &SessionHandle, input: serde_json::Value) -> Result<ToolOutcome> {
    let parsed: MoveInput =
        serde_json::from_value(input).context("file_move requires from, to, rationale")?;
    let doom = format!("file_move::{}::{}", parsed.from, parsed.to);

    let req = PermissionRequest {
        tool: "file_move".into(),
        scope: format!("{} -> {}", parsed.from, parsed.to),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
    };

    let state_for_action = state.clone();
    let from = parsed.from.clone();
    let to = parsed.to.clone();
    let rationale = parsed.rationale.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let session = state_for_action.session_id().clone();
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let result = match movefile::execute(&root, &session, &snapshots, &cache, &from, &to) {
            Ok(r) => r,
            Err(e) => {
                return Ok::<ToolOutcome, anyhow::Error>(ToolOutcome {
                    content: format!("<error>file_move failed: {e}</error>"),
                    is_error: true,
                    doom_key: doom.clone(),
                    entry_id: None,
                });
            }
        };
        let entry = state_for_action
            .append(EntryKind::FileMoved {
                from: result.from.clone(),
                to: result.to.clone(),
                bytes: result.bytes,
                snapshot_step: result.snapshot_step.clone(),
                dest_snapshot_step: result.dest_snapshot_step.clone(),
                rationale: Some(rationale.clone()),
            })
            .await
            .ok();
        if let Some(e) = entry.as_ref() {
            snapshots.attach_entry_id(&result.snapshot_step, &e.id).ok();
            snapshots
                .attach_entry_id(&result.dest_snapshot_step, &e.id)
                .ok();
        }
        let xml = format!(
            "<file_moved from=\"{}\" to=\"{}\" bytes=\"{}\" snapshot=\"{}\" dest_snapshot=\"{}\"/>",
            xml_escape(&result.from),
            xml_escape(&result.to),
            result.bytes,
            xml_escape(&result.snapshot_step),
            xml_escape(&result.dest_snapshot_step),
        );
        Ok(ToolOutcome {
            content: xml,
            is_error: false,
            doom_key: doom.clone(),
            entry_id: entry.map(|e| e.id),
        })
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome {
            content: format!("<denied>file_move blocked: {reason}</denied>"),
            is_error: true,
            doom_key: format!("file_move::{}::{}", parsed.from, parsed.to),
            entry_id: None,
        }),
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Normalize tool args into a stable string for doom-loop detection.
fn doom_key(code: &str) -> String {
    format!("cell_run::{}", code.trim())
}
