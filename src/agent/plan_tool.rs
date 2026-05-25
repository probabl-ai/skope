//! `plan` tool — the five-op surface on top of `plans::PlanStore`.
//!
//! See `design/16-planning.md`. The tool takes a discriminated input
//! (`op: "set" | "update_status" | "add_backlog" | "promote_backlog" |
//! "archive"`), mutates the on-disk `plan.md`, appends a notebook
//! entry, and broadcasts a `PlanUpdated` live event.
//!
//! Permission semantics (design §"Gate matrix"):
//!
//! | op                | L2            | L3   |
//! | ----------------- | ------------- | ---- |
//! | set               | user approval | auto |
//! | update_status     | auto          | auto |
//! | add_backlog       | auto          | auto |
//! | promote_backlog   | user approval | auto |
//! | archive           | user approval | auto |

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

use crate::agent::provider::ToolSpec;
use crate::agent::tools::{schema, xml_escape, ToolError, ToolOutcome};
use crate::core::session::{LiveEvent, PermissionOutcome};
use crate::core::SessionHandle;
use crate::fs::notebook::EntryKind;
use crate::permissions::{Autonomy, PermissionRequest};
use crate::plans::{BacklogItem, Plan, PlanStep, PlanStoreError, StepStatus};

// --- inputs -------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlanInput {
    /// Create or replace the entire plan. The first `set` creates the
    /// file; subsequent `set` calls archive the previous plan in the
    /// notebook and write the new one.
    Set {
        /// One sentence describing what success looks like.
        goal: String,
        /// Ordered list of plan steps.
        steps: Vec<StepInput>,
    },
    /// Transition one step. `result` is required when status=done;
    /// `reason` is required when status=abandoned.
    UpdateStatus {
        step_id: String,
        status: String,
        #[serde(default)]
        result: Option<String>,
        #[serde(default)]
        refs: Option<Vec<String>>,
        #[serde(default)]
        reason: Option<String>,
    },
    /// Append a backlog item.
    AddBacklog {
        item: String,
        #[serde(default)]
        source: Option<String>,
    },
    /// Turn an existing backlog entry into a new `planned` step.
    PromoteBacklog {
        backlog_id: String,
        /// New step id (e.g. `04_log_target`). Must be unique.
        step_id: String,
        question: String,
        method: String,
        #[serde(default)]
        risks: Option<String>,
    },
    /// Archive the current plan. `reason` is one of "completed",
    /// "replaced", "user_requested" (free-form accepted, surfaced as-is).
    Archive { reason: String },
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StepInput {
    /// Stable id (e.g. `01_load_data`). Lowercase, snake_case, prefixed
    /// with a zero-padded ordinal.
    pub id: String,
    /// What are we trying to learn — one sentence.
    pub question: String,
    /// Prose: which tools/cells/files this step will touch.
    pub method: String,
    /// What would invalidate the result (leakage, sample size, …).
    #[serde(default)]
    pub risks: Option<String>,
}

// --- registry entry -----------------------------------------------------

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "plan".into(),
        description: "Manage the session plan in `plan.md`. Five operations: `set` (create or replace the whole plan), `update_status` (transition one step), `add_backlog` (queue an idea), `promote_backlog` (turn a backlog item into a planned step), `archive` (close the current plan). The first call before any write/multi-cell work must be `set`; the agent then works steps in order, transitioning each to `in_progress` then `done` (or `abandoned`). At L2 the `set`, `promote_backlog`, and `archive` ops prompt the user for approval; status updates and backlog adds are auto-approved.".into(),
        input_schema: schema::<PlanInput>(),
    }
}

// --- dispatch -----------------------------------------------------------

pub async fn dispatch(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed: PlanInput = match serde_json::from_value(input.clone()) {
        Ok(p) => p,
        Err(e) => {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: format!("plan: {e}"),
                },
                "plan::?".into(),
            ));
        }
    };
    match parsed {
        PlanInput::Set { goal, steps } => run_set(state, goal, steps).await,
        PlanInput::UpdateStatus {
            step_id,
            status,
            result,
            refs,
            reason,
        } => run_update_status(state, step_id, status, result, refs, reason).await,
        PlanInput::AddBacklog { item, source } => run_add_backlog(state, item, source).await,
        PlanInput::PromoteBacklog {
            backlog_id,
            step_id,
            question,
            method,
            risks,
        } => run_promote_backlog(state, backlog_id, step_id, question, method, risks).await,
        PlanInput::Archive { reason } => run_archive(state, reason).await,
    }
}

// --- ops ----------------------------------------------------------------

