//! Create a new file inside the workspace's writable allow-list.
//!
//! - The path must canonicalize inside the workspace root.
//! - The relative path must match `paths::is_writable_path`.
//! - The file must not already exist (use `file_edit` for modifications).
//! - A pre-create snapshot is recorded before the write.
//! - The write is atomic: write to a temp file in the same directory,
//!   then rename into place.

use std::path::Path;

use anyhow::{anyhow, Context, Result};

use crate::files::paths::{canonicalize_within, count_lines, is_writable_path, relative_display};
use crate::fs::session::SessionId;
use crate::snapshots::Snapshots;

#[derive(Debug, Clone)]
pub struct CreateResult {
    pub path_relative: String,
    pub bytes_written: u64,
    pub snapshot_step: String,
    pub lines_added: u32,
}

/// Materialize the new file. Returns the snapshot step id so the caller
/// can attach the notebook entry id back to it.
pub fn execute(
    root: &Path,
    session: &SessionId,
    snapshots: &Snapshots,
    path: &str,
    content: &str,
) -> Result<CreateResult> {
    let abs = canonicalize_within(root, Path::new(path))?;
    let rel = relative_display(root, &abs);
    if !is_writable_path(&rel, session) {
        return Err(anyhow!(
            "{rel} is not in the writable allow-list (see design/05 for the list)"
        ));
    }
    if abs.exists() {
        return Err(anyhow!(
            "{rel} already exists; use file_edit to modify existing files"
        ));
    }

    let step_id = snapshots
        .record_pre_create(&rel)
        .context("record pre-create snapshot")?;

    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    write_atomic(&abs, content.as_bytes())?;

    let bytes_written = content.len() as u64;
    let lines_added = count_lines(content);
    Ok(CreateResult {
        path_relative: rel,
        bytes_written,
        snapshot_step: step_id,
        lines_added,
    })
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().context("target has no parent dir")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!(".skope.create.{}.tmp", ulid::Ulid::new()));
    std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, target)
        .with_context(|| format!("rename {} -> {}", tmp.display(), target.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::WorkspacePaths;
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_session() -> (PathBuf, SessionId, Snapshots) {
        let mut p = env::temp_dir();
        p.push(format!("skope-create-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p.clone());
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let snap = Snapshots::for_session(&ws, &session);
        (p, session, snap)
    }

    #[test]
    fn create_in_allow_list_succeeds() {
        let (root, sid, snap) = tmp_session();
        let r = execute(&root, &sid, &snap, "src/new.py", "x = 1\ny = 2\n").unwrap();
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
        let (root, sid, snap) = tmp_session();
        let err = execute(&root, &sid, &snap, "data/raw.csv", "x").unwrap_err();
        assert!(format!("{err:#}").contains("allow-list"), "got {err:#}");
    }

    #[test]
    fn create_refuses_existing_file() {
        let (root, sid, snap) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/exists.py"), "old\n").unwrap();
        let err = execute(&root, &sid, &snap, "src/exists.py", "new").unwrap_err();
        assert!(format!("{err:#}").contains("already exists"), "got {err:#}");
        // File unchanged.
        let s = std::fs::read_to_string(root.join("src/exists.py")).unwrap();
        assert_eq!(s, "old\n");
    }

    #[test]
    fn create_rejects_escape() {
        let (root, sid, snap) = tmp_session();
        let err = execute(&root, &sid, &snap, "../escape.py", "x").unwrap_err();
        assert!(format!("{err:#}").contains("escapes workspace"));
    }

    #[test]
    fn create_in_experiments_succeeds() {
        // experiments/ is the agent's scratch home now that the old
        // notebooks/<session>/ scratch allowance is gone.
        let (root, sid, snap) = tmp_session();
        let r = execute(&root, &sid, &snap, "experiments/01_scratch.py", "scratch\n").unwrap();
        assert_eq!(r.path_relative, "experiments/01_scratch.py");
    }
}
