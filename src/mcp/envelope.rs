//! The one envelope every tool returns.
//!
//! Three states, pointers and counts, and exactly one field that carries a
//! body (`plan.markdown`, on `skope_status` replies). Results travel as
//! `plan.steps[].result`; a *failing* execution attaches its own output
//! tail to `since.errors[]` so the host never has to ask for a log. See
//! `design/29-mcp-simple.md` and `design/30-mcp-schema.md`.

use schemars::JsonSchema;
use serde::Serialize;

use crate::plans::Plan;

/// What the daemon is doing now. The host's whole state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Idle,
    Running,
    Gate,
}

/// One reply. Same shape from every tool.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Envelope {
    pub state: State,
    /// Journal entry id this envelope reflects.
    pub cursor: String,
    /// Short narration, or why a run ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The agent's closing text. Present only when a run ended in this call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Every step with its status and one-line result — the report. Absent
    /// only when the session has no plan yet.
    #[serde(skip_serializing_if = "PlanView::is_empty")]
    pub plan: PlanView,
    /// Present only when `state` is `gate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<Gate>,
    /// Delta since the envelope this host last received. Absent when nothing
    /// happened in between.
    #[serde(skip_serializing_if = "Since::is_empty")]
    pub since: Since,
}

/// What the host must decide before the run continues.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Gate {
    pub kind: GateKind,
    /// `plan.create` | `plan.finish` | `file_create` | `file_edit` |
    /// `file_delete` | `file_move`.
    pub tool: String,
    /// Workspace-relative path, or empty for plan gates.
    pub scope: String,
    /// The agent's rationale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The full `plan.md` text you are deciding on. Plan gates only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_markdown: Option<String>,
    /// Not serialized: the daemon's approval id, which the host never needs
    /// (only one gate is ever pending).
    #[serde(skip)]
    pub request_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    /// `plan.create` / `plan.finish` — direction.
    Plan,
    /// A file mutation.
    Write,
}

impl Gate {
    /// Build a gate from a `PermissionPending` event's fields. Plan gates
    /// are the ones whose tool name is namespaced `plan.*`.
    pub fn new(
        request_id: String,
        tool: String,
        scope: String,
        why: Option<String>,
        plan_markdown: Option<String>,
    ) -> Self {
        let is_plan = tool.starts_with("plan.");
        Self {
            kind: if is_plan {
                GateKind::Plan
            } else {
                GateKind::Write
            },
            tool,
            scope,
            why,
            plan_markdown: if is_plan { plan_markdown } else { None },
            request_id,
        }
    }

    pub fn is_plan(&self) -> bool {
        self.kind == GateKind::Plan
    }

    /// One line for an elicitation prompt or a log.
    pub fn headline(&self) -> String {
        match (self.kind, self.scope.is_empty()) {
            (GateKind::Plan, _) => format!("approve {}?", self.tool),
            (GateKind::Write, false) => format!("allow {} on {}?", self.tool, self.scope),
            (GateKind::Write, true) => format!("allow {}?", self.tool),
        }
    }
}

/// The plan, always in the envelope. `markdown` only on `skope_status`.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct PlanView {
    /// e.g. `2 done · 1 in_progress · 1 planned`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepView>,
    /// The full `plan.md` text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
}

impl PlanView {
    pub fn is_empty(&self) -> bool {
        self.progress.is_none() && self.steps.is_empty() && self.markdown.is_none()
    }
}

/// One plan step. Mirrors `crate::plans::PlanStep`, minus the fields the
/// host has no use for.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StepView {
    /// `NN_slug`, stable for the plan's life.
    pub id: String,
    pub status: &'static str,
    /// What the step set out to answer.
    pub question: String,
    /// One-line outcome, filled when the step is done. This is the report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Why the step was abandoned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Journal entry ids that produced the outcome.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    /// Short SHA committed on `done`, when the step changed files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Delta since the host's previous envelope.
#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct Since {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<CellChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ErrorInfo>,
}

