//! Spawn the per-session Python kernel as a subprocess.
//!
//! The host writes JSON commands to the child's stdin and reads
//! envelopes on a dedicated protocol pipe inherited as fd 3 in the
//! child. The child's stdout and stderr carry verbatim cell output
//! (including writes from native libraries such as CatBoost that bypass
//! Python's `sys.stdout`); the daemon re-emits each line as a `Stdout`
//! or `Stderr` envelope attributed to the currently-running cell.
//!
//! See `design/03-transport.md` ("Kernel ↔ daemon pipe layout").

use std::ffi::OsString;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

use anyhow::{Context, Result};
use thiserror::Error;
use tokio::process::{Child, Command};

use crate::kernel::bootstrap::PYTHON;

/// Serializes concurrent kernel spawns inside one daemon (or test
/// binary) process. macOS does not have `pipe2`, so the std pipe
/// creation has a small race between `pipe()` and the two `fcntl`
/// `FD_CLOEXEC` sets used to make the pipe fds close-on-exec. Two
/// concurrent forks can therefore leak each other's pipe fds into each
/// other's children, which on a multi-kernel host (or a multi-test
/// runner) manifests as cross-stream contamination on stdout/stderr.
///
/// Production only ever spawns one kernel per session, so this is
/// strictly a defensive measure. Hold the lock for as little as
/// possible — just the pipe creation + `cmd.spawn()` call.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// The fd number the kernel reads protocol envelopes from (unix only).
/// Must match the value the bootstrap probes via `os.fstat(_PROTOCOL_FD)`.
#[cfg(unix)]
pub const PROTOCOL_FD: libc::c_int = 3;

/// The protocol channel the parent keeps and the caller wires into an
/// async reader (see `kernel::handle::adopt_protocol_fd`).
///
/// On unix this is the read end of the fd-3 pipe. On Windows there is no
/// fd inheritance, so it is a named-pipe server the child connects to by
/// name (`SKOPE_PROTOCOL_PIPE`); see `design/03-transport.md`.
#[cfg(unix)]
pub type ProtocolChannel = OwnedFd;
#[cfg(windows)]
pub type ProtocolChannel = tokio::net::windows::named_pipe::NamedPipeServer;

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
    #[error("failed to create kernel protocol pipe: {0}")]
    Pipe(#[source] std::io::Error),
}

/// Try the usual interpreter names on PATH, returning the first that
/// exists. On Windows the canonical launcher is `py`, and executables
/// carry a `.exe` suffix (handled in `which` via PATHEXT).
pub fn find_python() -> Result<PythonPath, KernelStartError> {
    #[cfg(windows)]
    let names: &[&str] = &["py", "python", "python3"];
    #[cfg(not(windows))]
    let names: &[&str] = &["python3", "python"];
    for name in names {
        if let Ok(path) = which(name) {
            return Ok(PythonPath(path));
        }
    }
    Err(KernelStartError::NotFound)
}

/// Outcome of spawning the kernel: the child handle plus the read end
/// of the protocol pipe that the kernel writes JSON envelopes to. The
/// caller owns the fd and is responsible for wiring it into an async
/// reader.
pub struct SpawnedKernel {
    pub child: Child,
    pub protocol: ProtocolChannel,
}

/// Spawn a kernel subprocess.
///
/// stdin/stdout/stderr are piped. In addition, a dedicated pipe is
/// created whose read end stays in the parent and whose write end is
/// installed in the child as fd 3 (see `PROTOCOL_FD`). The kernel
/// bootstrap writes structured envelopes to fd 3; stdout and stderr
/// carry verbatim cell output.
///
/// When `workspace_root` is `Some`, `<root>/src` is prepended to
/// `PYTHONPATH` so `from <pkg>.<module> import …` works for code under
/// `src/<pkg>/` without `sys.path.insert` boilerplate. The path is
/// added unconditionally — Python silently ignores `sys.path` entries
/// that don't exist on disk, and the bootstrap re-checks the directory
/// each cell so packages created mid-session become importable on the
/// next cell.
///
/// `SKOPE_WORKSPACE_ROOT` is set so the in-process bootstrap can find
/// the workspace independently.
pub fn spawn(
    python: &PythonPath,
    workspace_root: Option<&Path>,
) -> Result<SpawnedKernel, KernelStartError> {
    // Take the spawn lock for the whole channel-creation + fork window;
    // see SPAWN_LOCK for the rationale.
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|p| p.into_inner());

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
        .kill_on_drop(true);
    if let Some(root) = workspace_root {
        if let Some(pp) = build_pythonpath(Some(root)) {
            cmd.env("PYTHONPATH", pp);
        }
        cmd.env("SKOPE_WORKSPACE_ROOT", root);
    }

    spawn_with_channel(cmd, &path)
}

