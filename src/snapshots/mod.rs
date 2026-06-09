//! Per-session file snapshots taken before every mode-B write.
//!
//! Layout:
//!
//! ```text
//! .skope/sessions/<session-id>/snapshots/<step_id>/
//!   .manifest.json     <- { path, kind, ts, entry_id? }
//!   <relative_path>    <- pre-state bytes (omitted when kind = "create",
//!                         since there was no pre-state)
//! ```
//!
//! v0 stores full file copies (KISS). Content-addressed dedupe is a
//! future optimization.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::fs::session::{SessionId, WorkspacePaths};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotKind {
    /// File did not exist before this step (no pre-content bytes stored).
    Create,
    /// File existed and was modified; pre-content is stored.
    Modify,
    /// File existed and was deleted; pre-content is stored so revert
    /// can restore it.
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub step_id: String,
    pub path: String,
    pub kind: SnapshotKind,
    pub ts: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
}

/// Handle on the session's snapshot directory.
pub struct Snapshots {
    root: PathBuf,
}

impl Snapshots {
    pub fn for_session(workspace: &WorkspacePaths, session: &SessionId) -> Self {
        Self {
            root: workspace.session_dir(session).join("snapshots"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Record a pre-create snapshot (file did not exist). Returns the
    /// fresh `step_id`. Caller is expected to attach this id to the
    /// journal entry it appends afterwards (via `attach_entry_id`).
    pub fn record_pre_create(&self, rel_path: &str) -> Result<String> {
        let step_id = Ulid::new().to_string();
        let step_dir = self.root.join(&step_id);
        std::fs::create_dir_all(&step_dir)
            .with_context(|| format!("create snapshot dir {}", step_dir.display()))?;
        let manifest = SnapshotManifest {
            step_id: step_id.clone(),
            path: rel_path.to_string(),
            kind: SnapshotKind::Create,
            ts: now_rfc3339()?,
            entry_id: None,
        };
        write_manifest(&step_dir, &manifest)?;
        Ok(step_id)
    }

    /// Record a pre-modify snapshot (copy current content into the step
    /// directory). Returns the fresh `step_id`.
    pub fn record_pre_modify(&self, rel_path: &str, content: &[u8]) -> Result<String> {
        let step_id = Ulid::new().to_string();
        let step_dir = self.root.join(&step_id);
        std::fs::create_dir_all(&step_dir)
            .with_context(|| format!("create snapshot dir {}", step_dir.display()))?;
        write_payload(&step_dir, rel_path, content)?;
        let manifest = SnapshotManifest {
            step_id: step_id.clone(),
            path: rel_path.to_string(),
            kind: SnapshotKind::Modify,
            ts: now_rfc3339()?,
            entry_id: None,
        };
        write_manifest(&step_dir, &manifest)?;
        Ok(step_id)
    }

    /// Record a pre-delete snapshot.
    pub fn record_pre_delete(&self, rel_path: &str, content: &[u8]) -> Result<String> {
        let step_id = Ulid::new().to_string();
        let step_dir = self.root.join(&step_id);
        std::fs::create_dir_all(&step_dir)
            .with_context(|| format!("create snapshot dir {}", step_dir.display()))?;
        write_payload(&step_dir, rel_path, content)?;
        let manifest = SnapshotManifest {
            step_id: step_id.clone(),
            path: rel_path.to_string(),
            kind: SnapshotKind::Delete,
            ts: now_rfc3339()?,
            entry_id: None,
        };
        write_manifest(&step_dir, &manifest)?;
        Ok(step_id)
    }

    /// Update an existing manifest with the entry_id of the journal
    /// entry that records this step. Safe to skip — the manifest stays
    /// readable without it; this is purely cross-referencing.
    pub fn attach_entry_id(&self, step_id: &str, entry_id: &str) -> Result<()> {
        let step_dir = self.root.join(step_id);
        let manifest_path = step_dir.join(".manifest.json");
        let bytes = std::fs::read(&manifest_path)
            .with_context(|| format!("read {}", manifest_path.display()))?;
        let mut manifest: SnapshotManifest = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse {}", manifest_path.display()))?;
        manifest.entry_id = Some(entry_id.to_string());
        write_manifest(&step_dir, &manifest)
    }

    /// Read a manifest by step id. Used by future revert support.
    pub fn read_manifest(&self, step_id: &str) -> Result<SnapshotManifest> {
        let path = self.root.join(step_id).join(".manifest.json");
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
    }

    /// Read the stored pre-state bytes for `step_id`, or `None` if the
    /// kind is `Create` (no pre-state).
    pub fn read_payload(&self, step_id: &str, rel_path: &str) -> Result<Option<Vec<u8>>> {
        let path = self.root.join(step_id).join(rel_path);
        match std::fs::read(&path) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    /// Remove a snapshot directory. Called by file-op sites when the
    /// actual disk write fails *after* the snapshot was recorded, so
    /// the snapshot store doesn't accumulate orphan steps that no
    /// journal entry ever references. Best-effort: failures here are
    /// logged but not returned (the original write error is the one
    /// the caller wants to surface).
    pub fn discard(&self, step_id: &str) {
        let path = self.root.join(step_id);
        if let Err(e) = std::fs::remove_dir_all(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    error = %e,
                    step = %step_id,
                    "failed to discard orphan snapshot"
                );
            }
        }
    }
}

/// Write the manifest atomically (temp + rename), matching the
/// discipline used by every other on-disk writer. `attach_entry_id`
/// rewrites an existing manifest of an otherwise-valid snapshot; a
/// crash mid-write must not corrupt it.
fn write_manifest(step_dir: &Path, manifest: &SnapshotManifest) -> Result<()> {
    let path = step_dir.join(".manifest.json");
    let tmp = step_dir.join(".manifest.json.tmp");
    let pretty = serde_json::to_vec_pretty(manifest).context("serialize manifest")?;
    std::fs::write(&tmp, pretty).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

fn write_payload(step_dir: &Path, rel_path: &str, content: &[u8]) -> Result<()> {
    let target = step_dir.join(rel_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(&target, content).with_context(|| format!("write {}", target.display()))?;
    Ok(())
}

fn now_rfc3339() -> Result<String> {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .context("format ts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use std::env;

    fn tmp_session() -> (WorkspacePaths, SessionId) {
        let mut p = env::temp_dir();
        p.push(format!("skope-snap-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        (ws, session)
    }

    #[test]
    fn pre_create_writes_only_manifest() {
        let (ws, sid) = tmp_session();
        let s = Snapshots::for_session(&ws, &sid);
        let step = s.record_pre_create("src/new.py").unwrap();
        let m = s.read_manifest(&step).unwrap();
        assert_eq!(m.kind, SnapshotKind::Create);
        assert_eq!(m.path, "src/new.py");
        let payload = s.read_payload(&step, "src/new.py").unwrap();
        assert!(payload.is_none());
    }

    #[test]
    fn pre_modify_round_trips_content() {
        let (ws, sid) = tmp_session();
        let s = Snapshots::for_session(&ws, &sid);
        let bytes = b"original content\n";
        let step = s.record_pre_modify("src/x.py", bytes).unwrap();
        let m = s.read_manifest(&step).unwrap();
        assert_eq!(m.kind, SnapshotKind::Modify);
        let payload = s.read_payload(&step, "src/x.py").unwrap().unwrap();
        assert_eq!(payload.as_slice(), bytes.as_slice());
    }

    #[test]
    fn pre_delete_round_trips_content() {
        let (ws, sid) = tmp_session();
        let s = Snapshots::for_session(&ws, &sid);
        let step = s.record_pre_delete("a/b.txt", b"bye").unwrap();
        let m = s.read_manifest(&step).unwrap();
        assert_eq!(m.kind, SnapshotKind::Delete);
        let payload = s.read_payload(&step, "a/b.txt").unwrap().unwrap();
        assert_eq!(&payload, b"bye");
    }

    #[test]
    fn discard_removes_step_directory() {
        let (ws, sid) = tmp_session();
        let s = Snapshots::for_session(&ws, &sid);
        let step = s.record_pre_modify("src/x.py", b"abc").unwrap();
        assert!(s.root().join(&step).exists());
        s.discard(&step);
        assert!(!s.root().join(&step).exists());
    }

    #[test]
    fn discard_is_no_op_on_unknown_step() {
        // Best-effort: a step id that was never created (or was already
        // cleaned up) must not error or panic.
        let (ws, sid) = tmp_session();
        let s = Snapshots::for_session(&ws, &sid);
        s.discard("01NOTREAL");
    }

    #[test]
    fn attach_entry_id_updates_manifest() {
        let (ws, sid) = tmp_session();
        let s = Snapshots::for_session(&ws, &sid);
        let step = s.record_pre_create("a.py").unwrap();
        s.attach_entry_id(&step, "ENTRY01").unwrap();
        let m = s.read_manifest(&step).unwrap();
        assert_eq!(m.entry_id.as_deref(), Some("ENTRY01"));
    }
}