impl Since {
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.files.is_empty() && self.errors.is_empty()
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CellChange {
    pub id: String,
    pub ok: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FileChange {
    pub path: String,
    /// `create` | `edit` | `delete` | `move` | `author`.
    pub op: &'static str,
    /// Destination path, `op=move` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Lines added.
    #[serde(rename = "+", skip_serializing_if = "is_zero")]
    pub added: u32,
    /// Lines removed.
    #[serde(rename = "-", skip_serializing_if = "is_zero")]
    pub removed: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A failure, with its own output tail so the host needs no follow-up call.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ErrorInfo {
    pub message: String,
    /// The failing execution, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Its last lines of output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}

impl ErrorInfo {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            id: None,
            tail: None,
        }
    }

    pub fn with_tail(message: impl Into<String>, id: impl Into<String>, tail: String) -> Self {
        Self {
            message: message.into(),
            id: Some(id.into()),
            tail: if tail.is_empty() { None } else { Some(tail) },
        }
    }
}

/// Project a `Plan` into the envelope view. `markdown` is only rendered
/// when asked for, so a waiting call never carries the whole file.
pub fn plan_view(plan: Option<&Plan>, markdown: bool) -> PlanView {
    let Some(plan) = plan else {
        return PlanView::default();
    };
    PlanView {
        progress: Some(progress_line(plan)),
        steps: plan
            .steps
            .iter()
            .map(|s| StepView {
                id: s.id.clone(),
                status: s.status.as_str(),
                question: s.question.clone(),
                result: none_if_empty(&s.result),
                reason: none_if_empty(&s.reason),
                refs: s.refs.clone(),
                commit: none_if_empty(&s.commit_sha),
            })
            .collect(),
        markdown: markdown.then(|| crate::plans::render(plan)),
    }
}

fn none_if_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

/// `"2 done · 1 in_progress · 1 planned"` (`abandoned` shown only when
/// nonzero).
pub fn progress_line(plan: &Plan) -> String {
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

/// The last `n` lines of a blob, for a failure tail.
pub fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let start = lines.len().saturating_sub(n);
    let mut out = String::new();
    if start > 0 {
        out.push_str(&format!("… {} earlier lines elided …\n", start));
    }
    out.push_str(&lines[start..].join("\n"));
    out
}

/// Trim narration to one short line.
pub fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::{PlanStep, StepStatus};

    fn step(id: &str, status: StepStatus, result: &str) -> PlanStep {
        PlanStep {
            id: id.into(),
            status,
            question: "q".into(),
            method: "m".into(),
            risks: String::new(),
            result: result.into(),
            refs: vec!["01JB".into()],
            reason: String::new(),
            commit_sha: "a1b2c3d".into(),
            sync_commit_sha: String::new(),
        }
    }

    fn plan() -> Plan {
        Plan {
            goal: "g".into(),
            created_at: String::new(),
            approved_at: String::new(),
            steps: vec![
                step("01_baseline", StepStatus::Done, "acc 0.79"),
                step("02_tune", StepStatus::Planned, ""),
            ],
            finished: false,
            finish_summary: String::new(),
        }
    }

    #[test]
    fn plan_view_carries_results_and_omits_markdown_by_default() {
        let v = plan_view(Some(&plan()), false);
        assert_eq!(
            v.progress.as_deref(),
            Some("1 done · 0 in_progress · 1 planned")
        );
        assert_eq!(v.steps.len(), 2);
        assert_eq!(v.steps[0].status, "done");
        assert_eq!(v.steps[0].result.as_deref(), Some("acc 0.79"));
        assert_eq!(v.steps[0].commit.as_deref(), Some("a1b2c3d"));
        // A planned step has no result yet, and no `result` key at all.
        assert!(v.steps[1].result.is_none());
        assert!(v.markdown.is_none());
    }

    #[test]
    fn plan_view_renders_markdown_on_request() {
        let v = plan_view(Some(&plan()), true);
        assert!(v.markdown.unwrap_or_default().contains("01_baseline"));
    }

    #[test]
    fn an_absent_plan_is_absent_from_the_envelope() {
        assert!(plan_view(None, true).is_empty());
        // …and a plan with steps is not, even before any of them is done.
        assert!(!plan_view(Some(&plan()), false).is_empty());
    }

    #[test]
    fn gate_kind_follows_the_tool_namespace() {
        let g = Gate::new(
            "r1".into(),
            "plan.create".into(),
            String::new(),
            None,
            Some("# Plan".into()),
        );
        assert!(g.is_plan());
        assert_eq!(g.plan_markdown.as_deref(), Some("# Plan"));

        // A write gate never carries plan markdown, even if offered one.
        let w = Gate::new(
            "r2".into(),
            "file_edit".into(),
            "src/model.py".into(),
            Some("add split".into()),
            Some("ignored".into()),
        );
        assert_eq!(w.kind, GateKind::Write);
        assert!(w.plan_markdown.is_none());
        assert_eq!(w.headline(), "allow file_edit on src/model.py?");
    }

    #[test]
    fn file_change_omits_zero_line_counts() {
        let v = serde_json::to_value(FileChange {
            path: "a.py".into(),
            op: "create",
            to: None,
            added: 40,
            removed: 0,
        })
        .expect("serialize");
        assert_eq!(v["+"], 40);
        assert!(v.get("-").is_none(), "zero removals should be omitted: {v}");
    }

    #[test]
    fn tail_keeps_the_end_and_marks_elision() {
        let text = (1..=30)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let t = tail_lines(&text, 5);
        assert!(t.starts_with("… 25 earlier lines elided …"), "{t}");
        assert!(t.ends_with("30"), "{t}");
        // Short input is returned whole, with no marker.
        assert_eq!(tail_lines("a\nb\n", 5), "a\nb");
        assert_eq!(tail_lines("", 5), "");
    }

    #[test]
    fn truncate_caps_long_text() {
        assert_eq!(truncate("  hello world  ", 5), "hello…");
        assert_eq!(truncate("short", 50), "short");
    }
}
