//! Spawn the per-session Python kernel as a subprocess.
//!
//! The host writes JSON commands to the child's stdin and reads JSON
//! envelopes from the child's stdout, one object per line in both
//! directions. The child's stderr is forwarded to the daemon's tracing
//! logs (anything Python emits before our bootstrap installs its own
//! sys.stdout/sys.stderr wrappers, or after they're restored).

use std::path::PathBuf;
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
pub fn spawn(python: &PythonPath) -> Result<Child, KernelStartError> {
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
    cmd.spawn().map_err(|source| KernelStartError::Spawn {
        path: path.clone(),
        source,
    })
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
}
