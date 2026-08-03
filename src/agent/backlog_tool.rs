//! `backlog` tool — workspace-wide parking lot of ideas.
//!
//! Three ops (`add` / `drop` / `read`), all auto-allowed at L2 and L3
//! (free-form note-taking has no safety benefit from gating). See
//! `design/17-backlog.md`.

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::agent::provider::ToolSpec;
use crate::agent::tools::{schema, xml_escape, ToolError, ToolOutcome};
use crate::backlog::{BacklogItem, BacklogStoreError};
use crate::core::session::{LiveEvent, PermissionOutcome};
use crate::core::SessionHandle;
use crate::fs::session_log::AuditEvent;
use crate::permissions::PermissionRequest;

// --- inputs -------------------------------------------------------------

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BacklogOp {
    Add,
    Drop,
    Read,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BacklogInput {
    pub op: BacklogOp,

    /// `add` only: the item text.
    #[serde(default)]
    pub item: Option<String>,
    /// `add` only: where the idea came from (optional).
    #[serde(default)]
    pub source: Option<String>,

    /// `drop` only: the `B<N>` id to tombstone.
    #[serde(default)]
    pub id: Option<String>,
    /// `drop` only: required reason text.
    #[serde(default)]
    pub reason: Option<String>,

    /// `read` only: filter to open items (default true). Set false to
    /// include dropped items in the response.
    #[serde(default)]
    pub open_only: Option<bool>,
}

fn req<T>(field: Option<T>, op: &str, name: &str) -> Result<T, ToolError> {
    crate::agent::util::req(field, "backlog", op, name)
}

// --- registry -----------------------------------------------------------

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "backlog".into(),
        description: "Workspace-wide backlog of ideas you may want to act on later. Lives in <workspace>/backlog.md and survives across sessions.\n\nOps:\n- `add` — append a new item. Requires `item`; `source` (free-form) is optional. Returns the assigned `B<N>` id.\n- `drop` — tombstone an existing item (moves it to the Dropped section). Requires `id` and `reason`.\n- `read` — return the backlog as JSON. Optional `open_only` (default true) filters out dropped items.\n\nCall `read` at natural moments — most importantly right after `plan.finish` to suggest the next direction to the user — and at session start if the user's intent is open-ended. Call `add` when you notice something worth parking (a diagnostic finding the current plan won't address, a user remark that doesn't fit the active steps). Promotion to a plan is implicit: read the backlog, pick items, and pass their ids as `from_backlog=[\"B3\", ...]` to a new `plan(op=\"create\", ...)` that incorporates them — those items are auto-dropped (reason: folded into plan), so no separate `drop` call is needed.".into(),
        input_schema: schema::<BacklogInput>(),
    }
}

// --- dispatch -----------------------------------------------------------

pub async fn dispatch(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed: BacklogInput = match serde_json::from_value(input) {
        Ok(p) => p,
        Err(e) => {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: format!("backlog: {e}"),
                },
                "backlog::?".into(),
            ));
        }
    };
    let BacklogInput {
        op,
        item,
        source,
        id,
        reason,
        open_only,
    } = parsed;
    match op {
        BacklogOp::Add => {
            let item = match req(item, "add", "item") {
                Ok(i) => i,
                Err(e) => return Ok(ToolOutcome::err(e, "backlog::add::?".into())),
            };
            run_add(state, item, source).await
        }
        BacklogOp::Drop => {
            let id = match req(id, "drop", "id") {
                Ok(i) => i,
                Err(e) => return Ok(ToolOutcome::err(e, "backlog::drop::?".into())),
            };
            let reason = match req(reason, "drop", "reason") {
                Ok(r) => r,
                Err(e) => return Ok(ToolOutcome::err(e, "backlog::drop::?".into())),
            };
            run_drop(state, id, reason).await
        }
        BacklogOp::Read => run_read(state, open_only.unwrap_or(true)).await,
    }
}

// --- ops ----------------------------------------------------------------

