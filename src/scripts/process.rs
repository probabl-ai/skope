//! Spawn a Python script as a fresh child process.
//!
//! Simpler cousin of [`crate::kernel::process::spawn`]:
//!
//! - No protocol pipe (`fd 3`). Scripts don't speak the kernel
//!   envelope protocol — they just print.
//! - `stdin` is `Stdio::null()`. Scripts are non-interactive; a stray
//!   `input()` must not hang the run.
//! - Same `PYTHONIOENCODING=utf-8`, `PYTHONUNBUFFERED=1`,
//!   `PYTHONDONTWRITEBYTECODE=1`, and same `PYTHONPATH` augmentation
//!   (`<workspace>/src` first) so `from <pkg>.<mod> import …` works
//!   identically to a cell-spawned `subprocess.run`.
//! - Own process group via `process_group(0)` so the daemon can signal
//!   the entire child tree (including grandchildren spawned by the
//!   script) on cancel/timeout without affecting itself.
//! - `SKOPE_PROTOCOL_FD` is removed from the environment as
//!   belt-and-braces: a script must never be tempted to write structured
//!   envelopes back on the parent's protocol channel.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::process::{Child, Command};

use crate::kernel::process::{build_pythonpath, PythonPath};

/// Spawn `python <script_abs> [args…]` rooted at `workspace_root`.
///
/// `script_abs` must already have been canonicalised and verified to
/// live inside `workspace_root`; callers go through
/// [`crate::files::paths::canonicalize_within`] for that.
pub fn spawn_script(
    python: &PythonPath,
    workspace_root: &Path,
    script_abs: &Path,
    args: &[String],
) -> Result<Child> {
    let mut cmd = Command::new(python.as_path());
    cmd.arg(script_abs)
        .args(args)
        .current_dir(workspace_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUNBUFFERED", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        // Scripts must not pretend to be the kernel; clear the protocol
        // channel hints even if they somehow leaked in.
        .env_remove("SKOPE_PROTOCOL_FD")
        .env_remove("SKOPE_PROTOCOL_PIPE")
        .env("SKOPE_WORKSPACE_ROOT", workspace_root)
        .kill_on_drop(true);
    // Own process group so the daemon can signal the entire child tree
    // (incl. grandchildren) on cancel/timeout without hitting itself.
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(crate::platform::CREATE_NEW_PROCESS_GROUP);
    if let Some(pp) = build_pythonpath(Some(workspace_root)) {
        cmd.env("PYTHONPATH", pp);
    }
    cmd.spawn().with_context(|| {
        format!(
            "spawn script {} via {}",
            script_abs.display(),
            python.as_path().display()
        )
    })
}
