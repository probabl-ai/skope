//! Lenient markdown parser for `plan.md`.
//!
//! Accepts ragged input: missing fields default to empty strings (with a
//! warning), unknown statuses coerce to `planned` (with a warning), extra
//! sections are kept verbatim under `Plan::history_raw` so the writer
//! can preserve them on the next save.
//!
//! Hand-rolled because the file format is small and we want exact
//! control over leniency.

use crate::plans::types::{BacklogItem, Plan, PlanStep, PlanWarning, StepStatus};

pub struct ParseResult {
    pub plan: Plan,
    pub warnings: Vec<PlanWarning>,
}

/// Parse a `plan.md` body into a `Plan` plus any warnings.
pub fn parse(src: &str) -> ParseResult {
    let mut warnings = Vec::new();
    let mut plan = Plan::default();

    let sections = split_sections(src);

    if !sections.contains_key("Plan") {
        warnings.push(PlanWarning::new(
            "header",
            "no top-level `# Plan` heading found",
        ));
    }

    if let Some(status) = sections.get("Status") {
        parse_status(status, &mut plan, &mut warnings);
    } else {
        warnings.push(PlanWarning::new(
            "status",
            "missing `## Status` section; goal and timestamps unset",
        ));
    }

    if let Some(steps_body) = sections.get("Steps") {
        parse_steps(steps_body, &mut plan, &mut warnings);
    } else {
        warnings.push(PlanWarning::new(
            "steps",
            "missing `## Steps` section; plan has no steps",
        ));
    }

    if let Some(backlog) = sections.get("Backlog") {
        parse_backlog(backlog, &mut plan, &mut warnings);
    }

    if let Some(history) = sections.get("History") {
        plan.history_raw = history.trim().to_string();
    }

    ParseResult { plan, warnings }
}

