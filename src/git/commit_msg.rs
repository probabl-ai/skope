//! Build Conventional Commits messages for plan-driven commits.
//!
//! Per `design/18-git-integration.md`, the agent's plan step shape
//! provides everything we need to compose a commit message:
//!
//! ```text
//! <type>(<step-id>): <imperative summary>
//!
//! <step result>
//! ```
//!
//! The summary is the step's `question` rendered as an imperative
//! one-liner; the body is the step's `result`. Type selection is a
//! small heuristic from `question` + `method` keywords; the agent can
//! reshape its question to get a different type when it matters.

use crate::plans::PlanStep;

/// Conventional Commits type names skope uses.
pub const TYPES: &[&str] = &[
    "feat", "fix", "refactor", "docs", "test", "data", "exp", "chore",
];

/// Message for the pre-step sync commit (committed when the tree was
/// dirty at the moment a step transitions to `in_progress`).
pub fn sync_message(step_id: &str) -> String {
    format!("chore(sync): pre {step_id}")
}

/// Message for a successful step transition to `done`. Pulls the
/// summary from `step.question` and the body from `step.result`.
pub fn step_message(step: &PlanStep) -> String {
    let kind = classify(&step.question, &step.method);
    let summary = summarise(&step.question);
    let header = format!("{kind}({}): {summary}", step.id);
    if step.result.trim().is_empty() {
        header
    } else {
        format!("{header}\n\n{}", step.result.trim())
    }
}

/// Crude keyword classifier. Order matters: more specific matches go
/// first. Anything we can't recognise becomes `feat` because most
/// agent work is forward-additive.
fn classify(question: &str, method: &str) -> &'static str {
    let s = format!("{} {}", question.to_lowercase(), method.to_lowercase());
    if has_any(&s, &["fix", "bug", "regression"]) {
        return "fix";
    }
    if has_any(&s, &["test", "pytest", "unit test"]) {
        return "test";
    }
    if has_any(&s, &["doc", "readme", "comment"]) {
        return "docs";
    }
    if has_any(&s, &["refactor", "rename", "restructure", "clean up"]) {
        return "refactor";
    }
    if has_any(&s, &["experiment", "exp/", "experiments/"]) {
        return "exp";
    }
    if has_any(&s, &["dataset", "data/", "csv", "ingest", "load"]) {
        return "data";
    }
    "feat"
}

fn has_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Turn a question ("can we load the CSV?") into an imperative
/// fragment ("load the CSV") suitable for a Conventional Commits
/// summary. Best-effort — drops a leading interrogative word, the
/// trailing punctuation, and lowercases the first character.
fn summarise(question: &str) -> String {
    let trimmed = question.trim().trim_end_matches(['?', '.', '!']);
    let lower = trimmed.to_lowercase();
    let prefixes = [
        "can we ",
        "could we ",
        "should we ",
        "do we ",
        "does ",
        "what is ",
        "what's ",
        "how do we ",
        "how to ",
        "is there ",
    ];
    let cleaned = prefixes
        .iter()
        .find_map(|p| lower.strip_prefix(p))
        .unwrap_or(&lower);
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return "advance plan".into();
    }
    // Cap the summary so the commit subject stays reasonable. Truncate on
    // a char boundary so multibyte questions don't panic.
    if cleaned.len() > 72 {
        let truncated: String = cleaned.chars().take(71).collect();
        format!("{truncated}…")
    } else {
        cleaned.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::StepStatus;

    fn step(id: &str, question: &str, method: &str, result: &str) -> PlanStep {
        PlanStep {
            id: id.into(),
            status: StepStatus::Done,
            question: question.into(),
            method: method.into(),
            risks: String::new(),
            result: result.into(),
            refs: Vec::new(),
            reason: String::new(),
            commit_sha: String::new(),
            sync_commit_sha: String::new(),
        }
    }

    #[test]
    fn sync_message_format() {
        assert_eq!(sync_message("01_eda"), "chore(sync): pre 01_eda");
    }

    #[test]
    fn step_message_classifies_and_summarises() {
        let s = step(
            "01_load",
            "Can we load the CSV?",
            "pandas read_csv",
            "50000 rows, 14 cols.",
        );
        let m = step_message(&s);
        assert!(m.starts_with("data(01_load): load the csv"), "got: {m}");
        assert!(m.contains("50000 rows, 14 cols."));
    }

    #[test]
    fn step_message_omits_empty_body() {
        let s = step("02_baseline", "AUC?", "HGB", "");
        let m = step_message(&s);
        assert!(!m.contains("\n\n"), "no empty body: {m}");
    }

    #[test]
    fn classifier_picks_fix() {
        let s = step("03_bug", "Fix the off-by-one in loader", "patch", "fixed.");
        let m = step_message(&s);
        assert!(m.starts_with("fix(03_bug):"), "got: {m}");
    }

    #[test]
    fn classifier_picks_test() {
        let s = step(
            "04_tests",
            "Add unit tests for the feature pipeline",
            "pytest",
            "ok",
        );
        let m = step_message(&s);
        assert!(m.starts_with("test(04_tests):"), "got: {m}");
    }

    #[test]
    fn fallback_type_is_feat() {
        let s = step("05_x", "Add a calibration step", "scikit-learn", "done");
        let m = step_message(&s);
        assert!(m.starts_with("feat(05_x):"), "got: {m}");
    }

    #[test]
    fn long_multibyte_question_does_not_panic() {
        let q = "é".repeat(200);
        let s = step("06_unicode", &q, "method", "ok");
        // Must not panic on the multibyte truncation boundary.
        let m = step_message(&s);
        assert!(m.contains('…'), "expected truncation marker: {m}");
    }
}
