//! Filesystem tools: `read`, `glob`, `grep`, and the mutating
//! `file_create` / `file_edit` / `file_delete` / `file_move`.
//!
//! Read-only tools gate trivially; the mutating ones require an active plan
//! (`require_active_plan`) and record a pre-action snapshot for revert. Each
//! tool maps a typed [`super::ToolError`] back into the XML the model sees.

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{classify_file_err, parse, require_active_plan, run_gated, xml_escape, ToolOutcome};
use crate::core::SessionHandle;
use crate::files::{create, delete, edit, glob, grep, movefile, read};
use crate::fs::render::{render_glob, render_grep, render_read};
use crate::fs::session_log::AuditEvent;
use crate::permissions::PermissionRequest;

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReadInput {
    /// Workspace-relative path to read.
    path: String,
    /// Optional 1-indexed inclusive line range.
    #[serde(default)]
    range: Option<ReadRangeInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReadRangeInput {
    start: usize,
    end: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GlobInput {
    /// Glob pattern, e.g. `src/**/*.py` or `*.md`. Supports `*`, `**`, `?`.
    pattern: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GrepInput {
    /// Rust regex (https://docs.rs/regex syntax), e.g. `fn\\s+main`.
    pattern: String,
    /// Optional workspace-relative file or directory to scope the search.
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct CreateInput {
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
pub(super) struct EditInput {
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
pub(super) struct DeleteInput {
    /// Workspace-relative path to delete.
    path: String,
    /// Short one-line reason for removing this file.
    rationale: String,
    /// If true, force a user prompt even at L3.
    #[serde(default)]
    require_approval: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct MoveInput {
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

// --- read ---------------------------------------------------------------

pub(super) async fn run_read_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
            .append(AuditEvent::FileRead {
                path: result.path_relative.clone(),
                range_start,
                range_end,
                total_lines: result.total_lines,
                returned_lines: result.returned_lines,
                truncated: result.truncated,
            })
            .await
            .ok();
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            xml,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(state, req, format!("read::{}", parsed.path), action).await
}

// --- glob ---------------------------------------------------------------

pub(super) async fn run_glob_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
            .append(AuditEvent::Glob {
                pattern: result.pattern.clone(),
                matches: result.matches.len(),
                truncated: result.truncated,
            })
            .await
            .ok();
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            render_glob(&result),
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(state, req, format!("glob::{}", parsed.pattern), action).await
}

// --- grep ---------------------------------------------------------------

pub(super) async fn run_grep_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
            .append(AuditEvent::Grep {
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
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(state, req, format!("grep::{}", parsed.pattern), action).await
}

// --- file_create --------------------------------------------------------

pub(super) async fn run_create_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
        let allow = state_for_action.config().writable_allow_list();
        let result = match create::execute(&root, allow, &snapshots, &path, &content) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("file_create", e),
                    doom_for_action,
                ))
            }
        };
        let entry = state_for_action
            .append(AuditEvent::FileCreated {
                path: result.path_relative.clone(),
                bytes_written: result.bytes_written,
                snapshot_step: result.snapshot_step.clone(),
                lines_added: result.lines_added,
                rationale: Some(rationale.clone()),
            })
            .await
            .ok();
        if let Some(e) = entry.as_ref() {
            snapshots
                .attach_entry_id(&result.snapshot_step, &e.id().to_string())
                .ok();
        }
        let xml = format!(
            "<file_created path=\"{}\" bytes=\"{}\" snapshot=\"{}\"/>",
            xml_escape(&result.path_relative),
            result.bytes_written,
            xml_escape(&result.snapshot_step),
        );
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            xml,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(state, req, format!("file_create::{}", parsed.path), action).await
}

// --- file_edit ----------------------------------------------------------

pub(super) async fn run_edit_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let allow = state_for_action.config().writable_allow_list();
        let result = match edit::execute(
            &root,
            allow,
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
            .append(AuditEvent::FileEdited {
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
            snapshots
                .attach_entry_id(&result.snapshot_step, &e.id().to_string())
                .ok();
        }
        let xml = format!(
            "<file_edited path=\"{}\" bytes_before=\"{}\" bytes_after=\"{}\" snapshot=\"{}\"/>",
            xml_escape(&result.path_relative),
            result.bytes_before,
            result.bytes_after,
            xml_escape(&result.snapshot_step),
        );
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            xml,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(state, req, format!("file_edit::{}", parsed.path), action).await
}

// --- file_delete --------------------------------------------------------

pub(super) async fn run_delete_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let allow = state_for_action.config().writable_allow_list();
        let result = match delete::execute(&root, allow, &snapshots, &cache, &path) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("file_delete", e),
                    doom_for_action,
                ))
            }
        };
        let entry = state_for_action
            .append(AuditEvent::FileDeleted {
                path: result.path_relative.clone(),
                bytes_removed: result.bytes_removed,
                snapshot_step: result.snapshot_step.clone(),
                lines_removed: result.lines_removed,
                rationale: Some(rationale.clone()),
            })
            .await
            .ok();
        if let Some(e) = entry.as_ref() {
            snapshots
                .attach_entry_id(&result.snapshot_step, &e.id().to_string())
                .ok();
        }
        let xml = format!(
            "<file_deleted path=\"{}\" bytes=\"{}\" snapshot=\"{}\"/>",
            xml_escape(&result.path_relative),
            result.bytes_removed,
            xml_escape(&result.snapshot_step),
        );
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            xml,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(state, req, format!("file_delete::{}", parsed.path), action).await
}

// --- file_move ----------------------------------------------------------

pub(super) async fn run_move_tool(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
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
        let snapshots = state_for_action.snapshots().clone();
        let cache = state_for_action.read_cache().clone();
        let allow = state_for_action.config().writable_allow_list();
        let result = match movefile::execute(&root, allow, &snapshots, &cache, &from, &to) {
            Ok(r) => r,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    classify_file_err("file_move", e),
                    doom_for_action,
                ))
            }
        };
        let entry = state_for_action
            .append(AuditEvent::FileMoved {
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
            snapshots
                .attach_entry_id(&result.snapshot_step, &e.id().to_string())
                .ok();
            snapshots
                .attach_entry_id(&result.dest_snapshot_step, &e.id().to_string())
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
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            xml,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    run_gated(
        state,
        req,
        format!("file_move::{}::{}", parsed.from, parsed.to),
        action,
    )
    .await
}
