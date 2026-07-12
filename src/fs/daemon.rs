//! Workspace daemon state: directory bootstrap and the daemon lock file.
//!
//! On bootstrap we ensure the skope state layout exists under
//! `.skope/`: `sessions/` and `daemon/`. Per-step snapshots live
//! under `.skope/sessions/<session>/snapshots/`. The lock file at
//! `.skope/daemon/lock` records the running daemon's pid, socket
//! path, session id, and start time so other clients can discover it.

use std::fs;
use std::fs::File;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::fs::session::WorkspacePaths;

/// Ensure every expected workspace directory exists. Idempotent.
pub fn bootstrap(paths: &WorkspacePaths) -> Result<()> {
    for dir in [paths.skope_dir(), paths.sessions_dir(), paths.daemon_dir()] {
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    }
    Ok(())
}

/// Contents of `daemon/lock`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockFile {
    pub pid: u32,
    pub sock: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_addr: Option<SocketAddr>,
    pub session_id: String,
    pub started_at: String,
}

/// Lifetime-held exclusive ownership of one workspace daemon.
#[derive(Debug)]
pub struct DaemonLock {
    sock: PathBuf,
    _file: File,
}

impl DaemonLock {
    pub fn sock(&self) -> &std::path::Path {
        &self.sock
    }
}

impl LockFile {
    pub fn path(paths: &WorkspacePaths) -> PathBuf {
        paths.daemon_dir().join("lock")
    }

    pub fn sock_path(paths: &WorkspacePaths) -> PathBuf {
        paths.daemon_dir().join("sock")
    }

    fn owner_path(paths: &WorkspacePaths) -> PathBuf {
        paths.daemon_dir().join("owner.lock")
    }

