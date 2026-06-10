//! Lenient markdown parser for `plan.md`.
//!
//! Accepts ragged input: missing fields default to empty strings (with a
//! warning), unknown statuses coerce to `planned` (with a warning), extra
//! sections are kept verbatim under `Plan::history_raw` so the writer
//! can preserve them on the next save.
//!
//! Hand-rolled because the file format is small and we want exact
//! control over leniency.

use crate::plans::types::{Plan, PlanStep, PlanWarning, StepStatus};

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

    // Backlog and History sections are no longer part of the plan
    // (design 16 v2: plan is pure commitments). If they appear in a
    // hand-edited file we ignore them silently — the user is on their
    // own re-curating those into the workspace backlog.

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
    let mut saw_goal = false;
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
            "goal" => {
                // `—` is the render placeholder for an empty goal; clean
                // it so the round-trip restores the empty string.
                plan.goal = clean_field(&val);
                saw_goal = true;
            }
            "created" => plan.created_at = val,
            "approved" => plan.approved_at = val,
            "finished" => {
                // The writer only emits `- Finished: <summary or —>` for
                // finished plans, so the key's presence is the flag. The
                // value is the summary verbatim (no `ts — summary` form;
                // splitting on ` — ` here used to truncate summaries
                // that legitimately contain an em-dash).
                plan.finished = true;
                plan.finish_summary = clean_field(&val);
            }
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
    if !saw_goal {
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

struct StepBuf {
    id: String,
    status: StepStatus,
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
        let status = match status_text.as_deref() {
            Some(s) => match StepStatus::from_lenient(s) {
                Some(parsed) => parsed,
                None => {
                    warnings.push(PlanWarning::new(
                        format!("step:{id}"),
                        format!("unknown status `{s}`; coerced to `planned`"),
                    ));
                    StepStatus::Planned
                }
            },
            None => {
                warnings.push(PlanWarning::new(
                    format!("step:{id}"),
                    "missing status after step id; defaulted to `planned`",
                ));
                StepStatus::Planned
            }
        };
        Self {
            id,
            status,
            lines: Vec::new(),
        }
    }

    fn into_step(self, warnings: &mut Vec<PlanWarning>) -> PlanStep {
        let mut question = String::new();
        let mut method = String::new();
        let mut risks = String::new();
        let mut result = String::new();
        let mut refs_line = String::new();
        let mut reason = String::new();
        let mut commit_sha = String::new();
        let mut sync_commit_sha = String::new();

        let body = self.lines.join("\n");
        for (key, value) in extract_fields(&body) {
            match key.as_str() {
                "question" => question = value,
                "method" => method = value,
                "risks" => risks = value,
                "result" => result = value,
                "refs" => refs_line = value,
                "reason" => reason = value,
                "commit" => commit_sha = value,
                "sync" => sync_commit_sha = value,
                // extract_fields only emits STEP_FIELD_KEYS; unknown bold
                // lines stay inside the surrounding field's value.
                _ => {}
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
            commit_sha: clean_field(&commit_sha),
            sync_commit_sha: clean_field(&sync_commit_sha),
        }
    }
}

/// The step fields the writer emits. Only these start a new field in
/// `extract_fields`; any other `**Word:** …` line is treated as content
/// of the field above it, so bold prose inside a multi-line value (a
/// model writing `**Note:** be careful`) no longer splits the document
/// and silently drops data on the next save.
const STEP_FIELD_KEYS: [&str; 8] = [
    "question", "method", "risks", "result", "refs", "reason", "commit", "sync",
];

/// Find `**Key:** value` lines for known keys (value may span multiple
/// lines until the next known bold field). Returns lowercase keys.
fn extract_fields(body: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        let new_field = trimmed
            .strip_prefix("**")
            .and_then(|s| s.find(":**").map(|i| (&s[..i], &s[i + 3..])))
            .filter(|(key, _)| STEP_FIELD_KEYS.contains(&key.trim().to_ascii_lowercase().as_str()));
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
    fn parses_finished_line() {
        // The whole value is the summary, verbatim — including em-dashes.
        // (An older grammar assumed `<ts> — <summary>` and truncated
        // summaries containing ` — `; the writer never emits that form.)
        let src = r#"# Plan
## Status
- Goal: x
- Finished: baseline done — AUC 0.82
## Steps
### 01_a — done
**Question:** q
**Method:** m
**Risks:** —
**Result:** r
"#;
        let res = parse(src);
        assert!(res.plan.finished);
        assert_eq!(res.plan.finish_summary, "baseline done — AUC 0.82");
    }
}
