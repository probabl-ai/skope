//! Exact-string replace on a workspace file with read-before-edit
//! enforcement.
//!
//! v0 ships **one replacer only**: `SimpleReplacer`. `old_string` must
//! appear exactly once in the file (verbatim, including whitespace and
//! line endings). Ambiguous matches and not-found errors are surfaced as
//! tool errors so the agent can recover.
//!
//! Read-before-edit: the file must be present in the per-session
//! `ReadCache` AND its on-disk mtime must match the cached mtime within
//! the 1-second tolerance defined by `ReadCache::is_fresh`. Otherwise
//! the agent receives an error and is told to read the file again.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::files::error::FileError;
use crate::files::paths::{
    canonicalize_within, count_lines, is_writable_path, relative_display, write_atomic,
};
use crate::files::read_cache::{ReadCache, ReadRecord};
use crate::snapshots::Snapshots;

#[derive(Debug, Clone)]
pub struct EditResult {
    pub path_relative: String,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub snapshot_step: String,
    pub lines_added: u32,
    pub lines_removed: u32,
}

#[allow(clippy::too_many_arguments)]
pub fn execute(
    root: &Path,
    allow: Option<&[String]>,
    snapshots: &Snapshots,
    cache: &Arc<ReadCache>,
    path: &str,
    old_string: &str,
    new_string: &str,
) -> Result<EditResult> {
    if old_string == new_string {
        return Err(FileError::EmptyEdit.into());
    }
    let abs = canonicalize_within(root, Path::new(path))?;
    let rel = relative_display(root, &abs);
    if !is_writable_path(&rel, allow) {
        return Err(FileError::PathNotAllowed { path: rel }.into());
    }
    if !abs.exists() {
        return Err(FileError::NotFound { path: rel }.into());
    }

    // Read-before-edit: must be in cache and mtime-fresh.
    if !cache.was_read(&abs) {
        return Err(FileError::NotReadFirst { path: rel }.into());
    }
    if !cache.is_fresh(&abs) {
        return Err(FileError::StaleRead { path: rel }.into());
    }

    let original = std::fs::read_to_string(&abs)
        .with_context(|| format!("read {} for edit", abs.display()))?;
    let bytes_before = original.len() as u64;

    // SimpleReplacer: exact-string, must be unique.
    let Some(start) = original.find(old_string) else {
        return Err(FileError::NoMatch { path: rel }.into());
    };
    // Uniqueness: a second occurrence anywhere after the first means the
    // match is ambiguous.
    let next = start + old_string.len();
    if original[next..].contains(old_string) {
        return Err(FileError::Ambiguous {
            detail: format!(
                "old_string is not unique in {rel}; provide more surrounding context to disambiguate"
            ),
        }
        .into());
    }

    let mut new_content =
        String::with_capacity(original.len().saturating_sub(old_string.len()) + new_string.len());
    new_content.push_str(&original[..start]);
    new_content.push_str(new_string);
    new_content.push_str(&original[start + old_string.len()..]);

    let step_id = snapshots
        .record_pre_modify(&rel, original.as_bytes())
        .context("record pre-modify snapshot")?;

    // If the write fails, discard the snapshot we just took so it
    // doesn't sit orphan in `.skope/.../snapshots/`. The caller sees
    // the original write error.
    if let Err(e) = write_atomic(&abs, new_content.as_bytes()) {
        snapshots.discard(&step_id);
        return Err(e);
    }

    // Refresh read-cache so subsequent edits don't trip the staleness
    // check (we just wrote the file ourselves).
    let meta = std::fs::metadata(&abs).context("stat post-edit")?;
    cache.record(
        abs.clone(),
        ReadRecord {
            mtime: meta.modified().context("read mtime")?,
            size: meta.len(),
        },
    );

    Ok(EditResult {
        path_relative: rel,
        bytes_before,
        bytes_after: new_content.len() as u64,
        snapshot_step: step_id,
        lines_added: count_lines(new_string),
        lines_removed: count_lines(old_string),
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

    fn tmp_session() -> (PathBuf, Snapshots, Arc<ReadCache>) {
        let mut p = env::temp_dir();
        p.push(format!("skope-edit-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p.clone());
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let snap = Snapshots::for_session(&ws, &session);
        let cache = Arc::new(ReadCache::new());
        (p, snap, cache)
    }

    /// Helper that records a fresh read entry for `path` so edits can proceed.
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
    fn happy_path_replaces_unique_substring() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/x.py");
        std::fs::write(&p, "x = 1\ny = 2\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let r = execute(&root, None, &snap, &cache, "src/x.py", "y = 2", "y = 99").unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert_eq!(after, "x = 1\ny = 99\n");
        assert_eq!(r.bytes_before, "x = 1\ny = 2\n".len() as u64);
        assert_eq!(r.bytes_after, "x = 1\ny = 99\n".len() as u64);
        assert_eq!(r.lines_added, 1);
        assert_eq!(r.lines_removed, 1);
        let m = snap.read_manifest(&r.snapshot_step).unwrap();
        assert_eq!(m.path, "src/x.py");
        let prev = snap
            .read_payload(&r.snapshot_step, "src/x.py")
            .unwrap()
            .unwrap();
        assert_eq!(prev, b"x = 1\ny = 2\n");
    }

    #[test]
    fn edit_without_read_rejected() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/x.py"), "a\n").unwrap();
        // No record_read call.
        let err = execute(&root, None, &snap, &cache, "src/x.py", "a", "b").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::NotReadFirst { .. })
            ),
            "got {err:#}"
        );
    }

    #[test]
    fn edit_after_external_modification_rejected() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/x.py");
        std::fs::write(&p, "a\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        // Sleep then modify externally so mtime ticks.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&p, "a-changed\n").unwrap();
        let err = execute(&root, None, &snap, &cache, "src/x.py", "a-changed", "b").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::StaleRead { .. })
            ),
            "got {err:#}"
        );
    }

    #[test]
    fn old_string_not_found_errors() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/x.py");
        std::fs::write(&p, "hello\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let err = execute(&root, None, &snap, &cache, "src/x.py", "world", "earth").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::NoMatch { .. })
            ),
            "got {err:#}"
        );
    }

    #[test]
    fn ambiguous_match_errors_with_hint() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/x.py");
        std::fs::write(&p, "a\na\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let err = execute(&root, None, &snap, &cache, "src/x.py", "a", "b").unwrap_err();
        let m = format!("{err:#}");
        assert!(m.contains("not unique"), "got {m}");
        assert!(m.contains("context"), "got {m}");
    }

    #[test]
    fn identical_old_and_new_rejected() {
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/x.py");
        std::fs::write(&p, "a\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let err = execute(&root, None, &snap, &cache, "src/x.py", "a", "a").unwrap_err();
        assert!(
            matches!(err.downcast_ref::<FileError>(), Some(FileError::EmptyEdit)),
            "got {err:#}"
        );
    }

    #[test]
    fn out_of_allow_list_rejected() {
        // With a configured allow-list, writes outside it are refused.
        let allow = [String::from("src/")];
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let p = root.join("data/x.csv");
        std::fs::write(&p, "a\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());
        let err = execute(&root, Some(&allow), &snap, &cache, "data/x.csv", "a", "b").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::PathNotAllowed { .. })
            ),
            "got {err:#}"
        );
    }

    #[test]
    fn missing_file_rejected() {
        let (root, snap, cache) = tmp_session();
        let err = execute(&root, None, &snap, &cache, "src/missing.py", "a", "b").unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<FileError>(),
                Some(FileError::NotFound { .. })
            ),
            "got {err:#}"
        );
    }

    #[test]
    fn after_edit_subsequent_edit_works() {
        // The post-edit read-cache refresh means the agent can chain edits
        // without re-reading.
        let (root, snap, cache) = tmp_session();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let p = root.join("src/x.py");
        std::fs::write(&p, "1\n2\n3\n").unwrap();
        record_read(&cache, &std::fs::canonicalize(&p).unwrap());

        execute(&root, None, &snap, &cache, "src/x.py", "2", "TWO").unwrap();
        execute(&root, None, &snap, &cache, "src/x.py", "TWO", "two").unwrap();
        let after = std::fs::read_to_string(&p).unwrap();
        assert_eq!(after, "1\ntwo\n3\n");
    }
}