    /// Whether a daemon currently holds this workspace's ownership lock.
    pub fn owner_active(paths: &WorkspacePaths) -> Result<bool> {
        let path = Self::owner_path(paths);
        let file = match File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("open daemon owner lock"),
        };
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(error)) => {
                Err(error).context("probe daemon owner lock")
            }
        }
    }

    /// Write the lock file atomically (write to a temp file in the same dir,
    /// then rename). Caller is expected to hold the conceptual lock — we
    /// don't do file-locking; see `acquire`.
    pub fn write(&self, paths: &WorkspacePaths) -> Result<()> {
        let path = Self::path(paths);
        let parent = path.parent().context("lock has no parent dir")?;
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;

        let tmp = parent.join(format!("lock.tmp.{}", self.pid));
        let json = serde_json::to_vec_pretty(self).context("serialize lock")?;
        fs::write(&tmp, json).with_context(|| format!("write {}", tmp.display()))?;
        crate::platform::replace_file(&tmp, &path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    }

    /// Read an existing lock file. Returns `Ok(None)` if it does not exist.
    pub fn read(paths: &WorkspacePaths) -> Result<Option<Self>> {
        let path = Self::path(paths);
        match fs::read(&path) {
            Ok(bytes) => {
                let lock: LockFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", path.display()))?;
                Ok(Some(lock))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    /// Rewrite the lock's `session_id` after an in-daemon session switch,
    /// preserving the daemon identity and published endpoints.
    pub fn update_session(
        paths: &WorkspacePaths,
        session_id: &str,
        tcp_addr: SocketAddr,
    ) -> Result<()> {
        let mut lock = Self::read_owned_or_rebuild(paths, session_id, tcp_addr)?;
        lock.session_id = session_id.to_string();
        lock.write(paths)
    }

    /// Publish the TCP listener's actual address after bind. This is
    /// required for Windows discovery and for port `0` on every platform.
    pub fn update_tcp_addr(
        paths: &WorkspacePaths,
        session_id: &str,
        tcp_addr: SocketAddr,
    ) -> Result<()> {
        let mut lock = Self::read_owned_or_rebuild(paths, session_id, tcp_addr)?;
        lock.tcp_addr = Some(tcp_addr);
        lock.write(paths)
    }

    fn read_owned_or_rebuild(
        paths: &WorkspacePaths,
        session_id: &str,
        tcp_addr: SocketAddr,
    ) -> Result<Self> {
        match Self::read(paths) {
            Ok(Some(lock)) if lock.pid == std::process::id() => Ok(lock),
            Ok(Some(lock)) => bail!("daemon lock ownership changed to pid {}", lock.pid),
            Ok(None) | Err(_) => {
                let started_at = time::OffsetDateTime::now_utc()
                    .format(&time::format_description::well_known::Rfc3339)
                    .context("format started_at")?;
                Ok(Self {
                    pid: std::process::id(),
                    sock: Self::sock_path(paths),
                    tcp_addr: Some(tcp_addr),
                    session_id: session_id.to_string(),
                    started_at,
                })
            }
        }
    }

    /// Remove the lock file if present. Used on graceful shutdown.
    pub fn remove(paths: &WorkspacePaths) -> Result<()> {
        let path = Self::path(paths);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
        }
    }
}

/// Acquire exclusive workspace ownership for the daemon's lifetime.
pub fn acquire(paths: &WorkspacePaths, session_id: &str) -> Result<DaemonLock> {
    let sock = LockFile::sock_path(paths);

    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(LockFile::owner_path(paths))
        .context("open daemon owner lock")?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!("daemon already running"),
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(error).context("acquire daemon owner lock")
        }
    }

    if let Some(existing) = LockFile::read(paths)? {
        // Versions before owner.lock relied only on the metadata pid. Keep
        // honoring a live legacy daemon so an upgrade cannot start a second
        // writer for the same workspace.
        if pid_is_alive(existing.pid) {
            bail!(
                "daemon already running (pid {}, sock {})",
                existing.pid,
                existing.sock.display()
            );
        }
        // Stale lock — clean any leftover socket file so bind() will succeed.
        let stale_sock = if existing.sock.is_absolute() {
            existing.sock
        } else {
            paths.root().join(existing.sock)
        };
        let _ = fs::remove_file(stale_sock);
    }
    // Also defensively remove any stray socket file at our target path.
    let _ = fs::remove_file(&sock);

    let started_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .context("format started_at")?;
    let lock = LockFile {
        pid: std::process::id(),
        sock: sock.clone(),
        tcp_addr: None,
        session_id: session_id.to_string(),
        started_at,
    };
    lock.write(paths)?;
    Ok(DaemonLock { sock, _file: file })
}

