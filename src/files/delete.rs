//! Delete a workspace file with a pre-delete snapshot for revert.
//!
//! - Must canonicalize inside the workspace root.
//! - Must satisfy `is_writable_path` (deleting outside the allow-list is
//!   not permitted at any level).
//! - File must exist (deleting non-existent paths is a no-op error to
//!   match the agent's mental model).
//! - Must have been read in the current session (read-before-delete) so
//!   the agent has seen the file it is removing.
//! - Snapshot full pre-state bytes before unlinking.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::files::error::FileError;
use crate::files::paths::{canonicalize_within, count_lines, is_writable_path, relative_display};
use crate::files::read_cache::ReadCache;
use crate::fs::session::SessionId;
use crate::snapshots::Snapshots;

#[derive(Debug, Clone)]
pub struct DeleteResult {
    pub path_relative: String,
    pub bytes_removed: u64,
    pub snapshot_step: String,
    pub lines_removed: u32,
}

pub fn execute(
    root: &Path,
    session: &SessionId,
    snapshots: &Snapshots,
    cache: &Arc<ReadCache>,
    path: &str,
) -> Result<DeleteResult> {
    let abs = canonicalize_within(root, Path::new(path))?;
    let rel = relative_display(root, &abs);
    if !is_writable_path(&rel, session) {
        return Err(FileError::PathNotAllowed { path: rel }.into());
    }
    if !abs.exists() {
        return Err(FileError::NotFound { path: rel }.into());
    }
    let meta = std::fs::metadata(&abs).with_context(|| format!("stat {}", abs.display()))?;
    if !meta.is_file() {
        return Err(FileError::NotRegular { path: rel }.into());
    }
    if !cache.was_read(&abs) {
        return Err(FileError::NotReadFirst { path: rel }.into());
    }

    let bytes =
        std::fs::read(&abs).with_context(|| format!("read {} for snapshot", abs.display()))?;
    let bytes_removed = bytes.len() as u64;
    let lines_removed = match std::str::from_utf8(&bytes) {
        Ok(s) => count_lines(s),
        Err(_) => 0, // binary file: skip line counting
    };
    let step_id = snapshots
        .record_pre_delete(&rel, &bytes)
        .context("record pre-delete snapshot")?;

    // Roll back the snapshot if unlink fails (rare: permissions, lock,
    // FS error). Otherwise the snapshot store accumulates orphans.
    if let Err(e) = std::fs::remove_file(&abs) {
        snapshots.discard(&step_id);
        return Err(e).with_context(|| format!("remove {}", abs.display()));
    }
    cache.forget(&abs);

    Ok(DeleteResult {
        path_relative: rel,
        bytes_removed,
        snapshot_step: step_id,
        lines_removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::read_cache::ReadRecord;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::WorkspacePaths;
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_session() -> (PathBuf, SessionId, Snapshots, Arc<ReadCache>) {
        let mut p = env::temp_dir();
        p.push(format!("skope-del-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p.clone());
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let snap = Snapshots::for_session(&ws, &session);
        (p, session, snap, Arc::new(ReadCache::new()))
    }

    fn record_read(cache: &Arc<ReadCache>, abs: &Path) {
        let meta = std::fs::metadata(abs).unwrap();
        cache.record(
            abs.to_path_buf(),
            ReadRecord {
                mtime: meta.modified().unwrap(),
                size: meta.len(),
            },
        );
    }

    #[test]
    fn delete_removes_file_and_records_snapshot() {
        let (root, sid, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/zap.py");
        std::fs::write(&p, "doomed\nbye\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let r = execute(&root, &sid, &snap, &cache, "src/zap.py").unwrap();
        assert!(!p.exists());
        assert_eq!(r.bytes_removed, "doomed\nbye\n".len() as u64);
        assert_eq!(r.lines_removed, 2);
        let payload = snap
            .read_payload(&r.snapshot_step, "src/zap.py")
            .unwrap()
            .unwrap();
        assert_eq!(payload, b"doomed\nbye\n");
    }

    #[test]
    fn delete_without_read_rejected() {
        let (root, sid, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/zap.py"), "x\n").unwrap();
        let err = execute(&root, &sid, &snap, &cache, "src/zap.py").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::NotReadFirst { .. })
        ));
    }

    #[test]
    fn delete_outside_allow_list_rejected() {
        let (root, sid, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let p = root.join("data/x.csv");
        std::fs::write(&p, "x").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let err = execute(&root, &sid, &snap, &cache, "data/x.csv").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::PathNotAllowed { .. })
        ));
    }

    #[test]
    fn delete_missing_file_errors() {
        let (root, sid, snap, cache) = tmp_session();
        let err = execute(&root, &sid, &snap, &cache, "src/missing.py").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::NotFound { .. })
        ));
    }
}
