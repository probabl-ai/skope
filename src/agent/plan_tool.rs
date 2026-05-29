//! `plan` tool — the three-op surface on top of `plans::PlanStore`.
//!
//! See `design/16-planning.md` v2. The tool takes one of three ops
//! (`create` | `update` | `finish`), mutates the on-disk `plan.md`,
//! appends a journal entry, and broadcasts a `PlanUpdated` live event.
//!
//! Backlog management was previously folded in here; it now lives in
//! the dedicated `backlog` tool (see `src/backlog/` and
//! `design/17-backlog.md`).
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
//! | op       | L2            | L3   |
//! | -------- | ------------- | ---- |
//! | create   | user approval | auto |
//! | update   | auto          | auto |
//! | finish   | user approval | auto |

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::agent::provider::ToolSpec;
use crate::agent::tools::{schema, xml_escape, ToolError, ToolOutcome};
use crate::core::session::{LiveEvent, PermissionOutcome};
use crate::core::SessionHandle;
use crate::fs::journal::{EntryKind, GitCommitKind};
use crate::git::{commit_msg, hooks, CommitOutcome, GitRepo};
use crate::permissions::{Autonomy, PermissionRequest};
use crate::plans::{Plan, PlanStep, PlanStoreError, StepStatus};

// --- inputs -------------------------------------------------------------

/// Discriminator for the three plan ops. Serialised as a snake_case
/// string; renders as a flat string-enum in the schema (no oneOf).
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanOp {
    Create,
    Update,
    Finish,
}

/// Flat input. Each `op` value uses a different subset of the
/// per-op fields; the dispatcher enforces that the right fields are
/// present per op.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanInput {
    /// Which plan operation to perform. Required.
    pub op: PlanOp,

    // --- per-op fields, all optional at the schema level ---
    /// `create` only: one sentence describing what success looks like.
    #[serde(default)]
    pub goal: Option<String>,
    /// `create` only: ordered list of plan steps.
    #[serde(default)]
    pub steps: Option<Vec<StepInput>>,
    /// `create` only: `B<N>` backlog ids folded into this plan. Each is
    /// auto-dropped (reason: folded into plan) so it doesn't drift back.
    #[serde(default)]
    pub from_backlog: Option<Vec<String>>,

    /// `update`: the step id to act on.
    #[serde(default)]
    pub step_id: Option<String>,
    /// `update` only: new status
    /// (`planned` / `approved` / `in_progress` / `done` / `abandoned`).
    #[serde(default)]
    pub status: Option<String>,
    /// `update` only: required when `status="done"`. One-line headline
    /// of what the step produced.
    #[serde(default)]
    pub result: Option<String>,
    /// `update` only: journal entry ULIDs that produced the result.
    #[serde(default)]
    pub refs: Option<Vec<String>>,
    /// `update` only, when `status="abandoned"`: required reason text.
    #[serde(default)]
    pub reason: Option<String>,

    /// `finish` only: one-line summary the agent reports.
    #[serde(default)]
    pub summary: Option<String>,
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
    crate::agent::util::req(field, "plan", op, name)
}

