//! Plan data shapes. All `Serialize` for WS broadcast.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Lifecycle status of one step.
///
/// ```text
/// planned → approved → in_progress → done
///                                  ↘ abandoned
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Planned,
    Approved,
    InProgress,
    Done,
    Abandoned,
}

impl StepStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepStatus::Planned => "planned",
            StepStatus::Approved => "approved",
            StepStatus::InProgress => "in_progress",
            StepStatus::Done => "done",
            StepStatus::Abandoned => "abandoned",
        }
    }

    /// Lenient string parse used by the markdown reader. Unknown values
    /// coerce to `Planned` and surface a warning at the parser layer.
    pub fn from_lenient(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "planned" => Self::Planned,
            "approved" => Self::Approved,
            "in_progress" | "in-progress" => Self::InProgress,
            "done" => Self::Done,
            "abandoned" => Self::Abandoned,
            _ => return None,
        })
    }
}

/// One step in the plan. `id` is `NN_slug` (zero-padded ordinal + slug),
/// stable for the lifetime of the plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub status: StepStatus,
    pub question: String,
    pub method: String,
    pub risks: String,
    /// One-line summary of what the step produced (filled on `done`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    /// Raw ULIDs of notebook entries that produced the step's outcome.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    /// Required when status is `abandoned`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// Short SHA of the commit produced on `InProgress → Done`. Empty
    /// when the step has no commit yet, or when the step produced no
    /// file changes. See `design/18-git-integration.md`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub commit_sha: String,
    /// Short SHA of the pre-step "sync" commit recorded on
    /// `Approved → InProgress` when the working tree was dirty.
    /// Empty when the tree was clean (no sync commit needed).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sync_commit_sha: String,
}

/// The full plan as the agent and UI see it.
///
/// Per `design/16-planning.md` v2: plan carries only commitments
/// (Status + Steps). Free-floating ideas live in a separate workspace
/// artifact; see `design/17-backlog.md` and `src/backlog/`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub goal: String,
    /// RFC3339, set when the plan is first written.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_at: String,
    /// RFC3339 when approved at L2, the literal string `auto (L3)` when
    /// L3-approved, or `pending` while awaiting L2 user input.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub approved_at: String,
    pub steps: Vec<PlanStep>,
    /// True once `plan.finish` has been called (or the plan auto-idled
    /// with all steps `done|abandoned`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub finished: bool,
    /// One-line summary the agent supplied at `plan.finish`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub finish_summary: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Plan {
    /// Step pointed to by `Active step:` semantics (the single
    /// `in_progress` step, if any).
    pub fn active_step(&self) -> Option<&PlanStep> {
        self.steps
            .iter()
            .find(|s| s.status == StepStatus::InProgress)
    }

    /// Counts by status for the Status section's `Progress:` line.
    pub fn progress(&self) -> (usize, usize, usize, usize) {
        let mut done = 0;
        let mut in_progress = 0;
        let mut planned = 0;
        let mut abandoned = 0;
        for s in &self.steps {
            match s.status {
                StepStatus::Done => done += 1,
                StepStatus::InProgress => in_progress += 1,
                StepStatus::Planned | StepStatus::Approved => planned += 1,
                StepStatus::Abandoned => abandoned += 1,
            }
        }
        (done, in_progress, planned, abandoned)
    }

    /// True when every step is `done` or `abandoned` (plan complete idle
    /// state).
    pub fn is_complete(&self) -> bool {
        !self.steps.is_empty()
            && self
                .steps
                .iter()
                .all(|s| matches!(s.status, StepStatus::Done | StepStatus::Abandoned))
    }

    pub fn step(&self, id: &str) -> Option<&PlanStep> {
        self.steps.iter().find(|s| s.id == id)
    }

    pub fn step_mut(&mut self, id: &str) -> Option<&mut PlanStep> {
        self.steps.iter_mut().find(|s| s.id == id)
    }
}

/// A non-fatal issue the parser noticed while reading `plan.md`. Surfaced
/// to the agent in the next-turn context and to the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanWarning {
    /// `step:<id>` / `backlog:<id>` / `status` / `header` / etc.
    pub scope: String,
    pub message: String,
}

impl PlanWarning {
    pub fn new(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            message: message.into(),
        }
    }
}
