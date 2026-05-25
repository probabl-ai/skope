//! `plan` tool — the five-op surface on top of `plans::PlanStore`.
//!
//! See `design/16-planning.md`. The tool takes one of five ops
//! (`set` | `update_status` | `add_backlog` | `promote_backlog` |
//! `archive`), mutates the on-disk `plan.md`, appends a notebook
//! entry, and broadcasts a `PlanUpdated` live event.
//!
//! ### Why a flat struct, not a tagged enum
//!
//! Anthropic's tool API rejects `oneOf` / `anyOf` / `allOf` at the
//! top level of an input schema. A `#[serde(tag = "op")]` Rust enum
//! is exactly what schemars renders as a top-level `oneOf`, so we
//! flatten the input into one struct with an `op: PlanOp` enum and
//! all per-op fields as `Option<T>`. The dispatcher validates which
//! fields are required for each `op` and returns
//! `ToolError::BadInput` when one is missing.
//!
//! ### Gate matrix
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

/// Discriminator for the five plan ops. Serialised as a snake_case
/// string; renders as a flat string-enum in the schema (no oneOf).
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanOp {
    Set,
    UpdateStatus,
    AddBacklog,
    PromoteBacklog,
    Archive,
}

/// Flat input. Each `op` value uses a different subset of the
/// per-op fields; the dispatcher enforces that the right fields are
/// present per op. Keeping everything optional at the schema level
/// avoids any `oneOf`/`anyOf`/`allOf` at the top level (Anthropic
/// rejects those) while preserving the discriminated-op surface
/// the agent already understands.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanInput {
    /// Which plan operation to perform. Required.
    pub op: PlanOp,

    // --- per-op fields, all optional at the schema level ---
    /// `set` only: one sentence describing what success looks like.
    #[serde(default)]
    pub goal: Option<String>,
    /// `set` only: ordered list of plan steps.
    #[serde(default)]
    pub steps: Option<Vec<StepInput>>,

    /// `update_status` / `promote_backlog`: the step id to act on.
    #[serde(default)]
    pub step_id: Option<String>,
    /// `update_status` only: new status
    /// (`planned` / `approved` / `in_progress` / `done` / `abandoned`).
    #[serde(default)]
    pub status: Option<String>,
    /// `update_status` only: required when `status="done"`. One-line
    /// headline of what the step produced.
    #[serde(default)]
    pub result: Option<String>,
    /// `update_status` only: notebook entry ULIDs that produced the
    /// result.
    #[serde(default)]
    pub refs: Option<Vec<String>>,

    /// `add_backlog`: the backlog item text.
    #[serde(default)]
    pub item: Option<String>,
    /// `add_backlog` only: where the idea came from (free-form).
    #[serde(default)]
    pub source: Option<String>,

    /// `promote_backlog` only: the `B<N>` id of the backlog row.
    #[serde(default)]
    pub backlog_id: Option<String>,
    /// `promote_backlog` only: question for the new step.
    #[serde(default)]
    pub question: Option<String>,
    /// `promote_backlog` only: method for the new step.
    #[serde(default)]
    pub method: Option<String>,
    /// `promote_backlog` only: optional risks.
    #[serde(default)]
    pub risks: Option<String>,

    /// `update_status(abandoned)` / `archive`: reason text.
    /// - `abandoned`: required, why the step is being dropped.
    /// - `archive`: required, one of "completed", "replaced",
    ///   "user_requested" (free-form accepted, surfaced as-is).
    #[serde(default)]
    pub reason: Option<String>,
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

/// Pull a required `Option<T>` field out of `PlanInput`, returning a
/// well-shaped `ToolError::BadInput` if it's missing.
fn req<T>(field: Option<T>, op: &str, name: &str) -> Result<T, ToolError> {
    field.ok_or_else(|| ToolError::BadInput {
        message: format!("plan.{op}: `{name}` is required"),
    })
}

// --- registry entry -----------------------------------------------------

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "plan".into(),
        description: "Manage the session plan in `plan.md`. One required field `op` (string) selects which operation to perform; the other fields are op-specific.\n\nOps and their required fields:\n- `set` — create or replace the whole plan. Requires `goal` (string) and `steps` (array of {id, question, method, risks?}).\n- `update_status` — transition one step. Requires `step_id` and `status` (one of `planned` | `approved` | `in_progress` | `done` | `abandoned`). `result` is required when `status=\"done\"`; `reason` is required when `status=\"abandoned\"`. `refs` (array of notebook entry ULIDs) is optional.\n- `add_backlog` — queue an idea. Requires `item`; `source` is optional.\n- `promote_backlog` — turn a backlog item into a planned step. Requires `backlog_id`, `step_id`, `question`, `method`; `risks` optional.\n- `archive` — close the current plan. Requires `reason` (e.g. \"completed\", \"replaced\", \"user_requested\").\n\nThe first call before any write/multi-cell work must be `set`; the agent then works steps in order, transitioning each to `in_progress` then `done` (or `abandoned`). At L2 the `set`, `promote_backlog`, and `archive` ops prompt the user for approval; status updates and backlog adds are auto-approved.".into(),
        input_schema: schema::<PlanInput>(),
    }
}

// --- dispatch -----------------------------------------------------------

