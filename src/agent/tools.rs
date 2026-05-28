//! Tool definitions and dispatch.
//!
//! v0 ships eight tools (cell_run + read/glob/grep + file_create/edit/delete/move).
//! Each tool's input is a strongly-typed struct that derives `JsonSchema`,
//! so the wire schema sent to Anthropic stays in lockstep with what the
//! dispatcher actually parses. Each tool returns a `ToolResultPayload`
//! (success XML + entry id) or a typed `ToolError`; the dispatcher renders
//! both into the XML the model sees and sets `is_error` accordingly.

use anyhow::Result;
use schemars::gen::SchemaSettings;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use ulid::Ulid;

use crate::agent::provider::ToolSpec;
use crate::core::session::PermissionOutcome;
use crate::core::SessionHandle;
use crate::files::paths::canonicalize_within;
use crate::files::{create, delete, edit, glob, grep, movefile, read};
use crate::fs::journal::{CellStatus, Entry, EntryKind, ScriptStatus};
use crate::fs::render::{render_entry, render_glob, render_grep, render_read};
use crate::permissions::PermissionRequest;

// --- input schemas ------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
struct CellRunInput {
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
struct ScriptRunInput {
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

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadInput {
    /// Workspace-relative path to read.
    path: String,
    /// Optional 1-indexed inclusive line range.
    #[serde(default)]
    range: Option<ReadRangeInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadRangeInput {
    start: usize,
    end: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GlobInput {
    /// Glob pattern, e.g. `src/**/*.py` or `*.md`. Supports `*`, `**`, `?`.
    pattern: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GrepInput {
    /// Rust regex (https://docs.rs/regex syntax), e.g. `fn\\s+main`.
    pattern: String,
    /// Optional workspace-relative file or directory to scope the search.
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateInput {
    /// Workspace-relative target path.
    path: String,
    /// Full content of the new file.
    content: String,
    /// Short one-line reason for creating this file.
    rationale: String,
    /// If true, force a user prompt before writing.
    #[serde(default)]
    require_approval: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditInput {
    /// Workspace-relative path to edit.
    path: String,
    /// Exact substring to find. Must be unique in the file.
    old_string: String,
    /// Replacement string. Must differ from old_string.
    new_string: String,
    /// Short one-line reason for this edit.
    rationale: String,
    /// If true, force a user prompt before applying.
    #[serde(default)]
    require_approval: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DeleteInput {
    /// Workspace-relative path to delete.
    path: String,
    /// Short one-line reason for removing this file.
    rationale: String,
    /// If true, force a user prompt even at L3.
    #[serde(default)]
    require_approval: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MoveInput {
    /// Workspace-relative source path.
    from: String,
    /// Workspace-relative destination path.
    to: String,
    /// Short one-line reason for moving.
    rationale: String,
    /// If true, force a user prompt before applying.
    #[serde(default)]
    require_approval: bool,
}

// --- registry -----------------------------------------------------------

/// Build the Anthropic-compatible tool registry from the typed input structs.
pub fn registry() -> Vec<ToolSpec> {
    vec![
        crate::agent::plan_tool::spec(),
        crate::agent::backlog_tool::spec(),
        ToolSpec {
            name: "cell_run".into(),
            description: "Run a Python cell in the user's Python session. The kernel is persistent: variables and imports survive across calls. Returns stdout, stderr, the value of the last expression (preview + structured introspection), and the cell's duration. Set require_approval=true if you want the user to confirm this specific cell before running.".into(),
            input_schema: schema::<CellRunInput>(),
        },
        ToolSpec {
            name: "script_run".into(),
            description: "Run a standalone Python script (`python <path> [args…]`) as a fresh subprocess in the workspace venv. Use this for any `.py` file on disk — training runs, batch jobs, anything you'd type in a terminal. The script gets its own clean process (no kernel namespace pollution), streams output live, and the daemon caps + truncates large stdout/stderr automatically. Prefer this over `cell_run` + `subprocess.run`. Use `cell_run` only for Python you are typing in this turn that should share state with the kernel. Required: `path` (workspace-relative `.py`), `rationale`. Optional: `args`, `timeout_s` (default 600, max 7200).".into(),
            input_schema: schema::<ScriptRunInput>(),
        },
        ToolSpec {
            name: "read".into(),
            description: "Read a file from the workspace. Returns up to 64 KB by default; pass `range` to fetch a slice. ALWAYS use this before editing a file: file_edit refuses to modify files you have not read in this session (or that have changed since you read them).\n\nDo NOT use this to access `backlog.md` — call the `backlog` tool with `op=\"read\"` instead, which returns structured items with ids. The plain file is the durable record for the user; the tool is your interface.".into(),
            input_schema: schema::<ReadInput>(),
        },
        ToolSpec {
            name: "glob".into(),
            description: "List files in the workspace matching a glob pattern. Supports `*` (anything except `/`), `**` (anything), and `?` (one character). Respects .gitignore and skips .git/, target/, node_modules/, .venv/, etc.".into(),
            input_schema: schema::<GlobInput>(),
        },
        ToolSpec {
            name: "file_create".into(),
            description: "Create a new file in the workspace. Refuses if the file already exists (use file_edit instead). The path must be inside the writable allow-list (src/**, experiments/**, tests/**, data/README.md, pyproject.toml, .gitignore). Pre-create snapshot is recorded so the action is reversible. Set require_approval=true for large/structural creations.".into(),
            input_schema: schema::<CreateInput>(),
        },
        ToolSpec {
            name: "file_delete".into(),
            description: "Delete a file in the workspace. Dangerous at L2 (always prompts). The file must be in the writable allow-list and must have been `read` first (so the snapshot stores its pre-state for revert). Set require_approval=true on top to force a prompt at L3 too.".into(),
            input_schema: schema::<DeleteInput>(),
        },
        ToolSpec {
            name: "file_move".into(),
            description: "Move (rename) a file inside the workspace. Both source and destination must be in the writable allow-list; the destination must not exist; the source must have been `read`. Two snapshots are stored (pre-delete on source, pre-create on destination) for revert.".into(),
            input_schema: schema::<MoveInput>(),
        },
        ToolSpec {
            name: "file_edit".into(),
            description: "Replace an exact substring in an existing workspace file. The `old_string` MUST appear exactly once (whitespace/indentation included); ambiguous matches error so you can provide more context. ALWAYS `read` the file first — file_edit refuses to modify files that are not in the read-cache or that have changed since you read them. Pre-edit snapshot is taken for revert. Set require_approval=true for risky edits.".into(),
            input_schema: schema::<EditInput>(),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Regex search across the workspace. Returns file paths, line numbers, and matched lines. Capped at 200 matches. Use to find symbols, imports, or strings before reading whole files.".into(),
            input_schema: schema::<GrepInput>(),
        },
    ]
}

/// Generate an Anthropic-compatible JSON Schema from a typed input struct.
///
/// `schemars` defaults to emitting `$schema`, `title`, and a `definitions`
/// section with `$ref` indirection for nested structs. The Anthropic tool
/// API wants a single self-contained object, so we ask schemars to inline
/// subschemas and then strip the cosmetic top-level keys.
///
/// Anthropic also requires every tool's input schema to declare
/// `type: "object"` at the root, even when the body is a `oneOf` /
/// `anyOf` / `allOf` discriminated union (schemars emits those for
/// `#[serde(tag = "...")]` enums without a top-level `type` field).
/// We post-process to force the missing `type` in.
pub(crate) fn schema<T: JsonSchema>() -> Value {
    let settings = SchemaSettings::draft07().with(|s| {
        s.inline_subschemas = true;
    });
    let generator = settings.into_generator();
    let schema = generator.into_root_schema_for::<T>();
    let mut v = serde_json::to_value(schema).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
        obj.remove("definitions");
        if !obj.contains_key("type") {
            obj.insert("type".into(), Value::String("object".into()));
        }
    }
    v
}

// --- typed errors -------------------------------------------------------

/// Typed tool errors. Each variant becomes a `<tool_error type="..."/>`
/// envelope in the agent's tool_result. The model is taught (via system
/// prompt) that these are discriminable and what each one means.
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid tool input: {message}")]
    BadInput { message: String },

    #[error("permission denied: {reason}")]
    PermissionDenied { reason: String },

    #[error("kernel exited before cell completion")]
    KernelGone,

    #[error("another cell is already running in this session")]
    KernelBusy,

    #[error("script path is not a .py file: {path}")]
    NotPython { path: String },

    #[error("script subprocess supervisor exited before producing a result")]
    ScriptGone,

    #[error("path not in writable allow-list: {path}")]
    PathNotAllowed { path: String },

    #[error("path is on the read block-list: {path}")]
    PathBlocked { path: String },

    #[error("path does not exist: {path}")]
    NotFound { path: String },

    #[error("path already exists: {path}")]
    AlreadyExists { path: String },

    #[error("path is not a regular file: {path}")]
    NotRegular { path: String },

    #[error("you must read {path} before editing it")]
    NotReadFirst { path: String },

    #[error("file {path} changed since you last read it; re-read before editing")]
    StaleRead { path: String },

    #[error("old_string is ambiguous: {detail}")]
    Ambiguous { detail: String },

    #[error("no match for old_string in {path}")]
    NoMatch { path: String },

    #[error("old_string and new_string must differ")]
    EmptyEdit,

    #[error("{stage} failed: {message}")]
    ExecutionFailed {
        stage: &'static str,
        message: String,
    },

    #[error("a plan is required first: call plan(op='set', goal, steps[]) before {tool}")]
    PlanRequired { tool: String },

    #[error("plan.md was modified externally; re-read the plan in the next turn")]
    PlanStale,

    #[error("plan has no step {step_id}")]
    UnknownStep { step_id: String },

    #[error("invalid plan transition: {message}")]
    InvalidPlanTransition { message: String },

    #[error("no active plan; call plan(op='set', ...) first")]
    NoActivePlan,
}

impl ToolError {
    /// Stable kebab-case discriminator surfaced to the agent.
    fn type_str(&self) -> &'static str {
        match self {
            ToolError::BadInput { .. } => "bad-input",
            ToolError::PermissionDenied { .. } => "permission-denied",
            ToolError::KernelGone => "kernel-gone",
            ToolError::KernelBusy => "kernel-busy",
            ToolError::NotPython { .. } => "not-python",
            ToolError::ScriptGone => "script-gone",
            ToolError::PathNotAllowed { .. } => "path-not-allowed",
            ToolError::PathBlocked { .. } => "path-blocked",
            ToolError::NotFound { .. } => "not-found",
            ToolError::AlreadyExists { .. } => "already-exists",
            ToolError::NotRegular { .. } => "not-regular",
            ToolError::NotReadFirst { .. } => "not-read-first",
            ToolError::StaleRead { .. } => "stale-read",
            ToolError::Ambiguous { .. } => "ambiguous",
            ToolError::NoMatch { .. } => "no-match",
            ToolError::EmptyEdit => "empty-edit",
            ToolError::ExecutionFailed { .. } => "execution-failed",
            ToolError::PlanRequired { .. } => "plan-required",
            ToolError::PlanStale => "plan-stale",
            ToolError::UnknownStep { .. } => "unknown-step",
            ToolError::InvalidPlanTransition { .. } => "invalid-plan-transition",
            ToolError::NoActivePlan => "no-active-plan",
        }
    }

    fn into_xml(self) -> String {
        let ty = self.type_str();
        let msg = self.to_string();
        format!(
            "<tool_error type=\"{}\" message=\"{}\"/>",
            xml_escape(ty),
            xml_escape(&msg),
        )
    }
}

/// Classify an `anyhow::Error` coming out of `src/files/*::execute` into a
/// `ToolError`. Pattern-matches the (stable) strings used by the files
/// modules; anything unrecognised becomes `ExecutionFailed { stage }`.
fn classify_file_err(stage: &'static str, err: anyhow::Error) -> ToolError {
    let msg = format!("{err:#}");
    let m = msg.as_str();

    if m.contains("not in the writable allow-list")
        || m.contains("not inside the writable allow-list")
        || m.contains("outside the workspace")
        || m.contains("escapes the workspace")
        || m.contains("escapes workspace root")
        || m.contains("not allowed")
    {
        return ToolError::PathNotAllowed {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("on the block-list") {
        return ToolError::PathBlocked {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("does not exist") {
        return ToolError::NotFound {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("already exists") {
        return ToolError::AlreadyExists {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("is not a regular file") {
        return ToolError::NotRegular {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("read it first")
        || m.contains("must read")
        || m.contains("not in the read-cache")
        || m.contains("not been read")
    {
        return ToolError::NotReadFirst {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("changed since") || m.contains("stale") || m.contains("modified since you read") {
        return ToolError::StaleRead {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("appears") && m.contains("times") {
        return ToolError::Ambiguous { detail: msg };
    }
    if m.contains("not found in") || m.contains("no match") {
        return ToolError::NoMatch {
            path: extract_path(m).unwrap_or_default(),
        };
    }
    if m.contains("must differ") {
        return ToolError::EmptyEdit;
    }

    ToolError::ExecutionFailed {
        stage,
        message: msg,
    }
}

/// Heuristic extraction of a path token from an error string. Falls back to
/// empty if nothing usable; the agent still gets the full message in the
/// envelope's `message` attribute, so this is best-effort.
fn extract_path(s: &str) -> Option<String> {
    s.split_whitespace()
        .find(|t| t.contains('/') || t.contains('.') || t.contains('\\'))
        .map(|t| {
            t.trim_matches(|c: char| {
                !c.is_alphanumeric() && c != '/' && c != '.' && c != '_' && c != '-'
            })
            .to_string()
        })
        .filter(|t| !t.is_empty())
}

// --- outcome ------------------------------------------------------------

/// Outcome of a tool dispatch.
pub struct ToolOutcome {
    /// XML rendered for the model's `tool_result` content.
    pub content: String,
    /// True if the rendered XML is an error (so the provider can flag
    /// `tool_result.is_error`).
    pub is_error: bool,
    /// Canonical key for doom-loop detection: tool name + normalized args.
    pub doom_key: String,
    /// Journal entry id the tool wrote (if any).
    pub entry_id: Option<String>,
}

impl ToolOutcome {
    pub(crate) fn ok(content: String, doom_key: String, entry_id: Option<String>) -> Self {
        Self {
            content,
            is_error: false,
            doom_key,
            entry_id,
        }
    }
    pub(crate) fn err(err: ToolError, doom_key: String) -> Self {
        Self {
            content: err.into_xml(),
            is_error: true,
            doom_key,
            entry_id: None,
        }
    }
}

// --- dispatch -----------------------------------------------------------

pub async fn dispatch(state: &SessionHandle, name: &str, input: Value) -> Result<ToolOutcome> {
    // Clone the input so we can fall back to a generic audit row if
    // a typed dispatcher returned without attaching a journal entry
    // (parse error, filesystem error, append failure, permission
    // denial — none of which currently write a typed row). Without
    // this, `run_agent_inner` trips its `debug_assert` on
    // `entry_id.is_none()` and the agent task panics mid-turn.
    let raw_input = input.clone();
    let mut outcome = match name {
        "plan" => crate::agent::plan_tool::dispatch(state, input).await?,
        "backlog" => crate::agent::backlog_tool::dispatch(state, input).await?,
        "cell_run" => run_cell_tool(state, input).await?,
        "script_run" => run_script_tool(state, input).await?,
        "read" => run_read_tool(state, input).await?,
        "glob" => run_glob_tool(state, input).await?,
        "grep" => run_grep_tool(state, input).await?,
        "file_create" => run_create_tool(state, input).await?,
        "file_edit" => run_edit_tool(state, input).await?,
        "file_delete" => run_delete_tool(state, input).await?,
        "file_move" => run_move_tool(state, input).await?,
        // Unknown-tool catch-all. The model invented a tool name we
        // don't know — typo, hallucinated capability, etc. Return an
        // error to the model so it can recover. The shared
        // entry-id-fallback below writes the audit row.
        other => ToolOutcome::err(
            ToolError::BadInput {
                message: format!("unknown tool: {other}"),
            },
            format!("{other}::{raw_input}"),
        ),
    };
    if outcome.entry_id.is_none() {
        // Audit invariant (see `design/22-turn-budget.md`): every
        // dispatched tool produces exactly one primary journal
        // entry. Typed dispatchers attach their own typed rows
        // (`FileRead`, `Glob`, `CellExec`, …) on the happy path;
        // when they short-circuit (bad input, fs error, permission
        // denied, append failure) they hand back an entry-less
        // outcome and we land here. Write a generic `ToolCall` row
        // so the dispatch is still auditable, and attach its id.
        let result_json = if outcome.is_error {
            serde_json::json!({ "error": outcome.content })
        } else {
            serde_json::json!({ "content": outcome.content })
        };
        let entry = state
            .append(EntryKind::ToolCall {
                tool: name.to_string(),
                args: raw_input,
                result: Some(result_json),
            })
            .await
            .ok();
        outcome.entry_id = entry.map(|e| e.id);
    }
    Ok(outcome)
}

fn parse<T: for<'de> Deserialize<'de>>(input: Value, tool: &str) -> Result<T, ToolError> {
    serde_json::from_value::<T>(input).map_err(|e| ToolError::BadInput {
        message: format!("{tool}: {e}"),
    })
}

/// Trigger-rule enforcement: write tools require an active plan.
///
/// "Active" means `plan.md` exists and contains at least one step. The
/// other half of the trigger rule (multi-cell, ML loop) is taught via
/// the system prompt; mechanical enforcement is limited to writes
/// because they are the only place a plan-less mistake is destructive.
fn require_active_plan(state: &SessionHandle, tool: &str, doom: &str) -> Option<ToolOutcome> {
    match state.plan_store().current() {
        Ok((plan, _)) if !plan.steps.is_empty() => None,
        _ => Some(ToolOutcome::err(
            ToolError::PlanRequired { tool: tool.into() },
            doom.into(),
        )),
    }
}

// --- cell_run -----------------------------------------------------------

async fn run_cell_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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

    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            doom,
        )),
    }
}

// --- script_run ---------------------------------------------------------

const SCRIPT_DEFAULT_TIMEOUT_S: u32 = 600;
const SCRIPT_MAX_TIMEOUT_S: u32 = 7200;

async fn run_script_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
        .unwrap_or(SCRIPT_DEFAULT_TIMEOUT_S)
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

    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            doom,
        )),
    }
}

fn doom_key_script(path: &str, args: &[String]) -> String {
    format!("script_run::{}::{}", path, args.join(" "))
}

// --- read ---------------------------------------------------------------

async fn run_read_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<ReadInput>(input, "read") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "read::?".into())),
    };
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
        ..Default::default()
    };
    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let cache = state_for_action.read_cache().clone();
        let result = match read::execute(&root, &cache, &path, range.clone()) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("read", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("read::{}", parsed.path),
        )),
    }
}

// --- glob ---------------------------------------------------------------

async fn run_glob_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<GlobInput>(input, "glob") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "glob::?".into())),
    };
    let doom = format!("glob::{}", parsed.pattern);
    let req = PermissionRequest {
        tool: "glob".into(),
        scope: parsed.pattern.clone(),
        rationale: None,
        require_approval: false,
        ..Default::default()
    };
    let state_for_action = state.clone();
    let pattern = parsed.pattern.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let result = match glob::execute(&root, &pattern) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("glob", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            render_glob(&result),
            doom_for_action,
            entry.map(|e| e.id),
        ))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("glob::{}", parsed.pattern),
        )),
    }
}

