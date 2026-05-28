//! On-disk plan store.
//!
//! Wraps `.skope/sessions/<session-id>/plan.md` with:
//! - lazy load (parse on first access; cached in-memory afterward),
//! - atomic write (`tempfile + rename`),
//! - mtime-based stale-read detection so external edits can't be
//!   silently clobbered.
//!
//! The `Plan` returned by `load`/`current` is a *snapshot*. Callers
//! mutate by computing a new `Plan` and calling `save`, which re-checks
//! the on-disk mtime against what the store last observed.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use thiserror::Error;

use crate::plans::parse::{parse, ParseResult};
use crate::plans::render::render;
use crate::plans::types::{Plan, PlanWarning};

#[derive(Debug, Error)]
pub enum PlanStoreError {
    #[error("plan file IO failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("plan.md was modified externally; re-read before writing")]
    Stale,
}

pub struct PlanStore {
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// `None` until first `load()`; `Some` afterward.
    loaded: Option<LoadedPlan>,
}

#[derive(Clone)]
struct LoadedPlan {
    plan: Plan,
    warnings: Vec<PlanWarning>,
    /// mtime observed at load/save time. `None` means the file does not
    /// exist (no plan yet).
    mtime: Option<SystemTime>,
}

impl PlanStore {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(State::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns `true` if `plan.md` exists on disk right now.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Read the plan from disk (or return an empty one if the file does
    /// not exist). Caches the result.
    pub fn load(&self) -> Result<(Plan, Vec<PlanWarning>), PlanStoreError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (plan, warnings, mtime) = match fs::read_to_string(&self.path) {
            Ok(s) => {
                let ParseResult { plan, warnings } = parse(&s);
                let mtime = fs::metadata(&self.path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                (plan, warnings, mtime)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (Plan::default(), Vec::new(), None)
            }
            Err(e) => return Err(PlanStoreError::Io(e)),
        };
        state.loaded = Some(LoadedPlan {
            plan: plan.clone(),
            warnings: warnings.clone(),
            mtime,
        });
        Ok((plan, warnings))
    }

    /// Current cached plan + warnings. Loads from disk on first access.
    pub fn current(&self) -> Result<(Plan, Vec<PlanWarning>), PlanStoreError> {
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(l) = state.loaded.as_ref() {
                return Ok((l.plan.clone(), l.warnings.clone()));
            }
        }
        self.load()
    }

    /// Atomically write `plan` to disk. Errors with `Stale` if the file's
    /// mtime advanced past what we last observed (someone — probably a
    /// human editor — saved their own changes since we read).
    pub fn save(&self, plan: &Plan) -> Result<(), PlanStoreError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let observed_mtime = state.loaded.as_ref().and_then(|l| l.mtime);
        let on_disk_mtime = fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok());
        match (observed_mtime, on_disk_mtime) {
            (Some(seen), Some(now)) if now > seen => return Err(PlanStoreError::Stale),
            (None, Some(_)) => return Err(PlanStoreError::Stale),
            _ => {}
        }

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        let body = render(plan);
        let mut tmp = self.path.clone();
        let file_name = tmp
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "plan.md".into());
        tmp.set_file_name(format!(".{file_name}.tmp"));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;

        let new_mtime = fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok());
        state.loaded = Some(LoadedPlan {
            plan: plan.clone(),
            warnings: Vec::new(),
            mtime: new_mtime,
        });
        Ok(())
    }

    /// Atomically write raw markdown to `plan.md`, re-parse it, and refresh
    /// the cache + observed mtime. Used when a user edits the plan through
    /// the approval UI: the markdown is the source of truth, so we do not
    /// run the stale-read guard (the user is the one writing).
    pub fn save_markdown(
        &self,
        markdown: &str,
    ) -> Result<(Plan, Vec<PlanWarning>), PlanStoreError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp = self.path.clone();
        let file_name = tmp
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "plan.md".into());
        tmp.set_file_name(format!(".{file_name}.tmp"));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(markdown.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;

        let ParseResult { plan, warnings } = parse(markdown);
        let mtime = fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok());
        state.loaded = Some(LoadedPlan {
            plan: plan.clone(),
            warnings: warnings.clone(),
            mtime,
        });
        Ok((plan, warnings))
    }

    /// Forget the cached plan; the next `current()` reloads from disk.
    /// Used after the agent observes an externally-edited file.
    pub fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.loaded = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::types::{PlanStep, StepStatus};
    use std::sync::atomic::{AtomicU64, Ordering};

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
