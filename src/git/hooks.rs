//! Pre-commit hook integration.
//!
//! If the workspace has a `.pre-commit-config.yaml`, skope shells out
//! to `pre-commit run --hook-stage commit --all-files` before issuing
//! a commit. The "restage-once" policy lives in `run_with_restage`:
//! after hooks modify files (formatters etc.) we re-stage and retry
//! exactly once.
//!
//! Per `design/18-git-integration.md`:
//! - Hooks pass cleanly → proceed.
//! - Hooks pass after modifying files → restage and retry once.
//! - Hooks fail (or modify files again on retry) → return `Failed`
//!   and the caller abandons the step transition.
//! - `pre-commit` binary not found → skip (the workspace doesn't
//!   actually use the hooks).

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result};
use tracing::{debug, warn};

/// Outcome of one hook run attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookRunOutcome {
    /// Hooks ran and passed without modifying files.
    Clean,
    /// Hooks passed but modified files. Caller should re-stage and try
    /// again (sync vs step commit policy is the caller's call).
    Modified { stdout: String, stderr: String },
    /// Hooks rejected the commit. `stderr` is what the agent sees on
    /// the next turn.
    Failed { stdout: String, stderr: String },
    /// `.pre-commit-config.yaml` is absent, or `pre-commit` is not on
    /// PATH. Caller proceeds without running hooks.
    Skipped,
}

/// True if the workspace declares pre-commit hooks.
pub fn has_config(root: &Path) -> bool {
    root.join(".pre-commit-config.yaml").exists() || root.join(".pre-commit-config.yml").exists()
}

/// True if a `pre-commit` binary is reachable on PATH. Memoized per
/// process so each commit doesn't pay a `which` subprocess spawn.
fn binary_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let probe = if cfg!(windows) { "where" } else { "which" };
        Command::new(probe)
            .arg("pre-commit")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// Run hooks once. Caller decides whether to retry on `Modified`.
pub fn run_once(root: &Path) -> Result<HookRunOutcome> {
    if !has_config(root) {
        return Ok(HookRunOutcome::Skipped);
    }
    if !binary_available() {
        warn!(
            "pre-commit config present but pre-commit binary not on PATH; \
             skipping hooks. Install pre-commit in the workspace venv to enable."
        );
        return Ok(HookRunOutcome::Skipped);
    }
    debug!(root = %root.display(), "running pre-commit hooks");
    let output = Command::new("pre-commit")
        .arg("run")
        .arg("--hook-stage")
        .arg("commit")
        .arg("--all-files")
        .current_dir(root)
        .output()
        .context("spawn pre-commit")?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if output.status.success() {
        // pre-commit exits 0 whether or not it modified files. We rely
        // on the caller to detect "did the index drift?" via git2.
        Ok(HookRunOutcome::Clean)
    } else {
        // Convention: non-zero exit means either real failure or
        // "hooks modified files". pre-commit prints "files were
        // modified by this hook" on the latter; we surface it as
        // Modified so the caller can restage-and-retry.
        let combined = format!("{stdout}\n{stderr}");
        if combined.contains("files were modified by this hook")
            || combined.contains("hook would have made changes")
        {
            Ok(HookRunOutcome::Modified { stdout, stderr })
        } else {
            Ok(HookRunOutcome::Failed { stdout, stderr })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    fn tmp() -> std::path::PathBuf {
        let pid = std::process::id();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("skope-hooks-{pid}-{nanos}-{n}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn has_config_detects_yaml() {
        let d = tmp();
        assert!(!has_config(&d));
        fs::write(d.join(".pre-commit-config.yaml"), "").unwrap();
        assert!(has_config(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn has_config_detects_yml() {
        let d = tmp();
        fs::write(d.join(".pre-commit-config.yml"), "").unwrap();
        assert!(has_config(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn run_once_skipped_without_config() {
        let d = tmp();
        let o = run_once(&d).unwrap();
        assert_eq!(o, HookRunOutcome::Skipped);
        let _ = fs::remove_dir_all(&d);
    }
}