// --- grep ---------------------------------------------------------------

async fn run_grep_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<GrepInput>(input, "grep") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "grep::?".into())),
    };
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
        ..Default::default()
    };
    let state_for_action = state.clone();
    let pattern = parsed.pattern.clone();
    let scope_path = parsed.path.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let result = match grep::execute(&root, &pattern, scope_path.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("grep", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            render_grep(&result),
            doom_for_action,
            entry.map(|e| e.id),
        ))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("grep::{}", parsed.pattern),
        )),
    }
}

// --- file_create --------------------------------------------------------

async fn run_create_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<CreateInput>(input, "file_create") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "file_create::?".into())),
    };
    let doom = format!("file_create::{}", parsed.path);
    if let Some(o) = require_active_plan(state, "file_create", &doom) {
        return Ok(o);
    }

    let req = PermissionRequest {
        tool: "file_create".into(),
        scope: parsed.path.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
        ..Default::default()
    };

    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let content = parsed.content.clone();
    let rationale = parsed.rationale.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let snapshots = state_for_action.snapshots().clone();
        let session = state_for_action.session_id().clone();
        let result = match create::execute(&root, &session, &snapshots, &path, &content) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("file_create", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("file_create::{}", parsed.path),
        )),
    }
}

// --- file_edit ----------------------------------------------------------