/// Unix: create the fd-3 pipe, install its write end in the child via
/// `pre_exec`, and keep the read end as the protocol channel.
#[cfg(unix)]
fn spawn_with_channel(mut cmd: Command, path: &Path) -> Result<SpawnedKernel, KernelStartError> {
    let (parent_read, child_write) = make_pipe().map_err(KernelStartError::Pipe)?;
    let child_write_fd: libc::c_int = child_write.as_raw_fd();

    // Tell the bootstrap which fd to write envelopes to. Also serves as a
    // feature-flag: if absent, the bootstrap falls back to sys.__stdout__
    // (used by manual / debug runs).
    cmd.env("SKOPE_PROTOCOL_FD", PROTOCOL_FD.to_string())
        // Run the child in its own process group so we can signal the whole
        // tree on shutdown without taking down our own daemon.
        .process_group(0);

    // Install the protocol write end as fd 3 in the child. Done in
    // pre_exec so it runs after fork and before exec — safe to use
    // async-signal-safe libc calls only.
    //
    // SAFETY: dup2 / fcntl are async-signal-safe and side-effect-free
    // outside this child. We close the original `child_write_fd` (which
    // was inherited unchanged across fork) only if it's not already 3.
    unsafe {
        let raw = child_write_fd;
        cmd.pre_exec(move || {
            if raw != PROTOCOL_FD {
                if libc::dup2(raw, PROTOCOL_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Close the duplicate.
                libc::close(raw);
            }
            // Clear FD_CLOEXEC on fd 3 so it survives exec.
            let flags = libc::fcntl(PROTOCOL_FD, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(PROTOCOL_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd.spawn().map_err(|source| KernelStartError::Spawn {
        path: path.to_path_buf(),
        source,
    })?;

    // Parent no longer needs the write end; dropping it ensures the read
    // end sees EOF when the child exits.
    drop(child_write);

    Ok(SpawnedKernel {
        child,
        protocol: parent_read,
    })
}

/// Windows: no fd inheritance. Create a named-pipe server and pass its
/// name to the child via `SKOPE_PROTOCOL_PIPE`; the bootstrap opens the
/// pipe by name. The child runs in a new process group so `CTRL_BREAK`
/// can target it (see `platform::interrupt`). The returned server is
/// connected by `adopt_protocol_fd` once the child is up.
#[cfg(windows)]
fn spawn_with_channel(mut cmd: Command, path: &Path) -> Result<SpawnedKernel, KernelStartError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    // Unique per spawn so concurrent kernels never share a pipe name.
    let pipe_name = format!(r"\\.\pipe\skope-protocol-{}", ulid::Ulid::new());
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)
        .map_err(KernelStartError::Pipe)?;

    cmd.env("SKOPE_PROTOCOL_PIPE", &pipe_name)
        .creation_flags(crate::platform::CREATE_NEW_PROCESS_GROUP);

    let child = cmd.spawn().map_err(|source| KernelStartError::Spawn {
        path: path.to_path_buf(),
        source,
    })?;

    Ok(SpawnedKernel {
        child,
        protocol: server,
    })
}

/// Create a unidirectional pipe (read, write) with FD_CLOEXEC set on
/// both ends. The child clears CLOEXEC on the write end (after dup2 to
/// fd 3) in `pre_exec` so it survives exec.
///
/// Setting CLOEXEC on both ends as soon as the pipe exists is the only
/// way to keep the fds from leaking into a sibling subprocess on a
/// platform without `pipe2` (macOS). The leak window is tiny but real
/// when multiple kernels are spawned concurrently from the same
/// process — see `SPAWN_LOCK`.
#[cfg(unix)]
fn make_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds: [libc::c_int; 2] = [-1, -1];
    // SAFETY: pipe writes two fds to a stack array we own.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe(2) returned 0, so both fds are valid and owned.
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec(read.as_raw_fd())?;
    set_cloexec(write.as_raw_fd())?;
    Ok((read, write))
}

#[cfg(unix)]
fn set_cloexec(fd: libc::c_int) -> std::io::Result<()> {
    // SAFETY: fcntl on an owned fd is safe.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Compute the `PYTHONPATH` to pass to the kernel (or to a standalone
/// script subprocess — see `src/scripts/process.rs`).
///
/// Returns `Some` whenever a workspace root is supplied; the returned
/// value is `<workspace_root>/src` followed by the host's existing
/// `PYTHONPATH` (if any), joined with the platform path separator. The
/// entry is added even if `<root>/src` does not yet exist on disk —
/// Python ignores non-existent `sys.path` entries, and the bootstrap
/// invalidates the import cache between cells so a `src/` directory
/// created mid-session becomes importable without restarting the
/// kernel. Returns `None` only when `workspace_root` is `None`.
pub(crate) fn build_pythonpath(workspace_root: Option<&Path>) -> Option<OsString> {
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
        for candidate in name_candidates(name) {
            let p = dir.join(&candidate);
            if is_executable(&p) {
                return Ok(p);
            }
        }
    }
    Err(anyhow::anyhow!("not found"))
}

/// Names to probe for `name` in a PATH dir. On Windows an executable
/// carries an extension, so append each PATHEXT-listed suffix (the bare
/// name is tried first in case it already has one).
#[cfg(windows)]
fn name_candidates(name: &str) -> Vec<String> {
    let mut out = vec![name.to_string()];
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.BAT;.CMD".into());
    for ext in pathext.split(';').filter(|e| !e.is_empty()) {
        out.push(format!("{name}{}", ext.to_ascii_lowercase()));
    }
    out
}

#[cfg(not(windows))]
fn name_candidates(name: &str) -> Vec<String> {
    vec![name.to_string()]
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