async fn run_add(
    state: &SessionHandle,
    item: String,
    source: Option<String>,
) -> Result<ToolOutcome> {
    let doom = format!("backlog::add::{item}");
    if item.trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "backlog.add: `item` is required".into(),
            },
            doom,
        ));
    }
    let req = PermissionRequest {
        tool: "backlog.add".into(),
        scope: item.clone(),
        rationale: source.clone(),
        require_approval: false,
        ..Default::default()
    };
    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let item_clone = item.clone();
    let source_clone = source.clone();
    let action = move || async move {
        let store = state_for_action.backlog_store().clone();
        let (mut backlog, _) = match store.current() {
            Ok(b) => b,
            Err(e) => return Ok(ToolOutcome::err(store_err(e), doom_for_action.clone())),
        };
        let id = backlog.next_id();
        backlog.items.push(BacklogItem {
            id: id.clone(),
            item: item_clone.clone(),
            source: source_clone.clone().unwrap_or_default(),
            added: rfc3339_now(),
            dropped: String::new(),
            reason: String::new(),
        });
        if let Err(e) = store.save(&backlog) {
            return Ok(ToolOutcome::err(store_err(e), doom_for_action.clone()));
        }
        let entry = state_for_action
            .append(AuditEvent::BacklogAdded {
                id: id.clone(),
                item: item_clone.clone(),
                source: source_clone.clone(),
            })
            .await
            .ok();
        broadcast_backlog(&state_for_action);
        let xml = format!(
            "<backlog_added id=\"{}\"><item>{}</item></backlog_added>",
            xml_escape(&id),
            xml_escape(&item_clone),
        );
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            xml,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            doom,
        )),
    }
}

async fn run_drop(state: &SessionHandle, id: String, reason: String) -> Result<ToolOutcome> {
    let doom = format!("backlog::drop::{id}");
    if reason.trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "backlog.drop: `reason` is required".into(),
            },
            doom,
        ));
    }
    let store = state.backlog_store().clone();
    let (mut backlog, _) = match store.current() {
        Ok(b) => b,
        Err(e) => return Ok(ToolOutcome::err(store_err(e), doom)),
    };
    let target = backlog.item_mut(&id);
    let Some(item) = target else {
        return Ok(ToolOutcome::err(
            ToolError::UnknownBacklogItem {
                item_id: id.clone(),
            },
            doom,
        ));
    };
    if !item.is_open() {
        // Already dropped: surface as a clean no-op-like outcome rather
        // than an error. Re-dropping is idempotent.
        let xml = format!(
            "<backlog_drop_noop id=\"{}\" already_dropped=\"true\"/>",
            xml_escape(&id),
        );
        return Ok(ToolOutcome::ok(xml, doom, None));
    }
    item.dropped = rfc3339_now();
    item.reason = reason.clone();
    if let Err(e) = store.save(&backlog) {
        return Ok(ToolOutcome::err(store_err(e), doom));
    }
    let entry = state
        .append(AuditEvent::BacklogDropped {
            id: id.clone(),
            reason: reason.clone(),
        })
        .await
        .ok();
    broadcast_backlog(state);
    let xml = format!(
        "<backlog_dropped id=\"{}\"><reason>{}</reason></backlog_dropped>",
        xml_escape(&id),
        xml_escape(&reason),
    );
    Ok(ToolOutcome::ok(
        xml,
        doom,
        entry.map(|e| e.id().to_string()),
    ))
}

async fn run_read(state: &SessionHandle, open_only: bool) -> Result<ToolOutcome> {
    let doom = format!("backlog::read::{open_only}");
    let store = state.backlog_store().clone();
    let (backlog, _) = match store.current() {
        Ok(b) => b,
        Err(e) => return Ok(ToolOutcome::err(store_err(e), doom)),
    };
    let open: Vec<&BacklogItem> = backlog.open().collect();
    let dropped: Vec<&BacklogItem> = if open_only {
        Vec::new()
    } else {
        backlog.dropped().collect()
    };
    // Audit entry: backlog reads used to be entry-less, which meant a
    // model spinning on `backlog(op="read")` left zero journal trace.
    // Counts only — the backlog file is the durable record. See
    // `design/22-turn-budget.md`.
    let open_count = backlog.open().count();
    let dropped_count = backlog.dropped().count();
    let entry = state
        .append(AuditEvent::BacklogRead {
            open: open_count,
            dropped: dropped_count,
        })
        .await
        .ok();
    let mut xml = String::new();
    xml.push_str(&format!(
        "<backlog open=\"{}\" dropped=\"{}\">",
        open.len(),
        dropped.len(),
    ));
    if !open.is_empty() {
        xml.push_str("\n  <open>");
        for item in &open {
            xml.push_str("\n    ");
            render_item(item, &mut xml);
        }
        xml.push_str("\n  </open>");
    }
    if !dropped.is_empty() {
        xml.push_str("\n  <dropped>");
        for item in &dropped {
            xml.push_str("\n    ");
            render_item(item, &mut xml);
        }
        xml.push_str("\n  </dropped>");
    }
    xml.push_str("\n</backlog>");
    Ok(ToolOutcome::ok(
        xml,
        doom,
        entry.map(|e| e.id().to_string()),
    ))
}