/// True if a process with `pid` is currently alive.
pub fn pid_is_alive(pid: u32) -> bool {
    crate::platform::process_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::session::WorkspacePaths;
    use std::env;
    use ulid::Ulid;

    fn tmp_workspace() -> WorkspacePaths {
        let mut p = env::temp_dir();
        p.push(format!("skope-state-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        WorkspacePaths::new(p)
    }

    #[test]
    fn bootstrap_creates_dirs() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        assert!(ws.skope_dir().is_dir());
        assert!(ws.sessions_dir().is_dir());
        assert!(ws.daemon_dir().is_dir());
    }

    #[test]
    fn bootstrap_is_idempotent() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        std::fs::write(ws.sessions_dir().join("keep"), "v").unwrap();
        // Second run must not blow away existing contents.
        bootstrap(&ws).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.sessions_dir().join("keep")).unwrap(),
            "v"
        );
    }

    #[test]
    fn lockfile_roundtrip() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        let lock = LockFile {
            pid: 12345,
            sock: ws.daemon_dir().join("sock"),
            tcp_addr: Some("127.0.0.1:8765".parse().unwrap()),
            session_id: "2026-05-24-143012-bright-fox".into(),
            started_at: "2026-05-24T14:30:12Z".into(),
        };
        lock.write(&ws).unwrap();
        let read = LockFile::read(&ws).unwrap().unwrap();
        assert_eq!(read, lock);
        LockFile::remove(&ws).unwrap();
        assert!(LockFile::read(&ws).unwrap().is_none());
    }

    #[test]
    fn acquire_takes_over_stale_lock() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();

        // Plant a stale lock with a pid that is almost certainly dead.
        let stale = LockFile {
            pid: 1, // init; kill(1,0) succeeds for root only — on macOS it
            // returns EPERM rather than ESRCH, so we use a definitely
            // dead pid instead.
            sock: ws.daemon_dir().join("old-sock"),
            tcp_addr: None,
            session_id: "old".into(),
            started_at: "1970-01-01T00:00:00Z".into(),
        };
        // Use a pid we are confident is dead: very large.
        let stale = LockFile {
            pid: 999_999_999,
            ..stale
        };
        stale.write(&ws).unwrap();

        let lock = acquire(&ws, "2026-05-24-143012-bright-fox").unwrap();
        assert_eq!(lock.sock(), ws.daemon_dir().join("sock"));
        let lock = LockFile::read(&ws).unwrap().unwrap();
        assert_eq!(lock.pid, std::process::id());
    }

    #[test]
    fn update_session_rewrites_id_and_preserves_identity() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        let daemon_lock = acquire(&ws, "2026-05-24-143012-bright-fox").unwrap();

        let addr = "127.0.0.1:43210".parse().unwrap();
        LockFile::update_tcp_addr(&ws, "2026-05-24-143012-bright-fox", addr).unwrap();
        LockFile::update_session(&ws, "2026-06-10-091422-calm-river", addr).unwrap();
        let lock = LockFile::read(&ws).unwrap().unwrap();
        assert_eq!(lock.session_id, "2026-06-10-091422-calm-river");
        assert_eq!(lock.pid, std::process::id());
        assert_eq!(lock.sock, daemon_lock.sock());
        assert_eq!(lock.tcp_addr, Some(addr));
    }

    #[test]
    fn update_session_rebuilds_missing_lock() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        let addr = "127.0.0.1:43210".parse().unwrap();
        LockFile::update_session(&ws, "2026-06-10-091422-calm-river", addr).unwrap();
        let lock = LockFile::read(&ws).unwrap().unwrap();
        assert_eq!(lock.pid, std::process::id());
        assert_eq!(lock.session_id, "2026-06-10-091422-calm-river");
        assert_eq!(lock.tcp_addr, Some(addr));
    }

    #[test]
    fn update_session_rejects_foreign_lock() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        let lock = LockFile {
            pid: std::process::id().saturating_add(1),
            sock: LockFile::sock_path(&ws),
            tcp_addr: Some("127.0.0.1:43210".parse().unwrap()),
            session_id: "old".into(),
            started_at: "now".into(),
        };
        lock.write(&ws).unwrap();

        assert!(LockFile::update_session(&ws, "new", "127.0.0.1:1".parse().unwrap()).is_err());
        assert_eq!(LockFile::read(&ws).unwrap().unwrap(), lock);
    }

    #[test]
    fn acquire_refuses_when_live_daemon_holds_lock() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        let _held = acquire(&ws, "x").unwrap();
        let err = acquire(&ws, "y").unwrap_err();
        assert!(format!("{err:#}").contains("daemon already running"));
    }

    #[test]
    fn acquire_refuses_live_legacy_metadata_without_owner_lock() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        LockFile {
            pid: std::process::id(),
            sock: LockFile::sock_path(&ws),
            tcp_addr: None,
            session_id: "legacy".into(),
            started_at: "now".into(),
        }
        .write(&ws)
        .unwrap();

        let error = acquire(&ws, "new").unwrap_err();
        assert!(error.to_string().contains("daemon already running"));
    }

    #[test]
    fn legacy_lock_without_tcp_addr_still_parses() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        std::fs::write(
            LockFile::path(&ws),
            r#"{"pid":1,"sock":"daemon/sock","session_id":"x","started_at":"now"}"#,
        )
        .unwrap();
        assert_eq!(LockFile::read(&ws).unwrap().unwrap().tcp_addr, None);
    }
}
