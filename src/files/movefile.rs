//! Move (rename) a file in the workspace.
//!
//! - Source must canonicalize inside the workspace root.
//! - Destination must canonicalize inside the workspace root.
//! - Destination must satisfy `is_writable_path` (cannot move into a
//!   non-allow-list area).
//! - Source must be readable; we don''t require source to be writable
//!   (moving a config file out of `data/` is fine if the dest is in
//!   the allow-list and the source is permitted to be cleared from
//!   disk — but for KISS, v0 requires source writable too).
//! - Source must have been read in the current session.
//! - Destination must not exist.
//! - Two snapshots: pre-delete (source) + pre-create (dest).
//! - Atomic rename within the same filesystem; copy + delete fallback if
//!   cross-FS (rare in practice for a workspace).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::files::error::FileError;
use crate::files::paths::{canonicalize_within, is_writable_path, relative_display};
use crate::files::read_cache::ReadCache;
use crate::snapshots::Snapshots;

#[derive(Debug, Clone)]
pub struct MoveResult {
    pub from: String,
    pub to: String,
    pub bytes: u64,
    /// Snapshot covering the source's pre-state (pre-delete).
    pub snapshot_step: String,
    /// Snapshot covering the destination's pre-state (pre-create).
    pub dest_snapshot_step: String,
}

pub fn execute(
    root: &Path,
    allow: Option<&[String]>,
    snapshots: &Snapshots,
    cache: &Arc<ReadCache>,
    from: &str,
    to: &str,
) -> Result<MoveResult> {
    let abs_from = canonicalize_within(root, Path::new(from))?;
    let rel_from = relative_display(root, &abs_from);
    let abs_to = canonicalize_within(root, Path::new(to))?;
    let rel_to = relative_display(root, &abs_to);

    if !is_writable_path(&rel_from, allow) {
        return Err(FileError::PathNotAllowed { path: rel_from }.into());
    }
    if !is_writable_path(&rel_to, allow) {
        return Err(FileError::PathNotAllowed { path: rel_to }.into());
    }
    if !abs_from.exists() {
        return Err(FileError::NotFound { path: rel_from }.into());
    }
    let meta =
        std::fs::metadata(&abs_from).with_context(|| format!("stat {}", abs_from.display()))?;
    if !meta.is_file() {
        return Err(FileError::NotRegular { path: rel_from }.into());
    }
    if abs_to.exists() {
        return Err(FileError::AlreadyExists { path: rel_to }.into());
    }
    if !cache.was_read(&abs_from) {
        return Err(FileError::NotReadFirst { path: rel_from }.into());
    }

    let bytes = std::fs::read(&abs_from)
        .with_context(|| format!("read {} for move", abs_from.display()))?;
    let size = bytes.len() as u64;
    let snapshot_step = snapshots
        .record_pre_delete(&rel_from, &bytes)
        .context("record pre-delete snapshot for source")?;
    let dest_snapshot_step = snapshots
        .record_pre_create(&rel_to)
        .context("record pre-create snapshot for destination")?;

    if let Some(parent) = abs_to.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            snapshots.discard(&snapshot_step);
            snapshots.discard(&dest_snapshot_step);
            return Err(e).with_context(|| format!("create {}", parent.display()));
        }
    }
    // Try atomic rename first; fall back to copy+delete on cross-FS.
    if std::fs::rename(&abs_from, &abs_to).is_err() {
        if let Err(e) = std::fs::copy(&abs_from, &abs_to) {
            snapshots.discard(&snapshot_step);
            snapshots.discard(&dest_snapshot_step);
            return Err(e)
                .with_context(|| format!("copy {} -> {}", abs_from.display(), abs_to.display()));
        }
        if let Err(e) = std::fs::remove_file(&abs_from) {
            // Roll back the copy so we don't leave the file at both
            // paths, plus drop both orphan snapshots.
            let _ = std::fs::remove_file(&abs_to);
            snapshots.discard(&snapshot_step);
            snapshots.discard(&dest_snapshot_step);
            return Err(e)
                .with_context(|| format!("remove source after copy {}", abs_from.display()));
        }
    }
    cache.forget(&abs_from);

    Ok(MoveResult {
        from: rel_from,
        to: rel_to,
        bytes: size,
        snapshot_step,
        dest_snapshot_step,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::read_cache::ReadRecord;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_session() -> (PathBuf, Snapshots, Arc<ReadCache>) {
        let mut p = env::temp_dir();
        p.push(format!("skope-mv-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p.clone());
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let snap = Snapshots::for_session(&ws, &session);
        (p, snap, Arc::new(ReadCache::new()))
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
    fn move_within_allow_list_succeeds() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let from = root.join("src/a.py");
        std::fs::write(&from, "data\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&from).unwrap());

        let r = execute(&root, None, &snap, &cache, "src/a.py", "src/b.py").unwrap();
        assert!(!from.exists());
        assert!(root.join("src/b.py").exists());
        assert_eq!(r.bytes, 5);
        // Source snapshot keeps the bytes.
        let prev = snap
            .read_payload(&r.snapshot_step, "src/a.py")
            .unwrap()
            .unwrap();
        assert_eq!(prev, b"data\n");
    }

    #[test]
    fn move_out_of_allow_list_rejected() {
        let allow = [String::from("src/")];
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let from = root.join("src/a.py");
        std::fs::write(&from, "x").unwrap();
        record_read(&cache, &std::fs::canonicalize(&from).unwrap());
        let err = execute(&root, Some(&allow), &snap, &cache, "src/a.py", "data/a.py").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::PathNotAllowed { .. })
        ));
    }

    #[test]
    fn move_in_from_non_allow_list_rejected() {
        let allow = [String::from("src/")];
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let from = root.join("data/a.csv");
        std::fs::write(&from, "x").unwrap();
        record_read(&cache, &std::fs::canonicalize(&from).unwrap());
        let err = execute(
            &root,
            Some(&allow),
            &snap,
            &cache,
            "data/a.csv",
            "src/a.csv",
        )
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::PathNotAllowed { .. })
        ));
    }

    #[test]
    fn move_without_read_rejected() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "x").unwrap();
        let err = execute(&root, None, &snap, &cache, "src/a.py", "src/b.py").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::NotReadFirst { .. })
        ));
    }

    #[test]
    fn move_to_existing_destination_rejected() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let from = root.join("src/a.py");
        std::fs::write(&from, "x").unwrap();
        std::fs::write(root.join("src/b.py"), "y").unwrap();
        record_read(&cache, &std::fs::canonicalize(&from).unwrap());
        let err = execute(&root, None, &snap, &cache, "src/a.py", "src/b.py").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<FileError>(),
            Some(FileError::AlreadyExists { .. })
        ));
    }
}