async fn run_edit_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<EditInput>(input, "file_edit") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "file_edit::?".into())),
    };
    let doom = format!("file_edit::{}::{}", parsed.path, parsed.old_string);
    if let Some(o) = require_active_plan(state, "file_edit", &doom) {
        return Ok(o);
    }

    let req = PermissionRequest {
        tool: "file_edit".into(),
        scope: parsed.path.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
        ..Default::default()
    };

    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let old_string = parsed.old_string.clone();
    let new_string = parsed.new_string.clone();
    let rationale = parsed.rationale.clone();
    let doom_for_action = doom.clone();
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
                return Ok(ToolOutcome::err(
                    classify_file_err("file_edit", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("file_edit::{}", parsed.path),
        )),
    }
}

// --- file_delete --------------------------------------------------------

async fn run_delete_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<DeleteInput>(input, "file_delete") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "file_delete::?".into())),
    };
    let doom = format!("file_delete::{}", parsed.path);
    if let Some(o) = require_active_plan(state, "file_delete", &doom) {
        return Ok(o);
    }

    let req = PermissionRequest {
        tool: "file_delete".into(),
        scope: parsed.path.clone(),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
        ..Default::default()
    };

    let state_for_action = state.clone();
    let path = parsed.path.clone();
    let rationale = parsed.rationale.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let session = state_for_action.session_id().clone();
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let result = match delete::execute(&root, &session, &snapshots, &cache, &path) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("file_delete", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("file_delete::{}", parsed.path),
        )),
    }
}

