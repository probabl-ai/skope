//! Auto-spawn a daemon for the TUI when none is running.
//!
//! See `design/24-tui.md`. The TUI owns daemons it spawned and shuts
//! them down on exit; daemons we attached to are left alone.
//!
//! Strategy:
//! 1. Find the current binary via `std::env::current_exe()` so
//!    `cargo run -- tui` and `which skope` both work.
//! 2. Launch `<binary> daemon --workspace <ws>` (plus forwarded flags)
//!    as a child with stdio redirected to
//!    `<ws>/.skope/daemon/daemon.log`.
//! 3. Poll `.skope/daemon/lock` until the daemon publishes its endpoint.
//!    Surface the tail of `daemon.log` on failure.
//! 4. Return a `DaemonChild` whose `Drop` impl stops and reaps the retained
//!    child process.

use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::{debug, info, warn};

use crate::fs::daemon::LockFile;
use crate::fs::session::WorkspacePaths;
use crate::tui::client::{target_for_lock, ConnectTarget};

/// Options forwarded to the spawned daemon. Mirrors the subset of
/// `skope daemon` flags that the TUI exposes via passthrough. An omitted
/// HTTP address uses an OS-selected loopback port rather than the direct
/// daemon command's fixed default.
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    pub session: Option<String>,
    pub python: Option<PathBuf>,
    pub http: Option<std::net::SocketAddr>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub autonomy: Option<String>,
    pub debug: bool,
    /// Override the user config root for isolated subprocess tests.
    pub config_home: Option<PathBuf>,
    /// Override the binary used to start the daemon. Defaults to
    /// `std::env::current_exe()`. Tests use this to point at the
    /// cargo-built `skope` binary without having to shell out.
    pub binary: Option<PathBuf>,
}

/// Handle to an auto-spawned daemon. On drop, an owned child is stopped
/// and reaped; MCP explicitly detaches daemons that must outlive it.
pub struct DaemonChild {
    pid: u32,
    process: crate::platform::DaemonProcess,
    child: Option<std::process::Child>,
}

impl DaemonChild {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Leave the daemon running while releasing this process's child handle.
    pub fn detach(mut self) {
        self.detach_child();
    }

    /// Best-effort graceful shutdown:
    ///   - request cooperative interruption;
    ///   - poll for up to `wait` for the process to disappear;
    ///   - force termination on timeout.
    ///
    /// Returns `Ok(())` even if the process was already gone. Idempotent.
    pub fn shutdown(&mut self, wait: Duration) -> Result<()> {
        if self.exited()? {
            return Ok(());
        }
        // SIGINT first — the daemon installs a Ctrl-C handler that
        // unwinds cleanly. SIGTERM is uncaught and would still work,
        // but SIGINT lets the kernel teardown + lock cleanup run.
        if let Err(error) = self.process.interrupt() {
            debug!(pid = self.pid, %error, "daemon interrupt failed");
        }
        if self.wait_for_exit(wait)? {
            return Ok(());
        }
        warn!(pid = self.pid, "daemon did not exit on SIGINT; force kill");
        self.process.kill().context("kill daemon")?;
        if !self.wait_for_exit(Duration::from_secs(1))? {
            anyhow::bail!("daemon {} remained alive after force kill", self.pid);
        }
        Ok(())
    }

    fn exited(&mut self) -> Result<bool> {
        let Some(child) = self.child.as_mut() else {
            return Ok(true);
        };
        if child.try_wait().context("poll daemon child")?.is_some() {
            self.child.take();
            return Ok(true);
        }
        Ok(false)
    }