/// Split a markdown body by `## ` headings (and the leading `# Plan`).
/// Keys are heading text (`"Plan"`, `"Status"`, …); values are the body
/// after the heading line (excluding the heading itself).
fn split_sections(src: &str) -> std::collections::BTreeMap<String, String> {
    let mut out: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let mut current: Option<(String, String)> = None;
    for line in src.lines() {
        let trimmed = line.trim_start();
        let heading = if let Some(rest) = trimmed.strip_prefix("# ") {
            // Only the first H1 is recorded as "Plan".
            if !out.contains_key("Plan") {
                Some(rest.trim().to_string())
            } else {
                None
            }
        } else {
            trimmed
                .strip_prefix("## ")
                .map(|rest| rest.trim().to_string())
        };

        if let Some(h) = heading {
            if let Some((k, v)) = current.take() {
                out.insert(k, v);
            }
            current = Some((h, String::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if let Some((k, v)) = current {
        out.insert(k, v);
    }
    out
}

fn parse_status(body: &str, plan: &mut Plan, warnings: &mut Vec<PlanWarning>) {
    for raw in body.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        let Some((key, val)) = rest.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches('*').trim().to_ascii_lowercase();
        let val = val.trim().to_string();
        match key.as_str() {
            "goal" => plan.goal = val,
            "created" => plan.created_at = val,
            "approved" => plan.approved_at = val,
            "active step" | "progress" => {
                // Derived fields; ignored on read so they stay in sync
                // with the actual step list on the next render.
            }
            other => warnings.push(PlanWarning::new(
                "status",
                format!("ignored unknown status key: {other}"),
            )),
        }
    }
    if plan.goal.is_empty() {
        warnings.push(PlanWarning::new("status", "missing `Goal:` line"));
    }
}

fn parse_steps(body: &str, plan: &mut Plan, warnings: &mut Vec<PlanWarning>) {
    // Each step starts with `### NN_slug — <status>`; everything up to the
    // next `### ` (or end of section) belongs to that step.
    let mut current: Option<StepBuf> = None;
    for line in body.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("### ") {
            if let Some(buf) = current.take() {
                plan.steps.push(buf.into_step(warnings));
            }
            current = Some(StepBuf::from_header(rest, warnings));
        } else if let Some(buf) = current.as_mut() {
            buf.lines.push(line.to_string());
        }
    }
    if let Some(buf) = current {
        plan.steps.push(buf.into_step(warnings));
    }
}

fn parse_backlog(body: &str, plan: &mut Plan, warnings: &mut Vec<PlanWarning>) {
    let mut next_idx: u32 = 1;
    for raw in body.lines() {
        let line = raw.trim();
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        // Format: `B<N>: <item> — <source>` OR `<item> — <source>` OR `<item>`.
        let (id, body) = if let Some(after) = rest.strip_prefix('B') {
            if let Some((num, tail)) = after.split_once(':') {
                if let Ok(n) = num.trim().parse::<u32>() {
                    next_idx = next_idx.max(n + 1);
                    (format!("B{n}"), tail.trim().to_string())
                } else {
                    (format!("B{next_idx}"), rest.to_string())
                }
            } else {
                (format!("B{next_idx}"), rest.to_string())
            }
        } else {
            (format!("B{next_idx}"), rest.to_string())
        };
        let (item, source) = match body.split_once(" — ") {
            Some((i, s)) => (i.trim().to_string(), s.trim().to_string()),
            None => (body.trim().to_string(), String::new()),
        };
        if item.is_empty() {
            warnings.push(PlanWarning::new(
                format!("backlog:{id}"),
                "empty backlog item; skipped",
            ));
            continue;
        }
        next_idx = next_idx.max(
            id.strip_prefix('B')
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(0)
                + 1,
        );
        plan.backlog.push(BacklogItem { id, item, source });
    }
}

struct StepBuf {
    id: String,
    status: StepStatus,
    raw_status: Option<String>,
    lines: Vec<String>,
}

impl StepBuf {
    fn from_header(rest: &str, warnings: &mut Vec<PlanWarning>) -> Self {
        // Expected: `NN_slug — <status>` or `NN_slug - <status>`.
        let (id, status_text) = if let Some((a, b)) = rest.split_once(" — ") {
            (a.trim().to_string(), Some(b.trim().to_string()))
        } else if let Some((a, b)) = rest.split_once(" - ") {
            (a.trim().to_string(), Some(b.trim().to_string()))
        } else {
            (rest.trim().to_string(), None)
        };
        let (status, raw_status) = match status_text.as_deref() {
            Some(s) => match StepStatus::from_lenient(s) {
                Some(parsed) => (parsed, None),
                None => {
                    warnings.push(PlanWarning::new(
                        format!("step:{id}"),
                        format!("unknown status `{s}`; coerced to `planned`"),
                    ));
                    (StepStatus::Planned, Some(s.to_string()))
                }
            },
            None => {
                warnings.push(PlanWarning::new(
                    format!("step:{id}"),
                    "missing status after step id; defaulted to `planned`",
                ));
                (StepStatus::Planned, None)
            }
        };
        Self {
            id,
            status,
            raw_status,
            lines: Vec::new(),
        }
    }

    fn into_step(self, warnings: &mut Vec<PlanWarning>) -> PlanStep {
        let _ = self.raw_status;
        let mut question = String::new();
        let mut method = String::new();
        let mut risks = String::new();
        let mut result = String::new();
        let mut refs_line = String::new();
        let mut reason = String::new();

        let body = self.lines.join("\n");
        for (key, value) in extract_fields(&body) {
            match key.as_str() {
                "question" => question = value,
                "method" => method = value,
                "risks" => risks = value,
                "result" => result = value,
                "refs" => refs_line = value,
                "reason" => reason = value,
                other => warnings.push(PlanWarning::new(
                    format!("step:{}", self.id),
                    format!("ignored unknown field `{other}`"),
                )),
            }
        }

        let placeholder = |v: &str| v.trim().is_empty() || v.trim() == "—";

        if placeholder(&question) {
            warnings.push(PlanWarning::new(
                format!("step:{}", self.id),
                "missing **Question:** field",
            ));
        }
        if placeholder(&method) {
            warnings.push(PlanWarning::new(
                format!("step:{}", self.id),
                "missing **Method:** field",
            ));
        }
        if self.status == StepStatus::Done && placeholder(&result) {
            warnings.push(PlanWarning::new(
                format!("step:{}", self.id),
                "status is `done` but **Result:** is empty",
            ));
        }
        if self.status == StepStatus::Abandoned && reason.trim().is_empty() {
            warnings.push(PlanWarning::new(
                format!("step:{}", self.id),
                "status is `abandoned` but no reason recorded",
            ));
        }

        let refs = if placeholder(&refs_line) {
            Vec::new()
        } else {
            refs_line
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        };

        PlanStep {
            id: self.id,
            status: self.status,
            question: clean_field(&question),
            method: clean_field(&method),
            risks: clean_field(&risks),
            result: clean_field(&result),
            refs,
            reason: clean_field(&reason),
        }
    }
}

/// Find `**Key:** value` lines (value may span multiple lines until the
/// next bold field). Returns lowercase keys.
fn extract_fields(body: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        let new_field = trimmed
            .strip_prefix("**")
            .and_then(|s| s.find(":**").map(|i| (&s[..i], &s[i + 3..])));
        if let Some((key, val)) = new_field {
            if let Some((k, v)) = current.take() {
                out.push((k, v));
            }
            current = Some((key.trim().to_ascii_lowercase(), val.trim().to_string()));
        } else if let Some((_, v)) = current.as_mut() {
            if !line.trim().is_empty() {
                if !v.is_empty() {
                    v.push('\n');
                }
                v.push_str(line.trim_end());
            }
        }
    }
    if let Some((k, v)) = current {
        out.push((k, v));
    }
    out
}

fn clean_field(s: &str) -> String {
    let t = s.trim();
    if t == "—" {
        String::new()
    } else {
        t.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_plan() {
        let src = r#"# Plan

## Status
- Goal: try a baseline on the CSV
- Created: 2026-05-25T10:00:00Z
- Approved: auto (L3)

## Steps

### 01_load_data — done
**Question:** can we load the CSV?
**Method:** pandas read_csv, print shape + dtypes.
**Risks:** none.
**Result:** 50000 rows, 14 cols, target=y.
**Refs:** 01HQM, 01HQN

### 02_baseline — in_progress
**Question:** baseline ROC-AUC?
**Method:** TableVectorizer + HistGradientBoosting, 5-fold.
**Risks:** class imbalance.
**Result:** —
**Refs:** —

## Backlog
- B1: log-transform target — parking until baseline calibrates
"#;
        let res = parse(src);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.plan.goal, "try a baseline on the CSV");
        assert_eq!(res.plan.approved_at, "auto (L3)");
        assert_eq!(res.plan.steps.len(), 2);
        assert_eq!(res.plan.steps[0].id, "01_load_data");
        assert_eq!(res.plan.steps[0].status, StepStatus::Done);
        assert_eq!(res.plan.steps[0].refs, vec!["01HQM", "01HQN"]);
        assert_eq!(res.plan.steps[1].status, StepStatus::InProgress);
        assert_eq!(res.plan.backlog.len(), 1);
        assert_eq!(res.plan.backlog[0].id, "B1");
    }

    #[test]
    fn warns_on_missing_method() {
        let src = r#"# Plan
## Status
- Goal: x
## Steps
### 01_a — planned
**Question:** test
**Risks:** none.
"#;
        let res = parse(src);
        assert!(res.warnings.iter().any(|w| w.message.contains("Method")));
        assert_eq!(res.plan.steps[0].method, "");
    }

    #[test]
    fn coerces_unknown_status() {
        let src = r#"# Plan
## Status
- Goal: x
## Steps
### 01_a — wip
**Question:** q
**Method:** m
**Risks:** —
"#;
        let res = parse(src);
        assert_eq!(res.plan.steps[0].status, StepStatus::Planned);
        assert!(res
            .warnings
            .iter()
            .any(|w| w.scope == "step:01_a" && w.message.contains("wip")));
    }

    #[test]
    fn warns_on_missing_status_section() {
        let res = parse("# Plan\n");
        assert!(res.warnings.iter().any(|w| w.scope == "status"));
        assert!(res.warnings.iter().any(|w| w.scope == "steps"));
    }

    #[test]
    fn done_without_result_warns() {
        let src = r#"# Plan
## Status
- Goal: x
## Steps
### 01_a — done
**Question:** q
**Method:** m
**Risks:** —
"#;
        let res = parse(src);
        assert!(res.warnings.iter().any(|w| w.message.contains("Result")));
    }

    #[test]
    fn abandoned_without_reason_warns() {
        let src = r#"# Plan
## Status
- Goal: x
## Steps
### 01_a — abandoned
**Question:** q
**Method:** m
**Risks:** —
"#;
        let res = parse(src);
        assert!(res.warnings.iter().any(|w| w.message.contains("reason")));
    }

    #[test]
    fn next_backlog_id_skips_used() {
        let mut p = Plan::default();
        p.backlog.push(BacklogItem {
            id: "B1".into(),
            item: "a".into(),
            source: String::new(),
        });
        p.backlog.push(BacklogItem {
            id: "B3".into(),
            item: "c".into(),
            source: String::new(),
        });
        assert_eq!(p.next_backlog_id(), "B4");
    }
}
