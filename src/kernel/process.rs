//! Spawn the per-session Python kernel as a subprocess.
//!
//! The host writes JSON commands to the child's stdin and reads JSON
//! envelopes from the child's stdout, one object per line in both
//! directions. The child's stderr is forwarded to the daemon's tracing
//! logs (anything Python emits before our bootstrap installs its own
//! sys.stdout/sys.stderr wrappers, or after they're restored).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use thiserror::Error;
use tokio::process::{Child, Command};

use crate::kernel::bootstrap::PYTHON;

/// Resolved path to the python interpreter to spawn.
#[derive(Debug, Clone)]
pub struct PythonPath(pub PathBuf);

impl PythonPath {
    pub fn as_path(&self) -> &std::path::Path {
        &self.0
    }
}

#[derive(Debug, Error)]
pub enum KernelStartError {
    #[error("no python interpreter found (tried python3, python). Set --python to override.")]
    NotFound,
    #[error("failed to spawn {path}: {source}")]
    Spawn {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Try `python3` then `python` on PATH. Returns the first that exists.
pub fn find_python() -> Result<PythonPath, KernelStartError> {
    for name in ["python3", "python"] {
        if let Ok(path) = which(name) {
            return Ok(PythonPath(path));
        }
    }
    Err(KernelStartError::NotFound)
}

/// Spawn a kernel subprocess with stdin/stdout piped. Caller takes the
/// pipes via `child.stdin.take()` / `child.stdout.take()`. stderr is
/// piped so the caller can forward it to tracing.
///
/// When `workspace_root` is `Some`, `<root>/src` is prepended to
/// `PYTHONPATH` so `from <pkg>.<module> import …` works for code under
/// `src/<pkg>/` without `sys.path.insert` boilerplate. The path is added
/// unconditionally — Python silently ignores `sys.path` entries that
/// don't exist on disk, and the bootstrap re-checks the directory each
/// cell so packages created mid-session become importable on the next
/// cell. Existing `PYTHONPATH` entries are preserved on the right of
/// the prefix.
///
/// `SKOPE_WORKSPACE_ROOT` is set so the in-process bootstrap can find
/// the workspace independently (defence in depth — same path is also
/// in `PYTHONPATH`, but env-var lookup is the contract the bootstrap
/// relies on for `importlib.invalidate_caches()` between cells).
pub fn spawn(
    python: &PythonPath,
    workspace_root: Option<&Path>,
) -> Result<Child, KernelStartError> {
    let path = python.as_path().to_path_buf();
    let mut cmd = Command::new(&path);
    cmd.arg("-c")
        .arg(PYTHON)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUNBUFFERED", "1")
        // Suppress *.pyc clutter (no .py files exist anyway, but cells may
        // import third-party packages that get byte-compiled).
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // Run the child in its own process group so we can signal the whole
        // tree on shutdown without taking down our own daemon.
        .process_group(0)
        .kill_on_drop(true);
    if let Some(root) = workspace_root {
        if let Some(pp) = build_pythonpath(Some(root)) {
            cmd.env("PYTHONPATH", pp);
        }
        cmd.env("SKOPE_WORKSPACE_ROOT", root);
    }
    cmd.spawn().map_err(|source| KernelStartError::Spawn {
        path: path.clone(),
        source,
    })
}

/// Compute the `PYTHONPATH` to pass to the kernel.
///
/// Returns `Some` whenever a workspace root is supplied; the returned
/// value is `<workspace_root>/src` followed by the host's existing
/// `PYTHONPATH` (if any), joined with the platform path separator. The
/// entry is added even if `<root>/src` does not yet exist on disk —
/// Python ignores non-existent `sys.path` entries, and the bootstrap
/// invalidates the import cache between cells so a `src/` directory
/// created mid-session becomes importable without restarting the
/// kernel. Returns `None` only when `workspace_root` is `None`.
fn build_pythonpath(workspace_root: Option<&Path>) -> Option<OsString> {
    let root = workspace_root?;
    let src = root.join("src");
    let existing = std::env::var_os("PYTHONPATH");
    let mut paths: Vec<PathBuf> = vec![src];
    if let Some(ref ev) = existing {
        paths.extend(std::env::split_paths(ev));
    }
    std::env::join_paths(paths).ok()
}

fn which(name: &str) -> Result<PathBuf> {
    let path_env = std::env::var_os("PATH").context("PATH not set")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(anyhow::anyhow!("not found"))
}

#[cfg(unix)]
fn is_executable(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(p) {
        Ok(m) if m.is_file() => m.permissions().mode() & 0o111 != 0,
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_executable(p: &std::path::Path) -> bool {
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_python_works_or_reports_not_found() {
        // On macOS CI we expect python3 to exist. On a sterile container it
        // may not — accept either outcome.
        match find_python() {
            Ok(p) => assert!(p.as_path().is_file()),
            Err(KernelStartError::NotFound) => {}
            Err(e) => panic!("unexpected error: {e}"),
        }
    }

    #[test]
    fn build_pythonpath_none_when_no_workspace() {
        assert!(build_pythonpath(None).is_none());
    }

    #[test]
    fn build_pythonpath_includes_src_even_when_missing() {
        // Regression: a session can start before `src/` is created. The
        // entry must still be on PYTHONPATH so packages added later in
        // the session are importable on the next cell.
        let tmp = tmp_workspace();
        let src = tmp.join("src");
        assert!(!src.exists());
        let pp = build_pythonpath(Some(&tmp)).expect("Some");
        let parts: Vec<PathBuf> = std::env::split_paths(&pp).collect();
        assert_eq!(parts.first().map(|p| p.as_path()), Some(src.as_path()));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn build_pythonpath_includes_src_when_present() {
        let tmp = tmp_workspace();
        let src = tmp.join("src");
        std::fs::create_dir(&src).unwrap();
        let pp = build_pythonpath(Some(&tmp)).expect("Some");
        // The src path appears first; we don't probe inheritance of host
        // PYTHONPATH here to keep the test hermetic.
        let parts: Vec<PathBuf> = std::env::split_paths(&pp).collect();
        assert_eq!(parts.first().map(|p| p.as_path()), Some(src.as_path()));
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn tmp_workspace() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("skope-process-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
