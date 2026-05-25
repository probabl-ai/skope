//! Workspace state: directory bootstrap and the daemon lock file.
//!
//! On bootstrap we ensure the skope state layout exists under
//! `.skope/`: `notebooks/`, `values/`, `state/`. Per-step snapshots
//! live under `.skope/notebooks/<session>/snapshots/`. The lock file
//! at `.skope/state/lock` records the running daemon's pid, socket
//! path, session id, and start time so other clients can discover it.

use std::fs;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::fs::session::WorkspacePaths;

/// Ensure every expected workspace directory exists. Idempotent.
///
/// One-shot migration: if pre-`.skope/` top-level state dirs exist at
/// the workspace root (`notebooks/`, `values/`, `state/`, `snapshots/`),
/// move them under `.skope/` before creating anything. Safe to run
/// repeatedly: the migration only fires when the old dir exists and
/// the new one does not.
pub fn bootstrap(paths: &WorkspacePaths) -> Result<()> {
    migrate_legacy_layout(paths)?;
    for dir in [
        paths.skope_dir(),
        paths.notebooks_dir(),
        paths.values_dir(),
        paths.state_dir(),
    ] {
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    }
    Ok(())
}

/// Move legacy top-level state dirs into `.skope/`. Pre-`.skope/`
/// workspaces had `notebooks/`, `values/`, `state/`, `snapshots/` at
/// the workspace root. We `mv` each into the new home if (and only
/// if) the source exists and the destination does not. No-op on
/// fresh workspaces.
fn migrate_legacy_layout(paths: &WorkspacePaths) -> Result<()> {
    let root = paths.root();
    let skope = paths.skope_dir();
    let legacy = [
        ("notebooks", paths.notebooks_dir()),
        ("values", paths.values_dir()),
        ("state", paths.state_dir()),
        // Top-level `snapshots/` was bootstrapped historically but
        // never written to; per-session snapshots already live under
        // the session dir. Migrate it if present so users with a
        // stray folder aren't confused.
        ("snapshots", skope.join("snapshots")),
    ];
    let mut migrated_any = false;
    for (name, dst) in legacy.iter() {
        let src = root.join(name);
        if !src.exists() || dst.exists() {
            continue;
        }
        if !migrated_any {
            fs::create_dir_all(&skope).with_context(|| format!("create {}", skope.display()))?;
            migrated_any = true;
        }
        info!(from = %src.display(), to = %dst.display(), "migrate legacy state dir");
        fs::rename(&src, dst)
            .with_context(|| format!("migrate {} -> {}", src.display(), dst.display()))?;
    }
    Ok(())
}

/// Contents of `state/lock`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockFile {
    pub pid: u32,
    pub sock: PathBuf,
    pub session_id: String,
    pub started_at: String,
}

impl LockFile {
    pub fn path(paths: &WorkspacePaths) -> PathBuf {
        paths.state_dir().join("lock")
    }

    pub fn sock_path(paths: &WorkspacePaths) -> PathBuf {
        paths.state_dir().join("sock")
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
        fs::rename(&tmp, &path)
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

/// Try to acquire the workspace daemon lock. Returns the path the daemon
/// should bind to. Errors if a live daemon already holds the lock; takes
/// over stale locks (pid no longer alive) by overwriting.
pub fn acquire(paths: &WorkspacePaths, session_id: &str) -> Result<PathBuf> {
    let sock = LockFile::sock_path(paths);

    if let Some(existing) = LockFile::read(paths)? {
        if pid_is_alive(existing.pid) {
            bail!(
                "daemon already running (pid {}, sock {})",
                existing.pid,
                existing.sock.display()
            );
        }
        // Stale lock — clean any leftover socket file so bind() will succeed.
        let _ = fs::remove_file(&existing.sock);
    }
    // Also defensively remove any stray socket file at our target path.
    let _ = fs::remove_file(&sock);

    let started_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .context("format started_at")?;
    let lock = LockFile {
        pid: std::process::id(),
        sock: sock.clone(),
        session_id: session_id.to_string(),
        started_at,
    };
    lock.write(paths)?;
    Ok(sock)
}

fn pid_is_alive(pid: u32) -> bool {
    // SAFETY: `kill(pid, 0)` is a standard POSIX liveness probe with no side
    // effects beyond setting errno. Always safe.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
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
        assert!(ws.notebooks_dir().is_dir());
        assert!(ws.values_dir().is_dir());
        assert!(ws.state_dir().is_dir());
    }

    #[test]
    fn bootstrap_migrates_legacy_top_level_dirs() {
        let ws = tmp_workspace();
        // Plant the old layout at the workspace root.
        let root = ws.root();
        for name in ["notebooks", "values", "state", "snapshots"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("marker"), name).unwrap();
        }
        bootstrap(&ws).unwrap();
        // New homes carry the markers; old top-level dirs are gone.
        for name in ["notebooks", "values", "state"] {
            assert!(!root.join(name).exists(), "{name} should have moved");
        }
        assert!(
            !root.join("snapshots").exists(),
            "snapshots should have moved"
        );
        assert_eq!(
            std::fs::read_to_string(ws.notebooks_dir().join("marker")).unwrap(),
            "notebooks"
        );
        assert_eq!(
            std::fs::read_to_string(ws.values_dir().join("marker")).unwrap(),
            "values"
        );
        assert_eq!(
            std::fs::read_to_string(ws.state_dir().join("marker")).unwrap(),
            "state"
        );
        assert_eq!(
            std::fs::read_to_string(ws.skope_dir().join("snapshots").join("marker")).unwrap(),
            "snapshots"
        );
    }

    #[test]
    fn bootstrap_is_idempotent() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        std::fs::write(ws.notebooks_dir().join("keep"), "v").unwrap();
        // Second run must not blow away existing contents.
        bootstrap(&ws).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.notebooks_dir().join("keep")).unwrap(),
            "v"
        );
    }

    #[test]
    fn lockfile_roundtrip() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        let lock = LockFile {
            pid: 12345,
            sock: ws.state_dir().join("sock"),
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
            sock: ws.state_dir().join("old-sock"),
            session_id: "old".into(),
            started_at: "1970-01-01T00:00:00Z".into(),
        };
        // Use a pid we are confident is dead: very large.
        let stale = LockFile {
            pid: 999_999_999,
            ..stale
        };
        stale.write(&ws).unwrap();

        let sock = acquire(&ws, "2026-05-24-143012-bright-fox").unwrap();
        assert_eq!(sock, ws.state_dir().join("sock"));
        let lock = LockFile::read(&ws).unwrap().unwrap();
        assert_eq!(lock.pid, std::process::id());
    }

    #[test]
    fn acquire_refuses_when_live_daemon_holds_lock() {
        let ws = tmp_workspace();
        bootstrap(&ws).unwrap();
        // Use our own pid: it's definitely alive.
        let live = LockFile {
            pid: std::process::id(),
            sock: ws.state_dir().join("sock"),
            session_id: "x".into(),
            started_at: "now".into(),
        };
        live.write(&ws).unwrap();

        let err = acquire(&ws, "y").unwrap_err();
        assert!(format!("{err:#}").contains("daemon already running"));
    }
}