async fn run_set(
    state: &SessionHandle,
    goal: String,
    steps: Vec<StepInput>,
) -> Result<ToolOutcome> {
    let doom = format!("plan::set::{}::{}", goal, steps.len());

    if goal.trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "plan.set: `goal` is required".into(),
            },
            doom,
        ));
    }
    if steps.is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "plan.set: at least one step is required".into(),
            },
            doom,
        ));
    }
    // ID uniqueness check.
    let mut seen = std::collections::HashSet::new();
    for s in &steps {
        if s.id.trim().is_empty() {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: "plan.set: step id must not be empty".into(),
                },
                doom,
            ));
        }
        if !seen.insert(s.id.clone()) {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: format!("plan.set: duplicate step id `{}`", s.id),
                },
                doom,
            ));
        }
    }

    let req = PermissionRequest {
        tool: "plan.set".into(),
        scope: goal.clone(),
        rationale: Some(format!("plan: {} step(s)", steps.len())),
        require_approval: false,
    };

    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let store = state_for_action.plan_store().clone();
        let (existing, _) = match store.current() {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone())),
        };
        let replaced = !existing.steps.is_empty() || !existing.goal.is_empty();
        let version = state_for_action.next_plan_version();

        let now_str = rfc3339_now();
        let autonomy = state_for_action.autonomy();
        let approved_at = match autonomy {
            Autonomy::L2 => now_str.clone(),
            Autonomy::L3 => "auto (L3)".into(),
        };

        let created_at = if existing.created_at.is_empty() {
            now_str.clone()
        } else {
            existing.created_at.clone()
        };
        let new_plan = Plan {
            goal: goal.clone(),
            created_at,
            approved_at,
            steps: steps
                .iter()
                .map(|s| PlanStep {
                    id: s.id.clone(),
                    status: StepStatus::Approved,
                    question: s.question.clone(),
                    method: s.method.clone(),
                    risks: s.risks.clone().unwrap_or_default(),
                    result: String::new(),
                    refs: Vec::new(),
                    reason: String::new(),
                })
                .collect(),
            backlog: existing.backlog.clone(),
            history_raw: existing.history_raw.clone(),
        };

        if let Err(e) = store.save(&new_plan) {
            return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone()));
        }

        let entry = state_for_action
            .append(EntryKind::PlanSet {
                goal: goal.clone(),
                step_count: steps.len(),
                version,
                replaced_previous: replaced,
            })
            .await
            .ok();

        broadcast_plan(&state_for_action);

        let xml = format!(
            "<plan_set version=\"{}\" steps=\"{}\"{}><goal>{}</goal></plan_set>",
            version,
            steps.len(),
            if replaced { " replaced=\"true\"" } else { "" },
            xml_escape(&goal),
        );
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };

    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            doom,
        )),
    }
}

async fn run_update_status(
    state: &SessionHandle,
    step_id: String,
    status: String,
    result: Option<String>,
    refs: Option<Vec<String>>,
    reason: Option<String>,
) -> Result<ToolOutcome> {
    let doom = format!("plan::update_status::{step_id}::{status}");
    let store = state.plan_store().clone();
    let (mut plan, _) = match store.current() {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(plan_store_err(e), doom)),
    };
    if plan.steps.is_empty() {
        return Ok(ToolOutcome::err(ToolError::NoActivePlan, doom));
    }

    let new_status = match StepStatus::from_lenient(&status) {
        Some(s) => s,
        None => {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: format!("unknown status `{status}`"),
                },
                doom,
            ))
        }
    };

    if matches!(new_status, StepStatus::InProgress)
        && plan
            .steps
            .iter()
            .any(|s| s.id != step_id && s.status == StepStatus::InProgress)
    {
        return Ok(ToolOutcome::err(
            ToolError::InvalidPlanTransition {
                message: "another step is already in_progress".into(),
            },
            doom,
        ));
    }

    if matches!(new_status, StepStatus::Done) && result.as_deref().unwrap_or("").trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "status=done requires a non-empty `result`".into(),
            },
            doom,
        ));
    }
    if matches!(new_status, StepStatus::Abandoned)
        && reason.as_deref().unwrap_or("").trim().is_empty()
    {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "status=abandoned requires a non-empty `reason`".into(),
            },
            doom,
        ));
    }

    let from = match plan.step(&step_id) {
        Some(s) => s.status.as_str().to_string(),
        None => {
            return Ok(ToolOutcome::err(
                ToolError::UnknownStep {
                    step_id: step_id.clone(),
                },
                doom,
            ))
        }
    };

    {
        let step = plan.step_mut(&step_id).unwrap();
        step.status = new_status;
        if let Some(r) = &result {
            step.result = r.clone();
        }
        if let Some(rs) = &refs {
            step.refs = rs.clone();
        }
        if let Some(r) = &reason {
            step.reason = r.clone();
        }
    }

    if let Err(e) = store.save(&plan) {
        return Ok(ToolOutcome::err(plan_store_err(e), doom));
    }

    let entry = state
        .append(EntryKind::PlanStatusUpdate {
            step_id: step_id.clone(),
            from,
            to: new_status.as_str().into(),
            result: result.clone(),
            refs: refs.clone().unwrap_or_default(),
            reason: reason.clone(),
        })
        .await
        .ok();

    broadcast_plan(state);

    let xml = format!(
        "<plan_status_update step=\"{}\" to=\"{}\"/>",
        xml_escape(&step_id),
        new_status.as_str(),
    );
    Ok(ToolOutcome::ok(xml, doom, entry.map(|e| e.id)))
}