/// Drop a set of items as part of folding them into a freshly-created
/// plan. Auto-allowed (no permission prompt — backlog ops never gate),
/// idempotent, and tolerant: unknown ids and already-dropped items are
/// skipped silently. Returns the ids actually transitioned to dropped so
/// the caller can report them. A store error is swallowed (the plan
/// already exists; a failed fold-drop must not fail plan creation).
pub(crate) async fn fold_into_plan(
    state: &SessionHandle,
    ids: &[String],
    reason: &str,
) -> Vec<String> {
    if ids.is_empty() {
        return Vec::new();
    }
    let store = state.backlog_store().clone();
    let Ok((mut backlog, _)) = store.current() else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    for id in ids {
        if let Some(item) = backlog.item_mut(id) {
            if item.is_open() {
                item.dropped = rfc3339_now();
                item.reason = reason.to_string();
                dropped.push(id.clone());
            }
        }
    }
    if dropped.is_empty() {
        return Vec::new();
    }
    if store.save(&backlog).is_err() {
        return Vec::new();
    }
    for id in &dropped {
        let _ = state
            .append(AuditEvent::BacklogDropped {
                id: id.clone(),
                reason: reason.to_string(),
            })
            .await;
    }
    broadcast_backlog(state);
    dropped
}

fn render_item(item: &BacklogItem, out: &mut String) {
    out.push_str(&format!("<item id=\"{}\"", xml_escape(&item.id)));
    if !item.source.is_empty() {
        out.push_str(&format!(" source=\"{}\"", xml_escape(&item.source)));
    }
    if !item.added.is_empty() {
        out.push_str(&format!(" added=\"{}\"", xml_escape(&item.added)));
    }
    if !item.dropped.is_empty() {
        out.push_str(&format!(" dropped=\"{}\"", xml_escape(&item.dropped)));
    }
    out.push_str(&format!(">{}", xml_escape(&item.item)));
    if !item.reason.is_empty() {
        out.push_str(&format!("<reason>{}</reason>", xml_escape(&item.reason)));
    }
    out.push_str("</item>");
}

// --- helpers ------------------------------------------------------------

use crate::agent::util::rfc3339_now;

fn store_err(e: BacklogStoreError) -> ToolError {
    match e {
        BacklogStoreError::Stale => ToolError::BacklogStale,
        BacklogStoreError::Io(io) => ToolError::ExecutionFailed {
            stage: "backlog",
            message: io.to_string(),
        },
    }
}

fn broadcast_backlog(state: &SessionHandle) {
    if let Ok((backlog, warnings)) = state.backlog_store().current() {
        state.emit_live(LiveEvent::BacklogUpdated { backlog, warnings });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_is_flat_object_with_op_discriminator() {
        let s = spec();
        let obj = s.input_schema.as_object().unwrap();
        assert_eq!(obj.get("type").and_then(|v| v.as_str()), Some("object"),);
        for forbidden in ["oneOf", "anyOf", "allOf"] {
            assert!(!obj.contains_key(forbidden), "had {forbidden}");
        }
        let op_prop = obj["properties"]["op"].as_object().unwrap();
        let names: Vec<&str> = op_prop["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for expected in ["add", "drop", "read"] {
            assert!(names.contains(&expected), "missing op {expected}");
        }
    }

    #[test]
    fn input_add_requires_item() {
        let v = serde_json::json!({ "op": "add" });
        let parsed: BacklogInput = serde_json::from_value(v).unwrap();
        let err = super::req(parsed.item, "add", "item").unwrap_err();
        assert!(matches!(err, ToolError::BadInput { .. }));
    }

    #[test]
    fn input_drop_round_trip() {
        let v = serde_json::json!({"op": "drop", "id": "B2", "reason": "superseded"});
        let parsed: BacklogInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, BacklogOp::Drop);
        assert_eq!(parsed.id.as_deref(), Some("B2"));
        assert_eq!(parsed.reason.as_deref(), Some("superseded"));
    }

    #[test]
    fn input_read_defaults_open_only() {
        let v = serde_json::json!({"op": "read"});
        let parsed: BacklogInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, BacklogOp::Read);
        assert_eq!(parsed.open_only, None);
    }
}