pub async fn dispatch(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed: PlanInput = match serde_json::from_value(input) {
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
    let PlanInput {
        op,
        goal,
        steps,
        step_id,
        status,
        result,
        refs,
        item,
        source,
        backlog_id,
        question,
        method,
        risks,
        reason,
    } = parsed;
    match op {
        PlanOp::Set => {
            let goal = match req(goal, "set", "goal") {
                Ok(g) => g,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::set::?".into())),
            };
            let steps = match req(steps, "set", "steps") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::set::?".into())),
            };
            run_set(state, goal, steps).await
        }
        PlanOp::UpdateStatus => {
            let step_id = match req(step_id, "update_status", "step_id") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::update_status::?".into())),
            };
            let status = match req(status, "update_status", "status") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::update_status::?".into())),
            };
            run_update_status(state, step_id, status, result, refs, reason).await
        }
        PlanOp::AddBacklog => {
            let item = match req(item, "add_backlog", "item") {
                Ok(i) => i,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::add_backlog::?".into())),
            };
            run_add_backlog(state, item, source).await
        }
        PlanOp::PromoteBacklog => {
            let backlog_id = match req(backlog_id, "promote_backlog", "backlog_id") {
                Ok(b) => b,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::promote_backlog::?".into())),
            };
            let step_id = match req(step_id, "promote_backlog", "step_id") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::promote_backlog::?".into())),
            };
            let question = match req(question, "promote_backlog", "question") {
                Ok(q) => q,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::promote_backlog::?".into())),
            };
            let method = match req(method, "promote_backlog", "method") {
                Ok(m) => m,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::promote_backlog::?".into())),
            };
            run_promote_backlog(state, backlog_id, step_id, question, method, risks).await
        }
        PlanOp::Archive => {
            let reason = match req(reason, "archive", "reason") {
                Ok(r) => r,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::archive::?".into())),
            };
            run_archive(state, reason).await
        }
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

    // Build a human-readable rationale so the L2 approval card shows the
    // full plan: goal on line 1, then one line per step with its question.
    // Without this the user only sees the goal and a step-count, which is
    // not enough to make an informed approve/deny decision.
    let mut rationale = format!("Goal: {goal}\n\nSteps ({}):", steps.len());
    for (i, s) in steps.iter().enumerate() {
        let q = s.question.trim();
        rationale.push_str(&format!("\n  {}. {} — {q}", i + 1, s.id));
    }

    let req = PermissionRequest {
        tool: "plan.set".into(),
        scope: goal.clone(),
        rationale: Some(rationale),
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

    // Multi-line rationale so the approval card shows the full proposed
    // step the user is being asked to approve (id, question, method).
    let mut rationale = format!("Promote {backlog_id} → step {step_id}\n");
    rationale.push_str(&format!("\nQuestion: {}", question.trim()));
    rationale.push_str(&format!("\nMethod: {}", method.trim()));
    if let Some(r) = risks.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        rationale.push_str(&format!("\nRisks: {r}"));
    }
    let req = PermissionRequest {
        tool: "plan.promote_backlog".into(),
        scope: format!("{backlog_id} -> {step_id}"),
        rationale: Some(rationale),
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
        rationale: Some(format!("Archive current plan: {reason}")),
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
    fn schema_is_flat_object_with_op_discriminator() {
        // Anthropic rejects oneOf/anyOf/allOf at the top level. Our
        // PlanInput must therefore be a flat object whose `op` field
        // is the discriminator. This test guards the regression.
        let s = spec();
        let obj = s.input_schema.as_object().expect("schema is object");
        assert_eq!(
            obj.get("type").and_then(|v| v.as_str()),
            Some("object"),
            "plan schema must have type=object at the root",
        );
        assert!(
            !obj.contains_key("oneOf"),
            "plan schema must not have a top-level oneOf",
        );
        assert!(
            !obj.contains_key("anyOf"),
            "plan schema must not have a top-level anyOf",
        );
        assert!(
            !obj.contains_key("allOf"),
            "plan schema must not have a top-level allOf",
        );
        let props = obj
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("plan schema must have properties");
        let op_prop = props
            .get("op")
            .and_then(|v| v.as_object())
            .expect("plan schema must have an `op` property");
        let enum_vals = op_prop
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("op must be an enum of the five op names");
        let names: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
        for expected in [
            "set",
            "update_status",
            "add_backlog",
            "promote_backlog",
            "archive",
        ] {
            assert!(
                names.contains(&expected),
                "op enum missing `{expected}`: {names:?}",
            );
        }
        let required = obj
            .get("required")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
            .unwrap_or_default();
        assert!(required.contains(&"op"), "op must be required");
    }

    #[test]
    fn input_set_deserialises() {
        let v = serde_json::json!({
            "op": "set",
            "goal": "x",
            "steps": [{"id": "01_a", "question": "q", "method": "m"}]
        });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, PlanOp::Set);
        assert_eq!(parsed.goal.as_deref(), Some("x"));
        let steps = parsed.steps.expect("steps");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].id, "01_a");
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
        assert_eq!(parsed.op, PlanOp::UpdateStatus);
        assert_eq!(parsed.step_id.as_deref(), Some("01_a"));
        assert_eq!(parsed.status.as_deref(), Some("done"));
        assert_eq!(parsed.result.as_deref(), Some("shipped"));
    }

    #[test]
    fn input_unknown_field_is_rejected() {
        // deny_unknown_fields means typos surface as BadInput, not
        // silently dropped data.
        let v = serde_json::json!({
            "op": "set",
            "goal": "x",
            "steps": [],
            "frobnicate": true
        });
        let err = serde_json::from_value::<PlanInput>(v).unwrap_err();
        assert!(err.to_string().contains("frobnicate"), "{err}");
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
        assert_eq!(parsed.op, PlanOp::PromoteBacklog);
        assert_eq!(parsed.backlog_id.as_deref(), Some("B1"));
    }

    #[test]
    fn input_archive_with_reason_round_trips() {
        let v = serde_json::json!({ "op": "archive", "reason": "completed" });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, PlanOp::Archive);
        assert_eq!(parsed.reason.as_deref(), Some("completed"));
    }
}
