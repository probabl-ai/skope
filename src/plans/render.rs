//! Deterministic markdown writer for `plan.md`.
//!
//! The contract: parsing the output of `render(p)` reproduces a `Plan`
//! semantically equal to `p`.

use crate::plans::types::{Plan, PlanStep, StepStatus};

pub fn render(plan: &Plan) -> String {
    let mut out = String::new();
    out.push_str("# Plan\n\n");

    render_status(plan, &mut out);
    out.push('\n');
    render_steps(plan, &mut out);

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
    if plan.finished {
        let summary = if plan.finish_summary.is_empty() {
            "—".to_string()
        } else {
            plan.finish_summary.clone()
        };
        out.push_str(&format!("- Finished: {summary}\n"));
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
    if !s.sync_commit_sha.is_empty() {
        out.push_str(&format!("**Sync:** {}\n", s.sync_commit_sha));
    }
    if !s.commit_sha.is_empty() {
        out.push_str(&format!("**Commit:** {}\n", s.commit_sha));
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
    use crate::plans::types::{PlanStep, StepStatus};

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
                    commit_sha: String::new(),
                    sync_commit_sha: String::new(),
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
                    commit_sha: String::new(),
                    sync_commit_sha: String::new(),
                },
            ],
            finished: false,
            finish_summary: String::new(),
        };

        let md = render(&plan);
        let res = parse(&md);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.plan, plan);
    }

    #[test]
    fn round_trips_finished_plan() {
        let plan = Plan {
            goal: "baseline".into(),
            steps: vec![PlanStep {
                id: "01_a".into(),
                status: StepStatus::Done,
                question: "q".into(),
                method: "m".into(),
                risks: "—".into(),
                result: "r".into(),
                refs: vec!["01H".into()],
                reason: String::new(),
                commit_sha: String::new(),
                sync_commit_sha: String::new(),
            }],
            finished: true,
            finish_summary: "all done, AUC 0.82".into(),
            ..Default::default()
        };
        let md = render(&plan);
        let res = parse(&md);
        assert!(res.warnings.is_empty(), "{:?}", res.warnings);
        assert!(res.plan.finished);
        assert_eq!(res.plan.finish_summary, "all done, AUC 0.82");
    }

    #[test]
    fn round_trips_commit_and_sync_fields() {
        let plan = Plan {
            goal: "baseline".into(),
            steps: vec![PlanStep {
                id: "01_a".into(),
                status: StepStatus::Done,
                question: "q".into(),
                method: "m".into(),
                risks: "—".into(),
                result: "r".into(),
                refs: vec!["01H".into()],
                reason: String::new(),
                commit_sha: "abc1234".into(),
                sync_commit_sha: "def5678".into(),
            }],
            ..Default::default()
        };
        let md = render(&plan);
        assert!(md.contains("**Commit:** abc1234"), "{md}");
        assert!(md.contains("**Sync:** def5678"), "{md}");
        let res = parse(&md);
        assert!(res.warnings.is_empty(), "{:?}", res.warnings);
        assert_eq!(res.plan.steps[0].commit_sha, "abc1234");
        assert_eq!(res.plan.steps[0].sync_commit_sha, "def5678");
    }

    #[test]
    fn round_trips_default_plan() {
        // The `—` placeholders the writer emits for empty goal (and the
        // synthetic Finished/Active/Progress lines) must clean back to
        // an identical default plan, warning-free.
        let md = render(&Plan::default());
        let res = parse(&md);
        assert!(res.warnings.is_empty(), "{:?}", res.warnings);
        assert_eq!(res.plan, Plan::default());
    }

    #[test]
    fn round_trips_finish_summary_containing_em_dash() {
        // The parser used to assume a `<ts> — <summary>` form the writer
        // never produced and truncated everything left of the em-dash.
        let plan = Plan {
            goal: "baseline".into(),
            finished: true,
            finish_summary: "shipped — slowly but surely".into(),
            ..Default::default()
        };
        let res = parse(&render(&plan));
        assert_eq!(res.plan.finish_summary, "shipped — slowly but surely");
    }

    #[test]
    fn round_trips_finished_plan_with_empty_summary() {
        let plan = Plan {
            goal: "baseline".into(),
            finished: true,
            ..Default::default()
        };
        let res = parse(&render(&plan));
        assert!(res.plan.finished, "Finished key presence must set flag");
        assert_eq!(res.plan.finish_summary, "", "`—` placeholder must clean");
    }

    #[test]
    fn bold_prose_inside_a_field_value_stays_in_the_value() {
        // A model writing `**Note:** …` inside a multi-line method used
        // to start a bogus new field, silently dropping the text on the
        // next save.
        let plan = Plan {
            goal: "baseline".into(),
            steps: vec![PlanStep {
                id: "01_a".into(),
                status: StepStatus::Planned,
                question: "q".into(),
                method: "fit the model\n**Note:** scale features first".into(),
                risks: "none".into(),
                result: String::new(),
                refs: Vec::new(),
                reason: String::new(),
                commit_sha: String::new(),
                sync_commit_sha: String::new(),
            }],
            ..Default::default()
        };
        let res = parse(&render(&plan));
        assert_eq!(
            res.plan.steps[0].method,
            "fit the model\n**Note:** scale features first"
        );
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
