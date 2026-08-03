//! Path safety: canonicalize within the workspace root, allow-list checks.
//!
//! `canonicalize_within` is the only function tool code should use to
//! materialize an external path. It refuses any path that, after symlink
//! resolution, falls outside the workspace root.
//!
//! Read paths have no allow-list (workspace-wide), but a small block-list
//! hides VCS / build / dependency dirs and hidden dotfiles.
//!
//! Write paths must additionally pass `is_writable_path`, the writable
//! policy documented in `design/05-autonomy-levels.md`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Canonicalize `candidate` (absolute or workspace-relative) and require
/// that it stays inside `root`. Returns the canonical absolute path.
///
/// macOS gotcha: `/tmp` is a symlink to `/private/tmp`; we canonicalize
/// `root` too so the comparison works inside the system temp dir.
pub fn canonicalize_within(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let abs = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    // Walk up to find the deepest existing ancestor, canonicalize that,
    // then re-attach the missing tail. This lets us safely resolve paths
    // that don't exist yet (file_create) while still rejecting symlink
    // escapes via the existing ancestor.
    let (existing, tail) = split_existing(&abs);
    let canonical_existing = std::fs::canonicalize(&existing)
        .with_context(|| format!("canonicalize {}", existing.display()))?;
    let canonical_root =
        std::fs::canonicalize(root).with_context(|| format!("canonicalize {}", root.display()))?;
    let result = if tail.as_os_str().is_empty() {
        canonical_existing
    } else {
        canonical_existing.join(tail)
    };
    if !result.starts_with(&canonical_root) {
        return Err(crate::files::error::FileError::PathNotAllowed {
            path: format!("{} (escapes workspace root)", result.display()),
        }
        .into());
    }
    Ok(result)
}

/// Split a path into (deepest-existing-ancestor, remaining-tail).
fn split_existing(path: &Path) -> (PathBuf, PathBuf) {
    let mut current = path.to_path_buf();
    let mut tail = PathBuf::new();
    loop {
        if current.exists() {
            return (current, tail);
        }
        match current.file_name() {
            Some(name) => {
                let mut new_tail = PathBuf::from(name);
                if !tail.as_os_str().is_empty() {
                    new_tail.push(&tail);
                }
                tail = new_tail;
            }
            None => return (current, tail),
        }
        if !current.pop() {
            return (current, tail);
        }
    }
}

/// Make a workspace-relative display path (forward-slash separated).
pub fn relative_display(root: &Path, abs: &Path) -> String {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    abs.strip_prefix(&canonical_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| abs.to_string_lossy().into_owned())
}

/// Atomically write `bytes` to `target` via a sibling temp file + rename.
///
/// Creates the parent directory if needed. On any failure after the temp
/// file is created (write or rename), the temp file is removed so a failed
/// write never leaves an orphan `.skope.*.tmp` visible to glob/grep.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().context("target has no parent dir")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!(".skope.{}.tmp", ulid::Ulid::new()));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename {} -> {}", tmp.display(), target.display()));
    }
    Ok(())
}

/// Count newline-terminated lines in `s`. A trailing line without a
/// newline still counts as one line. Empty string is zero lines.
pub fn count_lines(s: &str) -> u32 {
    if s.is_empty() {
        return 0;
    }
    let nl = s.bytes().filter(|b| *b == b'\n').count() as u32;
    if s.ends_with('\n') {
        nl
    } else {
        nl + 1
    }
}

/// Coarse block-list for the read family. Returns true if reading this
/// (workspace-relative) path is forbidden regardless of autonomy level.
///
/// `.skope/` is included: it's skope's own internal state (the
/// journal, snapshots, lock/sock). The agent gets at
/// journal content via the normal context-builder, not by reading
/// the JSONL as a file — a future render tool will surface it
/// properly. Letting the agent grep its own log invites tail-chasing.
pub fn is_blocked_read(rel: &str) -> bool {
    const BLOCKED_PREFIXES: &[&str] = &[
        ".git/",
        ".skope/",
        ".venv/",
        ".tox/",
        "target/",
        "node_modules/",
        "__pycache__/",
        ".pytest_cache/",
        ".mypy_cache/",
        ".ruff_cache/",
        "dist/",
        "build/",
    ];
    BLOCKED_PREFIXES.iter().any(|p| rel.starts_with(p))
}

