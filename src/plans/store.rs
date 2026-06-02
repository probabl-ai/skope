//! On-disk plan store: `.skope/sessions/<session-id>/plan.md`.
//!
//! `PlanStore` is a thin alias over the generic [`MarkdownStore`]; the
//! lazy-load + atomic-write + stale-read machinery lives in `crate::store`.
//! The `Plan` returned by `load`/`current` is a *snapshot*. Callers mutate
//! by computing a new `Plan` and calling `save`, which re-checks the
//! on-disk mtime against what the store last observed.

use crate::plans::parse::parse;
use crate::plans::render::render;
use crate::plans::types::{Plan, PlanWarning};
use crate::store::{MarkdownDoc, MarkdownStore, StoreError};

pub type PlanStore = MarkdownStore<Plan>;
pub type PlanStoreError = StoreError;

impl MarkdownDoc for Plan {
    type Warning = PlanWarning;

    fn parse(text: &str) -> (Self, Vec<PlanWarning>) {
        let r = parse(text);
        (r.plan, r.warnings)
    }

    fn render(&self) -> String {
        render(self)
    }

    fn file_name() -> &'static str {
        "plan.md"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::types::{PlanStep, StepStatus};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            let pid = std::process::id();
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let ts = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!("skope-plans-{pid}-{ts}-{n}"));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store_in(dir: &Path) -> PlanStore {
        PlanStore::at(dir.join("plan.md"))
    }

    #[test]
    fn load_missing_returns_empty() {
        let dir = Tmp::new();
        let s = store_in(dir.path());
        let (plan, warns) = s.load().unwrap();
        assert_eq!(plan, Plan::default());
        assert!(warns.is_empty());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = Tmp::new();
        let s = store_in(dir.path());
        let plan = Plan {
            goal: "test".into(),
            created_at: "2026-05-25T10:00:00Z".into(),
            steps: vec![PlanStep {
                id: "01_a".into(),
                status: StepStatus::Planned,
                question: "q".into(),
                method: "m".into(),
                risks: "—".into(),
                result: String::new(),
                refs: Vec::new(),
                reason: String::new(),
                commit_sha: String::new(),
                sync_commit_sha: String::new(),
            }],
            ..Default::default()
        };
        // Need to load first so save is allowed to write.
        s.load().unwrap();
        s.save(&plan).unwrap();
        s.invalidate();
        let (loaded, warns) = s.load().unwrap();
        assert_eq!(loaded.goal, "test");
        assert_eq!(loaded.steps.len(), 1);
        assert!(warns.is_empty(), "warns: {:?}", warns);
    }

    #[test]
    fn save_markdown_writes_and_reparses() {
        let dir = Tmp::new();
        let s = store_in(dir.path());
        let md = "# Plan\n\n## Status\n- Goal: edited via modal\n\n## Steps\n\n### 01_a — planned\n**Question:** q\n**Method:** m\n**Risks:** —\n**Result:** —\n**Refs:** —\n**Commit:** —\n";
        let (plan, _warns) = s.save_markdown(md).unwrap();
        assert_eq!(plan.goal, "edited via modal");
        assert_eq!(plan.steps.len(), 1);
        // The cached current() reflects the write without a reload.
        let (cur, _) = s.current().unwrap();
        assert_eq!(cur.goal, "edited via modal");
        // And it is durable on disk.
        s.invalidate();
        let (reloaded, _) = s.load().unwrap();
        assert_eq!(reloaded.goal, "edited via modal");
    }

    #[test]
    fn save_markdown_ignores_stale_guard() {
        // Unlike save(), save_markdown is the user writing directly, so it
        // must not error even when the on-disk mtime advanced.
        let dir = Tmp::new();
        let s = store_in(dir.path());
        s.load().unwrap();
        fs::write(dir.path().join("plan.md"), "# Plan\n## Status\n- Goal: x\n").unwrap();
        let res = s.save_markdown("# Plan\n## Status\n- Goal: y\n");
        assert!(res.is_ok());
    }

    #[test]
    fn stale_when_file_appears_externally() {
        let dir = Tmp::new();
        let s = store_in(dir.path());
        // Load with no file present (mtime = None).
        s.load().unwrap();
        // Someone else writes the file externally.
        fs::write(dir.path().join("plan.md"), "# Plan\n## Status\n- Goal: x\n").unwrap();
        let plan = Plan {
            goal: "y".into(),
            ..Default::default()
        };
        let err = s.save(&plan).unwrap_err();
        assert!(matches!(err, PlanStoreError::Stale));
    }

    #[test]
    fn stale_when_mtime_advances() {
        let dir = Tmp::new();
        let s = store_in(dir.path());
        let plan = Plan {
            goal: "x".into(),
            ..Default::default()
        };
        s.load().unwrap();
        s.save(&plan).unwrap();
        // Simulate external edit: rewrite the file with a later mtime.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            dir.path().join("plan.md"),
            "# Plan\n## Status\n- Goal: edited\n",
        )
        .unwrap();
        let plan2 = Plan {
            goal: "z".into(),
            ..Default::default()
        };
        let err = s.save(&plan2).unwrap_err();
        assert!(matches!(err, PlanStoreError::Stale));
    }
}