    fn wait_for_exit(&mut self, wait: Duration) -> Result<bool> {
        let deadline = Instant::now() + wait;
        loop {
            if self.exited()? {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn detach_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        // Synchronous best-effort fallback for panic paths. The normal
        // exit path calls `shutdown(5s)` explicitly; this branch only
        // runs when we couldn't.
        if self.child.is_some() {
            let _ = self.shutdown(Duration::from_secs(2));
        }
    }
}

/// Spawn a daemon and return the endpoint it published plus its owned child.
pub fn spawn_daemon(
    workspace: &Path,
    options: &SpawnOptions,
) -> Result<(ConnectTarget, DaemonChild)> {
    let workspace = std::path::absolute(workspace).context("resolve workspace path")?;
    let workspace = workspace.as_path();
    let paths = WorkspacePaths::new(workspace.to_path_buf());
    crate::fs::daemon::bootstrap(&paths).context("bootstrap .skope dirs")?;

    let log_path = paths.daemon_dir().join("daemon.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    let log_err = log.try_clone().context("clone daemon log fd")?;

    let exe = match &options.binary {
        Some(p) => p.clone(),
        None => std::env::current_exe().context("locate current skope binary")?,
    };

    let mut cmd = Command::new(&exe);
    cmd.arg("daemon")
        .arg("--workspace")
        .arg(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));

    if let Some(session) = &options.session {
        cmd.arg("--session").arg(session);
    }
    if let Some(python) = &options.python {
        cmd.arg("--python").arg(python);
    }
    let http = options
        .http
        .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 0)));
    cmd.arg("--http").arg(http.to_string());
    if let Some(model) = &options.model {
        cmd.arg("--model").arg(model);
    }
    if let Some(provider) = &options.provider {
        cmd.arg("--provider").arg(provider);
    }
    if let Some(base_url) = &options.base_url {
        cmd.arg("--base-url").arg(base_url);
    }
    if let Some(autonomy) = &options.autonomy {
        cmd.arg("--autonomy").arg(autonomy);
    }
    if options.debug {
        cmd.arg("--debug");
    }
    if let Some(config_home) = &options.config_home {
        cmd.env("SKOPE_HOME", config_home);
    }

    info!(
        exe = %exe.display(),
        workspace = %workspace.display(),
        "spawning daemon"
    );
    debug!(args = ?cmd.get_args().collect::<Vec<&OsStr>>(), "daemon argv");

    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(crate::platform::CREATE_NEW_PROCESS_GROUP);

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "spawn `{} daemon --workspace {}`",
            exe.display(),
            workspace.display()
        )
    })?;
    let child_pid = child.id();
    let process = crate::platform::DaemonProcess::new(child_pid);

    // Poll until this child publishes the listener address, in two phases.
    // The daemon takes its lock before preparing the workspace Python
    // environment, so once the lock is ours we know it is alive and working
    // and we have to outwait a cold `uv sync` / `pixi install`. Before that
    // point nothing is running yet, so stay impatient. A daemon that dies
    // either way is caught by `try_wait` below, not by these deadlines.
    const REGISTER_WAIT: Duration = Duration::from_secs(8);
    const PREPARE_WAIT: Duration = Duration::from_secs(300);
    let mut deadline = Instant::now() + REGISTER_WAIT;
    let mut phase = "register with the daemon lock";
    loop {
        match LockFile::read(&paths) {
            Ok(Some(lock)) if lock.pid == child_pid => {
                if lock.tcp_addr.is_some() {
                    info!(pid = lock.pid, "daemon ready");
                    let target = target_for_lock(workspace, &lock)?;
                    return Ok((
                        target,
                        DaemonChild {
                            pid: lock.pid,
                            process,
                            child: Some(child),
                        },
                    ));
                }
                if phase != "finish startup" {
                    info!(pid = lock.pid, "daemon registered; awaiting listener");
                    deadline = Instant::now() + PREPARE_WAIT;
                    phase = "finish startup";
                }
            }
            Ok(_) => {}
            Err(e) => debug!(error = %e, "lock read error during spawn poll"),
        }
        if let Some(status) = child.try_wait().context("poll daemon startup")? {
            let tail = tail_log(&log_path, 50);
            bail!(
                "daemon exited during startup with {status}. Tail of {}:\n{}",
                log_path.display(),
                tail
            );
        }
        if Instant::now() >= deadline {
            let mut owned = DaemonChild {
                pid: child_pid,
                process,
                child: Some(child),
            };
            let _ = owned.shutdown(Duration::from_secs(2));
            let tail = tail_log(&log_path, 50);
            bail!(
                "daemon failed to {phase} in time. Tail of {}:\n{}",
                log_path.display(),
                tail
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn tail_log(path: &Path, lines: usize) -> String {
    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return "(log unreadable)".into(),
    };
    let collected: Vec<&str> = content.lines().collect();
    let start = collected.len().saturating_sub(lines);
    collected[start..].join("\n")
}
