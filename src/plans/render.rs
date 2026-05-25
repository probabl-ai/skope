//! Deterministic markdown writer for `plan.md`.
//!
//! The contract: parsing the output of `render(p)` reproduces a `Plan`
//! semantically equal to `p` (modulo non-content fields like
//! `history_raw`).

use crate::plans::types::{Plan, PlanStep, StepStatus};

pub fn render(plan: &Plan) -> String {
    let mut out = String::new();
    out.push_str("# Plan\n\n");

    render_status(plan, &mut out);
    out.push('\n');
    render_steps(plan, &mut out);

    if !plan.backlog.is_empty() {
        out.push('\n');
        out.push_str("## Backlog\n");
        for b in &plan.backlog {
            if b.source.is_empty() {
                out.push_str(&format!("- {}: {}\n", b.id, b.item));
            } else {
                out.push_str(&format!("- {}: {} — {}\n", b.id, b.item, b.source));
            }
        }
    }

    if !plan.history_raw.is_empty() {
        out.push('\n');
        out.push_str("## History\n");
        out.push_str(plan.history_raw.trim_end());
        out.push('\n');
    }

    out
}

fn render_status(plan: &Plan, out: &mut String) {
    out.push_str("## Status\n");
    let goal = if plan.goal.is_empty() {
        "—".to_string()
    } else {
        plan.goal.clone()
    };
    out.push_str(&format!("- Goal: {goal}\n"));
    if !plan.created_at.is_empty() {
        out.push_str(&format!("- Created: {}\n", plan.created_at));
    }
    if !plan.approved_at.is_empty() {
        out.push_str(&format!("- Approved: {}\n", plan.approved_at));
    }
    let active = plan
        .active_step()
        .map(|s| s.id.clone())
        .unwrap_or_else(|| "none".to_string());
    out.push_str(&format!("- Active step: {active}\n"));
    let (done, in_p, planned, abandoned) = plan.progress();
    out.push_str(&format!(
        "- Progress: {done} done · {in_p} in_progress · {planned} planned · {abandoned} abandoned\n",
    ));
}

fn render_steps(plan: &Plan, out: &mut String) {
    out.push_str("## Steps\n");
    if plan.steps.is_empty() {
        out.push('\n');
        return;
    }
    for s in &plan.steps {
        out.push('\n');
        render_step(s, out);
    }
}

fn render_step(s: &PlanStep, out: &mut String) {
    let status_str = s.status.as_str();
    out.push_str(&format!("### {} — {}\n", s.id, status_str));
    out.push_str(&format!("**Question:** {}\n", placeholder(&s.question)));
    out.push_str(&format!("**Method:** {}\n", placeholder(&s.method)));
    out.push_str(&format!("**Risks:** {}\n", placeholder(&s.risks)));
    if s.status == StepStatus::Done || !s.result.is_empty() {
        out.push_str(&format!("**Result:** {}\n", placeholder(&s.result)));
    }
    if !s.refs.is_empty() || s.status == StepStatus::Done {
        let refs = if s.refs.is_empty() {
            "—".to_string()
        } else {
            s.refs.join(", ")
        };
        out.push_str(&format!("**Refs:** {refs}\n"));
    }
    if s.status == StepStatus::Abandoned || !s.reason.is_empty() {
        out.push_str(&format!("**Reason:** {}\n", placeholder(&s.reason)));
    }
}

fn placeholder(s: &str) -> String {
    if s.trim().is_empty() {
        "—".to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::parse::parse;
    use crate::plans::types::{BacklogItem, PlanStep, StepStatus};

    #[test]
    fn round_trips_canonical_plan() {
        let plan = Plan {
            goal: "find the baseline".into(),
            created_at: "2026-05-25T10:00:00Z".into(),
            approved_at: "auto (L3)".into(),
            steps: vec![
                PlanStep {
                    id: "01_load".into(),
                    status: StepStatus::Done,
                    question: "can we load it?".into(),
                    method: "pd.read_csv".into(),
                    risks: "none".into(),
                    result: "50k rows".into(),
                    refs: vec!["01HQM".into(), "01HQN".into()],
                    reason: String::new(),
                },
                PlanStep {
                    id: "02_baseline".into(),
                    status: StepStatus::InProgress,
                    question: "AUC?".into(),
                    method: "HGB".into(),
                    risks: "imbalance".into(),
                    result: String::new(),
                    refs: Vec::new(),
                    reason: String::new(),
                },
            ],
            backlog: vec![BacklogItem {
                id: "B1".into(),
                item: "log target".into(),
                source: "diagnostic".into(),
            }],
            history_raw: String::new(),
        };

        let md = render(&plan);
        let res = parse(&md);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.plan, plan);
    }

    #[test]
    fn empty_plan_renders_without_panic() {
        let plan = Plan::default();
        let md = render(&plan);
        assert!(md.contains("# Plan"));
        assert!(md.contains("## Status"));
        assert!(md.contains("## Steps"));
    }
}