/// Whether the agent may write to this workspace-relative path.
///
/// `allow == None` is the default: the whole workspace is writable except
/// the block-list dirs ([`is_blocked_read`] — `.skope/`, `.git/`,
/// `target/`, …), so skope can't clobber its own state, VCS, or build
/// output. `allow == Some(list)` clamps writes further: the path must
/// also match an entry, each a literal file or a `dir/` prefix.
///
/// Out-of-workspace paths are already refused by [`canonicalize_within`]
/// before this is reached.
pub fn is_writable_path(rel: &str, allow: Option<&[String]>) -> bool {
    if is_blocked_read(rel) {
        return false;
    }
    match allow {
        None => true,
        Some(list) => list.iter().any(|p| rel == p || rel.starts_with(p.as_str())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use ulid::Ulid;

    fn tmpdir() -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-paths-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn canonicalize_accepts_in_root_file() {
        let root = tmpdir();
        let f = root.join("a.txt");
        std::fs::write(&f, b"hi").unwrap();
        let got = canonicalize_within(&root, Path::new("a.txt")).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        assert_eq!(got, canonical_root.join("a.txt"));
    }

    #[test]
    fn canonicalize_rejects_dotdot() {
        let root = tmpdir();
        std::fs::create_dir_all(root.join("inner")).unwrap();
        let err = canonicalize_within(&root, Path::new("../escape")).unwrap_err();
        assert!(
            format!("{err:#}").contains("escapes workspace root"),
            "got {err:#}"
        );
    }

    #[test]
    fn canonicalize_handles_missing_tail() {
        let root = tmpdir();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let got = canonicalize_within(&root, Path::new("a/b/c/d.txt")).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        assert_eq!(got, canonical_root.join("a/b/c/d.txt"));
    }

    #[test]
    fn count_lines_handles_edge_cases() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("a\nb\n"), 2);
        assert_eq!(count_lines("\n"), 1);
        assert_eq!(count_lines("\n\n"), 2);
    }

    #[test]
    fn is_blocked_read_matches_prefixes() {
        assert!(is_blocked_read(".git/HEAD"));
        assert!(is_blocked_read(".skope/daemon/lock"));
        assert!(is_blocked_read(
            ".skope/sessions/2026-05-24-143012-bright-fox/session.jsonl"
        ));
        assert!(is_blocked_read("node_modules/x/index.js"));
        assert!(is_blocked_read("target/debug/foo"));
        assert!(!is_blocked_read("src/main.rs"));
        assert!(!is_blocked_read("README.md"));
    }

    #[test]
    fn writable_workspace_wide_by_default() {
        // `None` = the whole workspace is writable, including layouts the
        // old hardcoded list refused (notebooks/, data/, top-level files).
        assert!(is_writable_path("src/main.rs", None));
        assert!(is_writable_path("notebooks/explore.ipynb", None));
        assert!(is_writable_path("data/raw.csv", None));
        assert!(is_writable_path("report.md", None));
        assert!(is_writable_path(".gitignore", None));
        // …but never skope's own state, VCS, or build output.
        assert!(!is_writable_path(".skope/sessions/x/session.jsonl", None));
        assert!(!is_writable_path(".git/HEAD", None));
        assert!(!is_writable_path("target/debug/foo", None));
    }

    #[test]
    fn writable_allow_list_clamps() {
        let allow = vec!["src/".to_string(), "pyproject.toml".to_string()];
        let allow = Some(allow.as_slice());
        assert!(is_writable_path("src/main.rs", allow));
        assert!(is_writable_path("pyproject.toml", allow));
        assert!(!is_writable_path("notebooks/explore.ipynb", allow));
        assert!(!is_writable_path("report.md", allow));
        // The block-list still wins even if an entry would match.
        assert!(!is_writable_path(".git/HEAD", Some(&[".git/".to_string()])));
    }
}