// --- registry entry -----------------------------------------------------

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "plan".into(),
        description: "Manage the session plan in `plan.md`. One required field `op` (string) selects which operation to perform; the other fields are op-specific.\n\nOps and their required fields:\n- `create` — create or replace the whole plan. Requires `goal` (string) and `steps` (array of {id, question, method, risks?}). Optional `from_backlog` (array of `B<N>` ids) folds those backlog items into the plan and auto-drops them (reason: folded into plan), so no separate `backlog.drop` call is needed. At L2 this prompts the user for approval.\n- `update` — transition one step. Requires `step_id` and `status` (one of `planned` | `approved` | `in_progress` | `done` | `abandoned`). `result` is required when `status=\"done\"`; `reason` is required when `status=\"abandoned\"`. `refs` (array of journal entry ULIDs) is optional.\n- `finish` — close the current plan with a summary the user confirms. Requires `summary`. At L2 this prompts the user for approval.\n\nThe first call before any write/multi-cell work must be `create`; the agent then works steps in order, transitioning each to `in_progress` then `done` (or `abandoned`). After `finish`, the agent should call `backlog.read` to suggest the next direction.".into(),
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
        from_backlog,
        step_id,
        status,
        result,
        refs,
        reason,
        summary,
    } = parsed;
    match op {
        PlanOp::Create => {
            let goal = match req(goal, "create", "goal") {
                Ok(g) => g,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::create::?".into())),
            };
            let steps = match req(steps, "create", "steps") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::create::?".into())),
            };
            run_create(state, goal, steps, from_backlog.unwrap_or_default()).await
        }
        PlanOp::Update => {
            let step_id = match req(step_id, "update", "step_id") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::update::?".into())),
            };
            let status = match req(status, "update", "status") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::update::?".into())),
            };
            run_update(state, step_id, status, result, refs, reason).await
        }
        PlanOp::Finish => {
            let summary = match req(summary, "finish", "summary") {
                Ok(s) => s,
                Err(e) => return Ok(ToolOutcome::err(e, "plan::finish::?".into())),
            };
            run_finish(state, summary).await
        }
    }
}

// --- ops ----------------------------------------------------------------