async fn run_add_backlog(
    state: &SessionHandle,
    item: String,
    source: Option<String>,
) -> Result<ToolOutcome> {
    let doom = format!("plan::add_backlog::{item}");
    if item.trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "plan.add_backlog: `item` is required".into(),
            },
            doom,
        ));
    }
    let store = state.plan_store().clone();
    let (mut plan, _) = match store.current() {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutcome::err(plan_store_err(e), doom)),
    };
    let id = plan.next_backlog_id();
    plan.backlog.push(BacklogItem {
        id: id.clone(),
        item: item.clone(),
        source: source.clone().unwrap_or_default(),
    });
    if let Err(e) = store.save(&plan) {
        return Ok(ToolOutcome::err(plan_store_err(e), doom));
    }
    let entry = state
        .append(EntryKind::PlanBacklogAdded {
            id: id.clone(),
            item: item.clone(),
            source: source.clone(),
        })
        .await
        .ok();
    broadcast_plan(state);

    let xml = format!(
        "<plan_backlog_added id=\"{}\"><item>{}</item></plan_backlog_added>",
        xml_escape(&id),
        xml_escape(&item),
    );
    Ok(ToolOutcome::ok(xml, doom, entry.map(|e| e.id)))
}

async fn run_promote_backlog(
    state: &SessionHandle,
    backlog_id: String,
    step_id: String,
    question: String,
    method: String,
    risks: Option<String>,
) -> Result<ToolOutcome> {
    let doom = format!("plan::promote_backlog::{backlog_id}::{step_id}");

    let req = PermissionRequest {
        tool: "plan.promote_backlog".into(),
        scope: format!("{backlog_id} -> {step_id}"),
        rationale: Some(question.clone()),
        require_approval: false,
    };

    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let store = state_for_action.plan_store().clone();
        let (mut plan, _) = match store.current() {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone())),
        };
        let idx = match plan.backlog.iter().position(|b| b.id == backlog_id) {
            Some(i) => i,
            None => {
                return Ok(ToolOutcome::err(
                    ToolError::UnknownStep {
                        step_id: backlog_id.clone(),
                    },
                    doom_for_action.clone(),
                ))
            }
        };
        if plan.steps.iter().any(|s| s.id == step_id) {
            return Ok(ToolOutcome::err(
                ToolError::InvalidPlanTransition {
                    message: format!("step id `{step_id}` already exists"),
                },
                doom_for_action.clone(),
            ));
        }
        let item_text = plan.backlog[idx].item.clone();
        plan.backlog.remove(idx);
        plan.steps.push(PlanStep {
            id: step_id.clone(),
            status: StepStatus::Approved,
            question: question.clone(),
            method: method.clone(),
            risks: risks.clone().unwrap_or_default(),
            result: String::new(),
            refs: Vec::new(),
            reason: String::new(),
        });
        if let Err(e) = store.save(&plan) {
            return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone()));
        }
        let entry = state_for_action
            .append(EntryKind::PlanBacklogPromoted {
                backlog_id: backlog_id.clone(),
                step_id: step_id.clone(),
                item: item_text.clone(),
            })
            .await
            .ok();
        broadcast_plan(&state_for_action);
        let xml = format!(
            "<plan_backlog_promoted backlog_id=\"{}\" step_id=\"{}\"/>",
            xml_escape(&backlog_id),
            xml_escape(&step_id),
        );
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };

    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            doom,
        )),
    }
}

