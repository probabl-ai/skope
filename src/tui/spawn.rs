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
//! 3. Poll `.skope/daemon/lock` until it appears with a live pid, up
//!    to a small timeout. Surface the tail of `daemon.log` on failure.
//! 4. Return a `DaemonChild` whose `Drop` impl SIGTERMs the daemon if
//!    the lock still points at our pid (defends against killing an
//!    unrelated daemon that came up later).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::{debug, info, warn};

use crate::fs::daemon::{pid_is_alive, LockFile};
use crate::fs::session::WorkspacePaths;

/// Options forwarded to the spawned daemon. Mirrors the subset of
/// `skope daemon` flags that the TUI exposes via passthrough; anything
/// not set here falls through to the daemon's own defaults.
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
    /// Override the binary used to start the daemon. Defaults to
    /// `std::env::current_exe()`. Tests use this to point at the
    /// cargo-built `skope` binary without having to shell out.
    pub binary: Option<PathBuf>,
}

/// Handle to a daemon the TUI started. On drop, the process is signalled
/// to terminate (best-effort, synchronous via `libc::kill`).
pub struct DaemonChild {
    pid: u32,
    workspace: PathBuf,
    log_path: PathBuf,
    /// `true` once `shutdown` has run successfully; suppresses the
    /// `Drop` fallback so we don't signal a daemon twice.
    shut_down: bool,
}

impl DaemonChild {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Best-effort graceful shutdown:
    ///   - re-read the lock to confirm we still own this pid;
    ///   - SIGTERM;
    ///   - poll for up to `wait` for the process to disappear;
    ///   - SIGKILL on timeout.
    ///
    /// Returns `Ok(())` even if the process was already gone. Idempotent.
    pub fn shutdown(&mut self, wait: Duration) -> Result<()> {
        if self.shut_down {
            return Ok(());
        }
        if !self.still_owned() {
            debug!(pid = self.pid, "daemon no longer owned by us; skipping");
            self.shut_down = true;
            return Ok(());
        }
        // SIGINT first — the daemon installs a Ctrl-C handler that
        // unwinds cleanly. SIGTERM is uncaught and would still work,
        // but SIGINT lets the kernel teardown + lock cleanup run.
        send_signal(self.pid, libc::SIGINT);
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if !pid_is_alive(self.pid) {
                self.shut_down = true;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Last-chance re-check: the deadline + the liveness probe race;
        // a process that exited 1ms before the deadline fires would
        // still trigger the warning. Re-probe once before we
        // escalate so we don't log a spurious SIGKILL.
        if !pid_is_alive(self.pid) {
            self.shut_down = true;
            return Ok(());
        }
        warn!(pid = self.pid, "daemon did not exit on SIGINT; SIGKILL");
        send_signal(self.pid, libc::SIGKILL);
        self.shut_down = true;
        Ok(())
    }

    fn still_owned(&self) -> bool {
        let paths = WorkspacePaths::new(self.workspace.clone());
        match LockFile::read(&paths) {
            Ok(Some(lock)) => lock.pid == self.pid,
            _ => false,
        }
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        // Synchronous best-effort fallback for panic paths. The normal
        // exit path calls `shutdown(5s)` explicitly; this branch only
        // runs when we couldn't.
        if !self.shut_down {
            let _ = self.shutdown(Duration::from_secs(2));
        }
    }
}

/// Spawn a daemon and wait for its lock file to appear.
pub fn spawn_daemon(workspace: &Path, options: &SpawnOptions) -> Result<DaemonChild> {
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
    if let Some(http) = options.http {
        cmd.arg("--http").arg(http.to_string());
    }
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

    info!(
        exe = %exe.display(),
        workspace = %workspace.display(),
        "spawning daemon"
    );
    debug!(args = ?cmd.get_args().collect::<Vec<&OsStr>>(), "daemon argv");

    let child = cmd.spawn().with_context(|| {
        format!(
            "spawn `{} daemon --workspace {}`",
            exe.display(),
            workspace.display()
        )
    })?;
    let _child_pid = child.id();

    // We don't keep the `Child` handle: the daemon will outlive this
    // `Command` invocation regardless, and we identify it later via the
    // lock file (which is the authoritative record). The child handle
    // wouldn't help us SIGTERM a process that detaches from its parent
    // anyway.
    drop(child);

    // Poll for the lock + socket file to appear. The daemon writes the
    // lock during bootstrap (in `acquire()`) and `UnixListener::bind`
    // creates the socket file once the listener in `core::run` is ready
    // to accept. We deliberately don't probe-connect here: that opened
    // an extra UDS connection per spawn, churned a half-completed WS
    // handshake on the daemon side, and showed up as a spurious
    // `ws handshake failed` warning in the daemon log. The caller's own
    // `connect()` does the real handshake.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match LockFile::read(&paths) {
            Ok(Some(lock)) if pid_is_alive(lock.pid) => {
                let sock_abs = if lock.sock.is_absolute() {
                    lock.sock.clone()
                } else {
                    workspace.join(&lock.sock)
                };
                if sock_abs.exists() {
                    info!(pid = lock.pid, sock = %sock_abs.display(), "daemon ready");
                    return Ok(DaemonChild {
                        pid: lock.pid,
                        workspace: workspace.to_path_buf(),
                        log_path,
                        shut_down: false,
                    });
                }
            }
            Ok(_) => {}
            Err(e) => debug!(error = %e, "lock read error during spawn poll"),
        }
        if Instant::now() >= deadline {
            let tail = tail_log(&log_path, 50);
            bail!(
                "daemon did not come up within 8s. Tail of {}:\n{}",
                log_path.display(),
                tail
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn send_signal(pid: u32, sig: libc::c_int) {
    // SAFETY: pid and signal number are valid C ints.
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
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