async fn run_create(
    state: &SessionHandle,
    goal: String,
    steps: Vec<StepInput>,
    from_backlog: Vec<String>,
) -> Result<ToolOutcome> {
    let doom = format!("plan::create::{}::{}", goal, steps.len());

    if goal.trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "plan.create: `goal` is required".into(),
            },
            doom,
        ));
    }
    if steps.is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "plan.create: at least one step is required".into(),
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
                    message: "plan.create: step id must not be empty".into(),
                },
                doom,
            ));
        }
        if !seen.insert(s.id.clone()) {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: format!("plan.create: duplicate step id `{}`", s.id),
                },
                doom,
            ));
        }
    }

    // Multi-line rationale so the L2 approval card shows the full plan.
    let mut rationale = format!("Goal: {goal}\n\nSteps ({}):", steps.len());
    for (i, s) in steps.iter().enumerate() {
        let q = s.question.trim();
        rationale.push_str(&format!("\n  {}. {} — {q}", i + 1, s.id));
    }

    // Render the proposed plan as markdown so a client can pre-seed its
    // editor. Timestamps are recomputed inside the action on approval;
    // this preview only needs to be human-editable.
    let preview_plan = Plan {
        goal: goal.clone(),
        created_at: rfc3339_now(),
        approved_at: "pending".into(),
        steps: steps
            .iter()
            .map(|s| PlanStep {
                id: s.id.clone(),
                status: StepStatus::Planned,
                question: s.question.clone(),
                method: s.method.clone(),
                risks: s.risks.clone().unwrap_or_default(),
                result: String::new(),
                refs: Vec::new(),
                reason: String::new(),
                commit_sha: String::new(),
                sync_commit_sha: String::new(),
            })
            .collect(),
        finished: false,
        finish_summary: String::new(),
    };
    let req = PermissionRequest {
        tool: "plan.create".into(),
        scope: goal.clone(),
        rationale: Some(rationale),
        require_approval: false,
        plan_approval: true,
        plan_markdown: Some(crate::plans::render(&preview_plan)),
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

        let created_at = if existing.created_at.is_empty() || replaced {
            // New plan: stamp a fresh created_at. (Replacing a plan also
            // resets the timestamp; the prior plan is recorded in the
            // journal stream.)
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
                    commit_sha: String::new(),
                    sync_commit_sha: String::new(),
                })
                .collect(),
            finished: false,
            finish_summary: String::new(),
        };

        if let Err(e) = store.save(&new_plan) {
            return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone()));
        }

        let entry = state_for_action
            .append(EntryKind::PlanCreated {
                goal: goal.clone(),
                step_count: steps.len(),
                version,
                replaced_previous: replaced,
            })
            .await
            .ok();

        broadcast_plan(&state_for_action);

        // Fold-drop any backlog items the agent rolled into this plan so
        // they don't drift back into future `backlog.read`s.
        let fold_reason = format!("folded into plan: {}", truncate(&goal, 80));
        let folded =
            crate::agent::backlog_tool::fold_into_plan(&state_for_action, &from_backlog, &fold_reason)
                .await;
        let folded_attr = if folded.is_empty() {
            String::new()
        } else {
            format!(" folded=\"{}\"", xml_escape(&folded.join(",")))
        };

        let xml = format!(
            "<plan_created version=\"{}\" steps=\"{}\"{}{}><goal>{}</goal></plan_created>",
            version,
            steps.len(),
            if replaced { " replaced=\"true\"" } else { "" },
            folded_attr,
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

async fn run_update(
    state: &SessionHandle,
    step_id: String,
    status: String,
    result: Option<String>,
    refs: Option<Vec<String>>,
    reason: Option<String>,
) -> Result<ToolOutcome> {
    let doom = format!("plan::update::{step_id}::{status}");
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

    let from_status = match plan.step(&step_id) {
        Some(s) => s.status,
        None => {
            return Ok(ToolOutcome::err(
                ToolError::UnknownStep {
                    step_id: step_id.clone(),
                },
                doom,
            ))
        }
    };
    let from = from_status.as_str().to_string();

    // Stage the mutated step in-memory so commit-message generation
    // (Done case) sees the freshly-supplied result/refs/reason. We may
    // still abort the transition below — in that case the on-disk plan
    // remains unchanged.
    {
        let Some(step) = plan.step_mut(&step_id) else {
            return Ok(ToolOutcome::err(
                ToolError::UnknownStep {
                    step_id: step_id.clone(),
                },
                doom,
            ));
        };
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

    // Plan-step → git binding. Two triggers fire here; everything else
    // is a transition with no commit side-effect. See
    // `design/18-git-integration.md`.
    let git = state.git().clone();
    let mut sync_commit: Option<CommitOutcome> = None;
    let mut step_commit: Option<CommitOutcome> = None;

    let entering_in_progress = matches!(new_status, StepStatus::InProgress)
        && !matches!(from_status, StepStatus::InProgress);
    let leaving_to_done =
        matches!(new_status, StepStatus::Done) && matches!(from_status, StepStatus::InProgress);

    if entering_in_progress {
        match maybe_sync_commit(&git, &step_id) {
            Ok(outcome) => sync_commit = outcome,
            Err(e) => {
                return Ok(ToolOutcome::err(
                    ToolError::ExecutionFailed {
                        stage: "git_sync_commit",
                        message: format!("{e:#}"),
                    },
                    doom,
                ));
            }
        }
        if let Some(sc) = sync_commit.as_ref() {
            if let Some(step) = plan.step_mut(&step_id) {
                step.sync_commit_sha = sc.short_sha.clone();
            }
        }
    } else if leaving_to_done {
        let Some(step_snapshot) = plan.step(&step_id).cloned() else {
            return Ok(ToolOutcome::err(
                ToolError::UnknownStep {
                    step_id: step_id.clone(),
                },
                doom,
            ));
        };
        match run_step_commit(state, &git, &step_id, &step_snapshot).await {
            StepCommitOutcome::Ok(outcome) => {
                if let Some(c) = outcome.as_ref() {
                    if let Some(step) = plan.step_mut(&step_id) {
                        step.commit_sha = c.short_sha.clone();
                    }
                }
                step_commit = outcome;
            }
            StepCommitOutcome::HooksFailed { details } => {
                // Abandon the transition: do not persist the new
                // status. Surface the failure to the agent.
                let _ = state
                    .append(EntryKind::GitCommitFailed {
                        kind: GitCommitKind::Step,
                        step_id: step_id.clone(),
                        reason: "pre-commit hooks rejected the change".into(),
                        details: details.clone(),
                    })
                    .await;
                broadcast_plan(state);
                return Ok(ToolOutcome::err(
                    ToolError::InvalidPlanTransition {
                        message: format!(
                            "pre-commit hooks rejected the commit; step {step_id} remains in_progress. See git_commit_failed entry."
                        ),
                    },
                    doom,
                ));
            }
            StepCommitOutcome::CommitFailed { message } => {
                return Ok(ToolOutcome::err(
                    ToolError::ExecutionFailed {
                        stage: "git_step_commit",
                        message,
                    },
                    doom,
                ));
            }
        }
    }

    if let Err(e) = store.save(&plan) {
        return Ok(ToolOutcome::err(plan_store_err(e), doom));
    }

    let entry = state
        .append(EntryKind::PlanUpdated {
            step_id: step_id.clone(),
            from,
            to: new_status.as_str().into(),
            result: result.clone(),
            refs: refs.clone().unwrap_or_default(),
            reason: reason.clone(),
        })
        .await
        .ok();

    if let Some(c) = sync_commit {
        let _ = state
            .append(EntryKind::GitCommit {
                sha: c.sha,
                short_sha: c.short_sha,
                kind: GitCommitKind::Sync,
                step_id: step_id.clone(),
                message: c.message,
                files: c.files,
            })
            .await;
    }
    if let Some(c) = step_commit {
        let _ = state
            .append(EntryKind::GitCommit {
                sha: c.sha,
                short_sha: c.short_sha,
                kind: GitCommitKind::Step,
                step_id: step_id.clone(),
                message: c.message,
                files: c.files,
            })
            .await;
    }

    broadcast_plan(state);

    // On a step completing, reinforce park-on-notice in-band: a step is a
    // natural checkpoint to flush anything off-plan the work surfaced. The
    // reminder is conditional — it costs nothing if there's nothing to park.
    let xml = if matches!(new_status, StepStatus::Done) {
        format!(
            "<plan_updated step=\"{}\" to=\"done\"><backlog_reminder>If this step surfaced anything the plan won't address (a diagnostic finding, a methodology concern, a stray idea), call backlog(op=\"add\") now before starting the next step.</backlog_reminder></plan_updated>",
            xml_escape(&step_id),
        )
    } else {
        format!(
            "<plan_updated step=\"{}\" to=\"{}\"/>",
            xml_escape(&step_id),
            new_status.as_str(),
        )
    };
    Ok(ToolOutcome::ok(xml, doom, entry.map(|e| e.id)))
}

/// Outcome of `run_step_commit`: either we got a commit (or None for
/// empty diff), or hooks rejected the change, or libgit2 failed.
enum StepCommitOutcome {
    Ok(Option<CommitOutcome>),
    HooksFailed { details: String },
    CommitFailed { message: String },
}

/// Run pre-commit hooks (with restage-once) and then commit the step's
/// changes. Returns `Ok(None)` when the tree is clean (cell-only step
/// with no file changes).
async fn run_step_commit(
    _state: &SessionHandle,
    git: &GitRepo,
    step_id: &str,
    step: &PlanStep,
) -> StepCommitOutcome {
    let _ = step_id;
    let root = git.root().to_path_buf();
    // First hook pass.
    let first = match hooks::run_once(&root) {
        Ok(o) => o,
        Err(e) => {
            return StepCommitOutcome::CommitFailed {
                message: format!("hooks: {e:#}"),
            }
        }
    };
    match first {
        hooks::HookRunOutcome::Clean | hooks::HookRunOutcome::Skipped => {}
        hooks::HookRunOutcome::Modified { .. } => {
            // Re-stage and retry exactly once. The retry is allowed to
            // pass cleanly *or* to fail; a second Modified means a
            // formatter is unstable, which we treat as failure.
            let retry = match hooks::run_once(&root) {
                Ok(o) => o,
                Err(e) => {
                    return StepCommitOutcome::CommitFailed {
                        message: format!("hooks (retry): {e:#}"),
                    }
                }
            };
            match retry {
                hooks::HookRunOutcome::Clean | hooks::HookRunOutcome::Skipped => {}
                hooks::HookRunOutcome::Modified { stdout, stderr }
                | hooks::HookRunOutcome::Failed { stdout, stderr } => {
                    return StepCommitOutcome::HooksFailed {
                        details: combine_streams(&stdout, &stderr),
                    };
                }
            }
        }
        hooks::HookRunOutcome::Failed { stdout, stderr } => {
            return StepCommitOutcome::HooksFailed {
                details: combine_streams(&stdout, &stderr),
            };
        }
    }

    let message = commit_msg::step_message(step);
    match git.commit_all(&message) {
        Ok(outcome) => StepCommitOutcome::Ok(outcome),
        Err(e) => StepCommitOutcome::CommitFailed {
            message: format!("{e:#}"),
        },
    }
}

/// Sync-commit on entering `in_progress`: only commits if the tree was
/// already dirty. Returns `Ok(None)` when there was nothing to sync.
pub(crate) fn maybe_sync_commit(
    git: &GitRepo,
    step_id: &str,
) -> anyhow::Result<Option<CommitOutcome>> {
    if !git.is_dirty()? {
        return Ok(None);
    }
    let msg = commit_msg::sync_message(step_id);
    git.commit_all(&msg)
}

fn combine_streams(stdout: &str, stderr: &str) -> String {
    let mut s = String::new();
    if !stdout.is_empty() {
        s.push_str(stdout.trim_end());
    }
    if !stderr.is_empty() {
        if !s.is_empty() {
            s.push('\n');
        }
        s.push_str(stderr.trim_end());
    }
    s
}

async fn run_finish(state: &SessionHandle, summary: String) -> Result<ToolOutcome> {
    let doom = format!("plan::finish::{summary}");
    if summary.trim().is_empty() {
        return Ok(ToolOutcome::err(
            ToolError::BadInput {
                message: "plan.finish: `summary` is required".into(),
            },
            doom,
        ));
    }

    let rationale = format!("Finish current plan.\n\nSummary: {summary}");
    let plan_markdown = state
        .plan_store()
        .current()
        .ok()
        .map(|(plan, _)| crate::plans::render(&plan));
    let req = PermissionRequest {
        tool: "plan.finish".into(),
        scope: summary.clone(),
        rationale: Some(rationale),
        require_approval: false,
        plan_approval: true,
        plan_markdown,
    };

    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let summary_clone = summary.clone();
    let action = move || async move {
        let store = state_for_action.plan_store().clone();
        let (mut plan, _) = match store.current() {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone())),
        };
        if plan.steps.is_empty() && plan.goal.is_empty() {
            return Ok(ToolOutcome::err(
                ToolError::NoActivePlan,
                doom_for_action.clone(),
            ));
        }
        plan.finished = true;
        plan.finish_summary = summary_clone.clone();
        if let Err(e) = store.save(&plan) {
            return Ok(ToolOutcome::err(plan_store_err(e), doom_for_action.clone()));
        }
        let entry = state_for_action
            .append(EntryKind::PlanFinished {
                summary: summary_clone.clone(),
            })
            .await
            .ok();
        broadcast_plan(&state_for_action);
        let xml = format!(
            "<plan_finished><summary>{}</summary></plan_finished>",
            xml_escape(&summary_clone),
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

// --- helpers ------------------------------------------------------------

use crate::agent::util::rfc3339_now;

/// Truncate to at most `max` chars (char-boundary safe), appending `…`
/// when clipped. Used to keep the fold-drop reason line tidy.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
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
        let s = spec();
        let obj = s.input_schema.as_object().expect("schema is object");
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
            .expect("op must be an enum of the three op names");
        let names: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
        for expected in ["create", "update", "finish"] {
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
    fn input_create_deserialises() {
        let v = serde_json::json!({
            "op": "create",
            "goal": "x",
            "steps": [{"id": "01_a", "question": "q", "method": "m"}]
        });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, PlanOp::Create);
        assert_eq!(parsed.goal.as_deref(), Some("x"));
        let steps = parsed.steps.expect("steps");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].id, "01_a");
    }

    #[test]
    fn input_update_deserialises() {
        let v = serde_json::json!({
            "op": "update",
            "step_id": "01_a",
            "status": "done",
            "result": "shipped"
        });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, PlanOp::Update);
        assert_eq!(parsed.step_id.as_deref(), Some("01_a"));
        assert_eq!(parsed.status.as_deref(), Some("done"));
        assert_eq!(parsed.result.as_deref(), Some("shipped"));
    }

    #[test]
    fn input_finish_deserialises() {
        let v = serde_json::json!({ "op": "finish", "summary": "all done, AUC 0.82" });
        let parsed: PlanInput = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.op, PlanOp::Finish);
        assert_eq!(parsed.summary.as_deref(), Some("all done, AUC 0.82"));
    }

    #[test]
    fn input_unknown_field_is_rejected() {
        let v = serde_json::json!({
            "op": "create",
            "goal": "x",
            "steps": [],
            "frobnicate": true
        });
        let err = serde_json::from_value::<PlanInput>(v).unwrap_err();
        assert!(err.to_string().contains("frobnicate"), "{err}");
    }

    // --- git-integration unit tests -------------------------------------

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering as AOrd};
    use std::time::{SystemTime, UNIX_EPOCH};

    static GIT_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn fresh_repo() -> (PathBuf, GitRepo) {
        let pid = std::process::id();
        let n = GIT_TMP_COUNTER.fetch_add(1, AOrd::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("skope-plan-git-{pid}-{nanos}-{n}"));
        std::fs::create_dir_all(&p).unwrap();
        let g = GitRepo::new(p.clone());
        g.ensure().unwrap();
        // Absorb the baseline .gitignore so the tree is clean.
        g.commit_all("chore: bootstrap").unwrap();
        (p, g)
    }

    fn cleanup(p: &PathBuf) {
        let _ = std::fs::remove_dir_all(p);
    }

    fn step(id: &str, status: StepStatus, question: &str, result: &str) -> PlanStep {
        PlanStep {
            id: id.into(),
            status,
            question: question.into(),
            method: "m".into(),
            risks: String::new(),
            result: result.into(),
            refs: Vec::new(),
            reason: String::new(),
            commit_sha: String::new(),
            sync_commit_sha: String::new(),
        }
    }

    #[test]
    fn maybe_sync_commit_skips_clean_tree() {
        let (p, g) = fresh_repo();
        let out = maybe_sync_commit(&g, "01_a").unwrap();
        assert!(out.is_none(), "clean tree → no commit");
        cleanup(&p);
    }

    #[test]
    fn maybe_sync_commit_captures_dirty_tree() {
        let (p, g) = fresh_repo();
        std::fs::write(p.join("scratch.txt"), "wip\n").unwrap();
        let out = maybe_sync_commit(&g, "02_b").unwrap();
        let c = out.expect("dirty tree → sync commit");
        assert!(c.message.contains("pre 02_b"), "msg: {}", c.message);
        assert!(!g.is_dirty().unwrap(), "post-commit clean");
        cleanup(&p);
    }

    #[tokio::test]
    async fn run_step_commit_clean_when_no_hooks() {
        // No .pre-commit-config.yaml → hooks::run_once returns Skipped,
        // we proceed to commit_all. We don't have a SessionHandle here;
        // test the pure helpers chain directly.
        let (p, g) = fresh_repo();
        std::fs::write(p.join("a.py"), "print('a')\n").unwrap();
        let s = step(
            "03_c",
            StepStatus::InProgress,
            "Compute baseline AUC",
            "AUC=0.82",
        );
        // Mimic what run_step_commit does end-to-end.
        let hooks_outcome = hooks::run_once(g.root()).unwrap();
        assert!(matches!(
            hooks_outcome,
            hooks::HookRunOutcome::Skipped | hooks::HookRunOutcome::Clean
        ));
        let msg = commit_msg::step_message(&s);
        let c = g.commit_all(&msg).unwrap().expect("step commit");
        assert!(c.message.starts_with("feat(03_c):") || c.message.starts_with("data(03_c):"));
        assert!(c.message.contains("AUC=0.82"));
        cleanup(&p);
    }
}