async fn run_archive(state: &SessionHandle, reason: String) -> Result<ToolOutcome> {
    let doom = format!("plan::archive::{reason}");
    let req = PermissionRequest {
        tool: "plan.archive".into(),
        scope: reason.clone(),
        rationale: None,
        require_approval: false,
    };
    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let reason_clone = reason.clone();
    let action = move || async move {
        let store = state_for_action.plan_store().clone();
        let (plan, _) = match store.current() {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone())),
        };
        if plan.steps.is_empty() && plan.goal.is_empty() {
            return Ok(ToolOutcome::err(
                ToolError::NoActivePlan,
                doom_for_action.clone(),
            ));
        }
        // Archive the file: rename plan.md -> plan.<ts>.archived.md so a
        // future `set` starts with a fresh state. We do the rename
        // ourselves; PlanStore caches state, so reset it.
        let path = store.path().to_path_buf();
        let archived = path.with_file_name(format!(
            "plan.{}.archived.md",
            OffsetDateTime::now_utc().unix_timestamp(),
        ));
        if let Err(e) = std::fs::rename(&path, &archived) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Ok(ToolOutcome::err(
                    ToolError::ExecutionFailed {
                        stage: "plan.archive",
                        message: format!("rename failed: {e}"),
                    },
                    doom_for_action.clone(),
                ));
            }
        }
        store.invalidate();
        let entry = state_for_action
            .append(EntryKind::PlanArchived {
                reason: reason_clone.clone(),
            })
            .await
            .ok();
        broadcast_plan(&state_for_action);
        let xml = format!("<plan_archived reason=\"{}\"/>", xml_escape(&reason_clone),);
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(xml, doom_for_action, entry.map(|e| e.id)))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { reason } => Ok(ToolOutcome::err(
            ToolError::PermissionDenied { reason },
            doom,
        )),
    }
}

// --- helpers ------------------------------------------------------------

fn rfc3339_now() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "?".into())
}

fn plan_store_err(e: PlanStoreError) -> ToolError {
    match e {
        PlanStoreError::Stale => ToolError::PlanStale,
        PlanStoreError::Io(io) => ToolError::ExecutionFailed {
            stage: "plan",
            message: io.to_string(),
        },
    }
}

fn broadcast_plan(state: &SessionHandle) {
    if let Ok((plan, warnings)) = state.plan_store().current() {
        state.emit_live(LiveEvent::PlanUpdated { plan, warnings });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_is_one_of_with_op_discriminator() {
        let s = spec();
        let obj = s.input_schema.as_object().unwrap();
        let one_of = obj.get("oneOf").and_then(|v| v.as_array()).unwrap();
        assert_eq!(one_of.len(), 5, "five ops");
        // Each branch is an object with an `op` enum constant.
        for branch in one_of {
            let bobj = branch.as_object().unwrap();
            let props = bobj.get("properties").and_then(|v| v.as_object()).unwrap();
            let op_prop = props.get("op").and_then(|v| v.as_object()).unwrap();
            let enum_vals = op_prop.get("enum").and_then(|v| v.as_array()).unwrap();
            assert_eq!(enum_vals.len(), 1, "op enum is a single value");
        }
    }

    #[test]
    fn input_set_deserialises() {
        let v = serde_json::json!({
            "op": "set",
            "goal": "x",
            "steps": [{"id": "01_a", "question": "q", "method": "m"}]
        });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        match parsed {
            PlanInput::Set { goal, steps } => {
                assert_eq!(goal, "x");
                assert_eq!(steps.len(), 1);
                assert_eq!(steps[0].id, "01_a");
            }
            _ => panic!("expected Set"),
        }
    }

    #[test]
    fn input_update_status_deserialises() {
        let v = serde_json::json!({
            "op": "update_status",
            "step_id": "01_a",
            "status": "done",
            "result": "shipped"
        });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        match parsed {
            PlanInput::UpdateStatus {
                step_id,
                status,
                result,
                ..
            } => {
                assert_eq!(step_id, "01_a");
                assert_eq!(status, "done");
                assert_eq!(result.as_deref(), Some("shipped"));
            }
            _ => panic!("expected UpdateStatus"),
        }
    }

    #[test]
    fn input_archive_requires_reason() {
        let v = serde_json::json!({ "op": "archive" });
        let err = serde_json::from_value::<PlanInput>(v).unwrap_err();
        assert!(err.to_string().contains("reason"), "{err}");
    }

    #[test]
    fn input_promote_backlog_round_trips() {
        let v = serde_json::json!({
            "op": "promote_backlog",
            "backlog_id": "B1",
            "step_id": "04_x",
            "question": "?",
            "method": "?"
        });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed, PlanInput::PromoteBacklog { .. }));
    }
}