// --- file_move ----------------------------------------------------------

async fn run_move_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed = match parse::<MoveInput>(input, "file_move") {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(e, "file_move::?".into())),
    };
    let doom = format!("file_move::{}::{}", parsed.from, parsed.to);
    if let Some(o) = require_active_plan(state, "file_move", &doom) {
        return Ok(o);
    }

    let req = PermissionRequest {
        tool: "file_move".into(),
        scope: format!("{} -> {}", parsed.from, parsed.to),
        rationale: Some(parsed.rationale.clone()),
        require_approval: parsed.require_approval,
        ..Default::default()
    };

    let state_for_action = state.clone();
    let from = parsed.from.clone();
    let to = parsed.to.clone();
    let rationale = parsed.rationale.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let root = state_for_action.workspace().root().to_path_buf();
        let session = state_for_action.session_id().clone();
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let result = match movefile::execute(&root, &session, &snapshots, &cache, &from, &to) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("file_move", e),
                    doom_for_action,
                ))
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            format!("file_move::{}::{}", parsed.from, parsed.to),
        )),
    }
}

// --- helpers ------------------------------------------------------------

pub(crate) fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn doom_key_cell(code: &str) -> String {
    format!("cell_run::{}", code.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_for_each_tool_have_object_root() {
        // Anthropic's tool API requires `type: "object"` at the root of
        // every tool's input schema. We post-process schema<T>() to inject
        // it when schemars omits it (e.g. for tagged-enum tool inputs that
        // render as oneOf). The earlier "or oneOf" relaxation let a real
        // bug through — keep this strict.
        for spec in registry() {
            let obj = spec.input_schema.as_object().unwrap_or_else(|| {
                panic!("{} schema is not an object", spec.name);
            });
            assert_eq!(
                obj.get("type").and_then(|v| v.as_str()),
                Some("object"),
                "{} schema missing type=object at the root",
                spec.name,
            );
            // Either a flat object-with-properties tool, or a discriminated
            // union (oneOf/anyOf/allOf of branches).
            assert!(
                obj.contains_key("properties")
                    || obj.contains_key("oneOf")
                    || obj.contains_key("anyOf")
                    || obj.contains_key("allOf"),
                "{} schema has no properties and no union body",
                spec.name,
            );
            assert!(
                !obj.contains_key("$schema"),
                "{} schema still has $schema",
                spec.name,
            );
            assert!(
                !obj.contains_key("title"),
                "{} schema still has title",
                spec.name,
            );
        }
    }

    #[test]
    fn plan_schema_has_no_top_level_union() {
        // Regression test against two real bugs seen in the wild:
        // 1. `tools.0.custom.input_schema.type: Field required` — fixed
        //    by schema()'s "force type=object at the root" patch.
        // 2. `input_schema does not support oneOf, allOf, or anyOf at the
        //    top level` — fixed by flattening PlanInput from a tagged
        //    enum to a struct with `op: PlanOp` + per-op Option fields.
        // Both must stay fixed: the plan schema must be a plain object
        // with `type=object`, `properties`, and no top-level union keys.
        let spec = registry().into_iter().find(|s| s.name == "plan").unwrap();
        let obj = spec.input_schema.as_object().unwrap();
        assert_eq!(
            obj.get("type").and_then(|v| v.as_str()),
            Some("object"),
            "plan schema must have type=object at the root",
        );
        for forbidden in ["oneOf", "anyOf", "allOf"] {
            assert!(
                !obj.contains_key(forbidden),
                "plan schema must not have a top-level {forbidden}",
            );
        }
        assert!(
            obj.get("properties").is_some(),
            "plan schema must have a properties block",
        );
    }

    #[test]
    fn cell_run_schema_requires_code() {
        let spec = registry()
            .into_iter()
            .find(|s| s.name == "cell_run")
            .unwrap();
        let req = spec.input_schema["required"]
            .as_array()
            .expect("required is array");
        let names: Vec<&str> = req.iter().filter_map(|v| v.as_str()).collect();
        assert!(names.contains(&"code"), "cell_run must require `code`");
    }

    #[test]
    fn classifies_known_file_errors() {
        let e = anyhow::anyhow!("path foo/bar.py does not exist");
        let cls = classify_file_err("read", e);
        assert!(matches!(cls, ToolError::NotFound { .. }));

        let e = anyhow::anyhow!("read it first: src/main.rs");
        let cls = classify_file_err("file_edit", e);
        assert!(matches!(cls, ToolError::NotReadFirst { .. }));

        let e = anyhow::anyhow!("src/foo.py changed since you last read it");
        let cls = classify_file_err("file_edit", e);
        assert!(matches!(cls, ToolError::StaleRead { .. }));

        let e = anyhow::anyhow!("old_string appears 3 times in src/main.rs");
        let cls = classify_file_err("file_edit", e);
        assert!(matches!(cls, ToolError::Ambiguous { .. }));

        let e = anyhow::anyhow!("totally unrelated thing went wrong");
        let cls = classify_file_err("file_edit", e);
        assert!(matches!(
            cls,
            ToolError::ExecutionFailed {
                stage: "file_edit",
                ..
            }
        ));
    }

    #[test]
    fn tool_error_xml_has_type_and_message() {
        let e = ToolError::NotFound {
            path: "foo.py".into(),
        };
        let xml = e.into_xml();
        assert!(xml.contains("type=\"not-found\""), "got: {xml}");
        assert!(xml.contains("message="), "got: {xml}");
    }

    #[test]
    fn bad_input_round_trips_through_parse() {
        // Missing `code` -> BadInput, no panic.
        let e = parse::<CellRunInput>(serde_json::json!({}), "cell_run").unwrap_err();
        assert!(matches!(e, ToolError::BadInput { .. }));
    }

    // --- dispatch invariant: every call leaves a journal entry --------
    //
    // Regression for the panic observed in the wild:
    // `tool 'read' returned no journal entry id; every dispatch must
    // produce one entry`. Typed dispatchers short-circuit on bad
    // input / filesystem errors / permission denials without writing
    // a typed row; `dispatch` must paper over that with a generic
    // `ToolCall` audit row so `run_agent_inner` never sees an
    // entry-less outcome. See `design/22-turn-budget.md`.

    use crate::core::SessionHandle;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Autonomy, Gate, PermissionStore};
    use std::env;
    use std::sync::Arc;
    use ulid::Ulid;

    async fn tmp_state() -> Option<SessionHandle> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python).await.ok()?;
        let mut p = env::temp_dir();
        p.push(format!("skope-tools-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let store = Arc::new(PermissionStore::load(&ws).unwrap());
        let gate = Gate::new(store, Autonomy::default());
        Some(SessionHandle::new(ws, session, kernel, None, gate).unwrap())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_attaches_entry_id_on_read_bad_input() {
        // Missing required `path` field — typed dispatcher returns
        // `ToolOutcome::err(BadInput, "read::?")` with no entry id.
        // The fallback must attach a ToolCall row.
        let Some(s) = tmp_state().await else {
            return;
        };
        let outcome = dispatch(&s, "read", serde_json::json!({})).await.unwrap();
        assert!(outcome.is_error, "expected is_error");
        assert!(
            outcome.entry_id.is_some(),
            "dispatch must always attach a journal entry id"
        );
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_attaches_entry_id_on_read_nonexistent_path() {
        // Valid input shape, but the file doesn't exist. The typed
        // dispatcher reaches `read::execute`, gets an error, and
        // returns entry-less. Fallback must fire.
        let Some(s) = tmp_state().await else {
            return;
        };
        let outcome = dispatch(
            &s,
            "read",
            serde_json::json!({ "path": "does/not/exist.py" }),
        )
        .await
        .unwrap();
        assert!(outcome.is_error, "expected is_error");
        assert!(
            outcome.entry_id.is_some(),
            "dispatch must attach an entry id even when the file is missing"
        );
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_attaches_entry_id_on_unknown_tool() {
        // The unknown-tool branch never touches a typed dispatcher.
        // The shared fallback below the match attaches the entry id.
        let Some(s) = tmp_state().await else {
            return;
        };
        let outcome = dispatch(&s, "no_such_tool", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.entry_id.is_some());
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_attaches_entry_id_on_glob_bad_input() {
        let Some(s) = tmp_state().await else {
            return;
        };
        // `pattern` required; sending empty object triggers BadInput.
        let outcome = dispatch(&s, "glob", serde_json::json!({})).await.unwrap();
        assert!(outcome.is_error);
        assert!(outcome.entry_id.is_some());
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_run_happy_path_returns_ok_and_appends_script_exec() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let root = s.workspace().root().to_path_buf();
        std::fs::create_dir_all(root.join("experiments")).unwrap();
        std::fs::write(root.join("experiments/hi.py"), "print('hi from script')\n").unwrap();
        let outcome = dispatch(
            &s,
            "script_run",
            serde_json::json!({
                "path": "experiments/hi.py",
                "rationale": "smoke test",
            }),
        )
        .await
        .unwrap();
        assert!(!outcome.is_error, "got: {}", outcome.content);
        assert!(outcome.entry_id.is_some());
        assert!(outcome.content.contains("<script_exec"));
        assert!(outcome.content.contains("status=\"ok\""));
        assert!(outcome.content.contains("hi from script"));
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_run_rejects_non_python_files() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let root = s.workspace().root().to_path_buf();
        std::fs::create_dir_all(root.join("experiments")).unwrap();
        std::fs::write(root.join("experiments/foo.sh"), "echo hi\n").unwrap();
        let outcome = dispatch(
            &s,
            "script_run",
            serde_json::json!({
                "path": "experiments/foo.sh",
                "rationale": "should refuse",
            }),
        )
        .await
        .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("type=\"not-python\""));
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_run_rejects_path_escape() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let outcome = dispatch(
            &s,
            "script_run",
            serde_json::json!({
                "path": "../etc/passwd.py",
                "rationale": "should refuse",
            }),
        )
        .await
        .unwrap();
        assert!(outcome.is_error);
        // Path escapes the workspace → classified as PathNotAllowed.
        assert!(
            outcome.content.contains("type=\"path-not-allowed\"")
                || outcome.content.contains("type=\"not-found\""),
            "got: {}",
            outcome.content
        );
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_run_busy_when_cell_in_flight() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let root = s.workspace().root().to_path_buf();
        std::fs::create_dir_all(root.join("experiments")).unwrap();
        std::fs::write(root.join("experiments/quick.py"), "print('quick')\n").unwrap();
        // Manually occupy the exec slot to simulate a concurrent cell.
        assert!(s.try_acquire_cell());
        let outcome = dispatch(
            &s,
            "script_run",
            serde_json::json!({
                "path": "experiments/quick.py",
                "rationale": "should be busy",
            }),
        )
        .await
        .unwrap();
        s.release_cell();
        assert!(outcome.is_error);
        assert!(
            outcome.content.contains("type=\"kernel-busy\""),
            "got: {}",
            outcome.content
        );
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_run_enforces_timeout() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let root = s.workspace().root().to_path_buf();
        std::fs::create_dir_all(root.join("experiments")).unwrap();
        std::fs::write(
            root.join("experiments/sleeper.py"),
            "import time, sys\n\
             print('up', flush=True)\n\
             time.sleep(60)\n",
        )
        .unwrap();
        let outcome = dispatch(
            &s,
            "script_run",
            serde_json::json!({
                "path": "experiments/sleeper.py",
                "rationale": "timeout",
                "timeout_s": 1,
            }),
        )
        .await
        .unwrap();
        // The script was killed by the daemon's deadline.
        assert!(outcome.is_error);
        assert!(
            outcome.content.contains("status=\"timed_out\""),
            "got: {}",
            outcome.content
        );
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_attaches_entry_id_on_file_create_plan_required() {
        // No active plan in this session — file_create should be
        // refused with PlanRequired and the fallback must still
        // produce an audit row.
        let Some(s) = tmp_state().await else {
            return;
        };
        let outcome = dispatch(
            &s,
            "file_create",
            serde_json::json!({
                "path": "new.txt",
                "content": "x",
                "rationale": "test",
            }),
        )
        .await
        .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.entry_id.is_some());
        s.kernel().shutdown().await.ok();
    }
}
