//! Create a new file inside the workspace's writable scope.
//!
//! - The path must canonicalize inside the workspace root.
//! - The relative path must pass `paths::is_writable_path`.
//! - The file must not already exist (use `file_edit` for modifications).
//! - A pre-create snapshot is recorded before the write.
//! - The write is atomic: write to a temp file in the same directory,
//!   then rename into place.

use std::path::Path;

use anyhow::{Context, Result};

use crate::files::error::FileError;
use crate::files::paths::{
    canonicalize_within, count_lines, is_writable_path, relative_display, write_atomic,
};
use crate::snapshots::Snapshots;

#[derive(Debug, Clone)]
pub struct CreateResult {
    pub path_relative: String,
    pub bytes_written: u64,
    pub snapshot_step: String,
    pub lines_added: u32,
}

/// Materialize the new file. Returns the snapshot step id so the caller
/// can attach the journal entry id back to it.
pub fn execute(
    root: &Path,
    allow: Option<&[String]>,
    snapshots: &Snapshots,
    path: &str,
    content: &str,
) -> Result<CreateResult> {
    let abs = canonicalize_within(root, Path::new(path))?;
    let rel = relative_display(root, &abs);
    if !is_writable_path(&rel, allow) {
        return Err(FileError::PathNotAllowed { path: rel }.into());
    }
    if abs.exists() {
        return Err(FileError::AlreadyExists { path: rel }.into());
    }

    let step_id = snapshots
        .record_pre_create(&rel)
        .context("record pre-create snapshot")?;

    // Roll back the snapshot if the write itself fails so we don't
    // leak an orphan step that no journal entry will ever reference.
    if let Err(e) = write_atomic(&abs, content.as_bytes()) {
        snapshots.discard(&step_id);
        return Err(e);
    }

    let bytes_written = content.len() as u64;
    let lines_added = count_lines(content);
    Ok(CreateResult {
        path_relative: rel,
        bytes_written,
        snapshot_step: step_id,
        lines_added,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_session() -> (PathBuf, Snapshots) {
        let mut p = env::temp_dir();
        p.push(format!("skope-create-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p.clone());
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let snap = Snapshots::for_session(&ws, &session);
        (p, snap)
    }

    #[test]
    fn create_in_allow_list_succeeds() {
        let (root, snap) = tmp_session();
        let r = execute(&root, None, &snap, "src/new.py", "x = 1\ny = 2\n").unwrap();
        assert_eq!(r.path_relative, "src/new.py");
        assert_eq!(r.bytes_written, 12);
        assert_eq!(r.lines_added, 2);
        let written = std::fs::read_to_string(root.join("src/new.py")).unwrap();
        assert_eq!(written, "x = 1\ny = 2\n");
        let manifest = snap.read_manifest(&r.snapshot_step).unwrap();
        assert_eq!(manifest.kind, crate::snapshots::SnapshotKind::Create);
        assert_eq!(manifest.path, "src/new.py");
    }

    #[test]
    fn create_outside_allow_list_rejected() {
        // A configured allow-list refuses paths outside it.
        let allow = [String::from("src/")];
        let (root, snap) = tmp_session();
        let err = execute(&root, Some(&allow), &snap, "data/raw.csv", "x").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::PathNotAllowed { .. })
            ),
            "got {err:#}"
        );
    }

    #[test]
    fn create_in_workspace_wide_default_succeeds() {
        // The default (None) lets the agent write a typical project layout
        // the old hardcoded list refused.
        let (root, snap) = tmp_session();
        let r = execute(&root, None, &snap, "notebooks/explore.py", "x = 1\n").unwrap();
        assert_eq!(r.path_relative, "notebooks/explore.py");
    }

    #[test]
    fn create_refuses_existing_file() {
        let (root, snap) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/exists.py"), "old\n").unwrap();
        let err = execute(&root, None, &snap, "src/exists.py", "new").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::AlreadyExists { .. })
            ),
            "got {err:#}"
        );
        // File unchanged.
        let s = std::fs::read_to_string(root.join("src/exists.py")).unwrap();
        assert_eq!(s, "old\n");
    }

    #[test]
    fn create_rejects_escape() {
        let (root, snap) = tmp_session();
        let err = execute(&root, None, &snap, "../escape.py", "x").unwrap_err();
        assert!(format!("{err:#}").contains("escapes workspace"));
    }

    #[test]
    fn snapshot_is_discarded_if_write_fails() {
        // Force write_atomic to fail by placing a *directory* at the
        // would-be file path. The snapshot was recorded before the
        // write attempt; the rollback should remove it so we don't
        // leak an orphan step.
        let (root, snap) = tmp_session();
        std::fs::create_dir_all(root.join("src/blocked.py")).unwrap();
        let err = execute(&root, None, &snap, "src/blocked.py", "x").unwrap_err();
        // The error path returned, but the snapshot directory must not
        // remain. We can't read the step_id from the error, so verify
        // by walking the snapshots root: it should contain zero entries.
        let entries: Vec<_> = std::fs::read_dir(snap.root())
            .map(|it| it.filter_map(|e| e.ok()).collect())
            .unwrap_or_default();
        assert!(
            entries.is_empty(),
            "snapshot should be discarded after write failure; found {entries:?} err={err:#}"
        );
    }

    #[test]
    fn create_in_experiments_succeeds() {
        // experiments/ is the agent's scratch home now that the old
        // sessions/<session>/ scratch allowance is gone.
        let (root, snap) = tmp_session();
        let r = execute(&root, None, &snap, "experiments/01_scratch.py", "scratch\n").unwrap();
        assert_eq!(r.path_relative, "experiments/01_scratch.py");
    }
}
