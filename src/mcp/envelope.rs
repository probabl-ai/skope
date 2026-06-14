//! The lean outcome envelope returned by the advancing tools.
//!
//! Advancing tools (`skope_task` / `skope_resolve` / `skope_cancel`)
//! return a **compact index** — pointers and counts, no bodies. Bodies
//! (cell stdout, file diffs) are pulled on demand by the read tools, so
//! the host's context stays clean across a long run. See
//! `design/26-mcp-bridge.md` § *The outcome envelope (lean by design)*.

use serde::Serialize;

use crate::plans::Plan;

/// One checkpoint result: where the run stopped and what changed getting
/// there.
#[derive(Debug, Serialize)]
pub struct Outcome {
    /// `gate` — suspended at a gate (still alive); `done` — run finished;
    /// `stopped` — terminated for a reason in `reason`.
    pub status: &'static str,
    /// Journal cursor folded into this result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_id: Option<String>,
    /// Short narration (the agent's last line of text). Full bodies come
    /// from the read tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub narration: Option<String>,

    /// Present only when `status == "gate"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateInfo>,

    /// Present only when `status == "done"`: the agent's final text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,

    /// Present only when `status == "stopped"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,

    /// Compact index of work since the last checkpoint (delta, not
    /// history). `skope_changes` gives the full picture on demand.
    pub changed: ChangedIndex,
}

impl Outcome {
    pub fn gate(gate: GateInfo, since_id: Option<String>, changed: ChangedIndex) -> Self {
        Self {
            status: "gate",
            since_id,
            narration: None,
            gate: Some(gate),
            summary: None,
            reason: None,
            detail: None,
            changed,
        }
    }

    pub fn done(summary: Option<String>, since_id: Option<String>, changed: ChangedIndex) -> Self {
        Self {
            status: "done",
            since_id,
            narration: None,
            gate: None,
            summary,
            reason: None,
            detail: None,
            changed,
        }
    }

    pub fn stopped(
        reason: &'static str,
        detail: Option<String>,
        since_id: Option<String>,
        changed: ChangedIndex,
    ) -> Self {
        Self {
            status: "stopped",
            since_id,
            narration: None,
            gate: None,
            summary: None,
            reason: Some(reason),
            detail,
            changed,
        }
    }

    pub fn with_narration(mut self, narration: Option<String>) -> Self {
        self.narration = narration;
        self
    }
}

/// What the host must decide before the run continues.
#[derive(Debug, Clone, Serialize)]
pub struct GateInfo {
    pub request_id: String,
    /// `plan` for `plan.create` / `plan.finish`; `permission` for file
    /// mutations.
    pub kind: &'static str,
    pub tool: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    pub allowed_decisions: Vec<&'static str>,
    /// Raw `plan.md` markdown — inline on plan gates only, so the host
    /// decides in one round-trip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_markdown: Option<String>,
}

impl GateInfo {
    /// Build a gate from a `PermissionPending` event's fields.
    pub fn from_pending(
        request_id: String,
        tool: String,
        scope: String,
        rationale: Option<String>,
        plan: bool,
        plan_markdown: Option<String>,
    ) -> Self {
        let (kind, allowed_decisions) = if plan {
            ("plan", vec!["approve", "deny", "edit"])
        } else {
            (
                "permission",
                vec!["allow_once", "allow_session", "allow_always", "deny"],
            )
        };
        Self {
            request_id,
            kind,
            tool,
            scope,
            rationale,
            allowed_decisions,
            plan_markdown: if plan { plan_markdown } else { None },
        }
    }
}

/// Compact delta of work folded over a drain (or a wider window for
/// `skope_changes`).
#[derive(Debug, Default, Serialize)]
pub struct ChangedIndex {
    pub files: Vec<FileChange>,
    pub cells: Vec<CellChange>,
    /// Human-readable plan progress line, e.g. `2 done · 1 in_progress ·
    /// 1 planned`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_progress: Option<String>,
    /// Git commits recorded over the window (populated by `skope_changes`;
    /// the per-drain index leaves it empty for leanness).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<CommitRef>,
    pub errors: u32,
}

impl ChangedIndex {
    /// Set `plan_progress` from the current plan, if any.
    pub fn with_plan(mut self, plan: Option<&Plan>) -> Self {
        self.plan_progress = plan.map(plan_progress_line);
        self
    }
}

/// `"2 done · 1 in_progress · 1 planned · 1 abandoned"` (abandoned shown
/// only when nonzero).
pub fn plan_progress_line(plan: &Plan) -> String {
    let (done, in_progress, planned, abandoned) = plan.progress();
    let mut parts = vec![
        format!("{done} done"),
        format!("{in_progress} in_progress"),
        format!("{planned} planned"),
    ];
    if abandoned > 0 {
        parts.push(format!("{abandoned} abandoned"));
    }
    parts.join(" · ")
}

#[derive(Debug, Serialize)]
pub struct FileChange {
    pub path: String,
    /// `create` | `edit` | `delete` | `move` | `author`.
    pub op: &'static str,
    /// Destination path for `move`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub lines_added: u32,
    pub lines_removed: u32,
}

#[derive(Debug, Serialize)]
pub struct CellChange {
    pub id: String,
    pub ok: bool,
    /// `ok` | `error` | `aborted` | `timed_out`.
    pub status: &'static str,
    /// Exit code for scripts; cells have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// `cell` | `script`.
    pub kind: &'static str,
}

#[derive(Debug, Serialize)]
pub struct CommitRef {
    pub step_id: String,
    pub short_sha: String,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}
