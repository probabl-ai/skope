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

use crate::agent::provider::ToolSpec;
use crate::core::session::PermissionOutcome;
use crate::core::SessionHandle;
use crate::files::FileError;
use crate::fs::session_log::{AuditEvent, GitCommitKind};
use crate::permissions::PermissionRequest;

mod files;
mod kernel;

use files::{CreateInput, DeleteInput, EditInput, GlobInput, GrepInput, MoveInput, ReadInput};
use kernel::{CellRunInput, ScriptRunInput};

// --- registry -----------------------------------------------------------

/// Build the Anthropic-compatible tool registry from the typed input structs.
pub fn registry() -> Vec<ToolSpec> {
    vec![
        crate::agent::plan_tool::spec(),
        crate::agent::backlog_tool::spec(),
        crate::agent::skill_tool::spec(),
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

    #[error("backlog.md was modified externally; re-read the backlog in the next turn")]
    BacklogStale,

    #[error("plan has no step {step_id}")]
    UnknownStep { step_id: String },

    #[error("backlog has no item {item_id}")]
    UnknownBacklogItem { item_id: String },

    #[error("invalid plan transition: {message}")]
    InvalidPlanTransition { message: String },

    #[error("no active plan; call plan(op='set', ...) first")]
    NoActivePlan,

    /// A plan-driven git commit attempt failed. Surfaces the same way
    /// for libgit2-level errors and for pre-commit hook rejections —
    /// the step status stays unchanged and the agent must fix the
    /// underlying issue before retrying the transition. The matching
    /// `GitCommitFailed` journal entry carries the captured details.
    #[error("git {kind:?} commit failed: {message}")]
    GitCommitFailed {
        kind: GitCommitKind,
        message: String,
    },

    #[error("unknown skill: {name}")]
    UnknownSkill { name: String },

    #[error("skill load denied: {name}")]
    SkillBlocked { name: String },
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
            ToolError::BacklogStale => "backlog-stale",
            ToolError::UnknownStep { .. } => "unknown-step",
            ToolError::UnknownBacklogItem { .. } => "unknown-backlog-item",
            ToolError::InvalidPlanTransition { .. } => "invalid-plan-transition",
            ToolError::NoActivePlan => "no-active-plan",
            ToolError::GitCommitFailed { .. } => "git-commit-failed",
            ToolError::UnknownSkill { .. } => "unknown-skill",
            ToolError::SkillBlocked { .. } => "skill-blocked",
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
/// `ToolError`.
///
/// File tools construct typed [`FileError`]s for precondition/validation
/// failures, so the primary path is a structured downcast. Genuine I/O
/// failures (open/read/write/rename) stay as `anyhow` and fall through to
/// `ExecutionFailed { stage }`.
pub(super) fn classify_file_err(stage: &'static str, err: anyhow::Error) -> ToolError {
    if let Some(fe) = err.downcast_ref::<FileError>() {
        return match fe {
            FileError::PathNotAllowed { path } => ToolError::PathNotAllowed { path: path.clone() },
            FileError::PathBlocked { path } => ToolError::PathBlocked { path: path.clone() },
            FileError::NotFound { path } => ToolError::NotFound { path: path.clone() },
            FileError::AlreadyExists { path } => ToolError::AlreadyExists { path: path.clone() },
            FileError::NotRegular { path } => ToolError::NotRegular { path: path.clone() },
            FileError::NotReadFirst { path } => ToolError::NotReadFirst { path: path.clone() },
            FileError::StaleRead { path } => ToolError::StaleRead { path: path.clone() },
            FileError::Ambiguous { detail } => ToolError::Ambiguous {
                detail: detail.clone(),
            },
            FileError::NoMatch { path } => ToolError::NoMatch { path: path.clone() },
            FileError::EmptyEdit => ToolError::EmptyEdit,
        };
    }

    ToolError::ExecutionFailed {
        stage,
        message: format!("{err:#}"),
    }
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

/// Run `action` behind the permission gate, mapping an auto/explicit denial
/// to a `PermissionDenied` tool error keyed by `denied_doom`.
///
/// Centralizes the `run_with_permission` → match `Ran`/`Denied` boilerplate
/// shared by every gated tool.
pub(super) async fn run_gated<F, Fut>(
    state: &SessionHandle,
    req: PermissionRequest,
    denied_doom: String,
    action: F,
) -> Result<ToolOutcome>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<ToolOutcome>>,
{
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            denied_doom,
        )),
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
        "skill" => crate::agent::skill_tool::dispatch(state, input).await?,
        "cell_run" => kernel::run_cell_tool(state, input).await?,
        "script_run" => kernel::run_script_tool(state, input).await?,
        "read" => files::run_read_tool(state, input).await?,
        "glob" => files::run_glob_tool(state, input).await?,
        "grep" => files::run_grep_tool(state, input).await?,
        "file_create" => files::run_create_tool(state, input).await?,
        "file_edit" => files::run_edit_tool(state, input).await?,
        "file_delete" => files::run_delete_tool(state, input).await?,
        "file_move" => files::run_move_tool(state, input).await?,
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
            .append(AuditEvent::ToolCall {
                tool: name.to_string(),
                args: raw_input,
                result: Some(result_json),
            })
            .await
            .ok();
        outcome.entry_id = entry.map(|e| e.id().to_string());
    }
    Ok(outcome)
}

pub(super) fn parse<T: for<'de> Deserialize<'de>>(
    input: Value,
    tool: &str,
) -> Result<T, ToolError> {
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
pub(super) fn require_active_plan(
    state: &SessionHandle,
    tool: &str,
    doom: &str,
) -> Option<ToolOutcome> {
    match state.plan_store().current() {
        Ok((plan, _)) if !plan.steps.is_empty() => None,
        _ => Some(ToolOutcome::err(
            ToolError::PlanRequired { tool: tool.into() },
            doom.into(),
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
        let cls = classify_file_err(
            "read",
            FileError::NotFound {
                path: "foo/bar.py".into(),
            }
            .into(),
        );
        assert!(matches!(cls, ToolError::NotFound { .. }));

        let cls = classify_file_err(
            "file_edit",
            FileError::NotReadFirst {
                path: "src/main.rs".into(),
            }
            .into(),
        );
        assert!(matches!(cls, ToolError::NotReadFirst { .. }));

        let cls = classify_file_err(
            "file_edit",
            FileError::StaleRead {
                path: "src/foo.py".into(),
            }
            .into(),
        );
        assert!(matches!(cls, ToolError::StaleRead { .. }));

        let cls = classify_file_err(
            "file_edit",
            FileError::Ambiguous {
                detail: "appears 3 times".into(),
            }
            .into(),
        );
        assert!(matches!(cls, ToolError::Ambiguous { .. }));

        // A plain (non-FileError) anyhow falls through to ExecutionFailed.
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
        let cfg = Arc::new(crate::config::SkopeConfig::default());
        Some(SessionHandle::new(ws, session, kernel, None, gate, cfg).unwrap())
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
        assert!(outcome.content.contains("type=\"script_exec\""));
        assert!(outcome.content.contains("\"status\":\"ok\""));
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
            outcome.content.contains("\"status\":\"timed_out\""),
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
