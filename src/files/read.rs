//! Read a file (or a line range) from the workspace.
//!
//! 64 KB cap by default; callers pass `range = { start, end }` (1-indexed,
//! inclusive) to read a slice. Files larger than the cap are truncated
//! with `truncated = true` set on the result so the agent can ask for a
//! range.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

use crate::files::error::FileError;
use crate::files::paths::{canonicalize_within, is_blocked_read, relative_display};
use crate::files::read_cache::{ReadCache, ReadRecord};

pub const DEFAULT_BYTE_CAP: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadRange {
    /// 1-indexed inclusive line start.
    pub start: usize,
    /// 1-indexed inclusive line end. End exclusive interpretation is
    /// inconsistent across tools; we keep it inclusive for KISS.
    pub end: usize,
}

#[derive(Debug, Clone)]
pub struct ReadResult {
    pub path_relative: String,
    pub content: String,
    pub total_lines: usize,
    pub returned_lines: usize,
    pub truncated: bool,
}

/// Execute a read. `root` is the workspace root; `path` is whatever the
/// agent passed (absolute or workspace-relative). On success, the canonical
/// absolute path and recorded mtime are written to `cache`.
pub fn execute(
    root: &Path,
    cache: &Arc<ReadCache>,
    path: &str,
    range: Option<ReadRange>,
) -> Result<ReadResult> {
    let abs = canonicalize_within(root, Path::new(path))?;
    let rel = relative_display(root, &abs);
    if is_blocked_read(&rel) {
        return Err(FileError::PathBlocked { path: rel }.into());
    }
    let meta = std::fs::metadata(&abs).with_context(|| format!("stat {}", abs.display()))?;
    if !meta.is_file() {
        return Err(FileError::NotRegular { path: rel }.into());
    }
    let mtime = meta.modified().context("read mtime")?;
    let size = meta.len();

    let file = std::fs::File::open(&abs).with_context(|| format!("open {}", abs.display()))?;
    let mut reader = BufReader::new(file);

    // Read up to (cap + 1) bytes to detect truncation.
    let cap = DEFAULT_BYTE_CAP;
    // For a ranged read we only ever return lines [start, end); never buffer
    // beyond `end`, so a range over a multi-GB file stays bounded.
    let line_limit = range.as_ref().map(|r| r.end);
    let mut byte_count = 0usize;
    let mut lines = Vec::<String>::new();
    let mut total_lines = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .with_context(|| format!("read {}", abs.display()))?;
        if n == 0 {
            break;
        }
        total_lines += 1;
        // Strip trailing newline for storage; we'll rejoin with `\n`.
        let stripped = strip_trailing_newline(&line);
        byte_count += stripped.len();
        match line_limit {
            Some(limit) => {
                // Ranged read: keep only lines up to `end`; keep counting
                // `total_lines` so metadata stays accurate, but stop buffering.
                if total_lines <= limit {
                    lines.push(stripped.to_string());
                }
            }
            None => {
                if byte_count > cap {
                    // Cap hit on a no-range read. Keep what we have, mark
                    // truncated. Continue counting total_lines for accurate
                    // metadata, but stop reading once we exceed cap * 4 to
                    // avoid huge memory on giant files.
                    if byte_count > cap * 4 {
                        break;
                    }
                    continue;
                }
                lines.push(stripped.to_string());
            }
        }
    }

    let (selected, truncated) = match range {
        Some(r) => {
            if r.start == 0 || r.end == 0 || r.start > r.end {
                return Err(anyhow!(
                    "invalid range: start={} end={} (both must be 1-indexed and start <= end)",
                    r.start,
                    r.end
                ));
            }
            let start = r.start - 1;
            let end = r.end.min(total_lines);
            if start >= total_lines {
                (Vec::new(), false)
            } else {
                (lines[start..end].to_vec(), false)
            }
        }
        None => {
            let truncated = byte_count > cap;
            // If truncated, keep only the prefix that fits under cap.
            if truncated {
                let mut prefix = Vec::new();
                let mut acc = 0usize;
                for l in &lines {
                    let len = l.len();
                    if acc + len > cap {
                        break;
                    }
                    acc += len;
                    prefix.push(l.clone());
                }
                (prefix, true)
            } else {
                (lines.clone(), false)
            }
        }
    };

    let returned_lines = selected.len();
    let content = selected.join("\n");

    cache.record(abs.clone(), ReadRecord { mtime, size });

    Ok(ReadResult {
        path_relative: rel,
        content,
        total_lines,
        returned_lines,
        truncated,
    })
}

fn strip_trailing_newline(s: &str) -> &str {
    if let Some(stripped) = s.strip_suffix("\r\n") {
        stripped
    } else if let Some(stripped) = s.strip_suffix('\n') {
        stripped
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use ulid::Ulid;

    fn tmp_workspace() -> std::path::PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-read-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn reads_small_file_fully() {
        let root = tmp_workspace();
        let f = root.join("hello.txt");
        std::fs::write(&f, "a\nb\nc\n").unwrap();
        let cache = Arc::new(ReadCache::new());
        let r = execute(&root, &cache, "hello.txt", None).unwrap();
        assert_eq!(r.path_relative, "hello.txt");
        assert_eq!(r.content, "a\nb\nc");
        assert_eq!(r.total_lines, 3);
        assert_eq!(r.returned_lines, 3);
        assert!(!r.truncated);
        assert!(cache.was_read(&std::fs::canonicalize(&f).unwrap()));
    }

    #[test]
    fn read_with_range_slices_lines() {
        let root = tmp_workspace();
        let f = root.join("lines.txt");
        std::fs::write(&f, "1\n2\n3\n4\n5\n").unwrap();
        let cache = Arc::new(ReadCache::new());
        let r = execute(
            &root,
            &cache,
            "lines.txt",
            Some(ReadRange { start: 2, end: 4 }),
        )
        .unwrap();
        assert_eq!(r.content, "2\n3\n4");
        assert_eq!(r.returned_lines, 3);
        assert_eq!(r.total_lines, 5);
    }

    #[test]
    fn ranged_read_over_large_file_is_bounded() {
        // A file far larger than the byte cap. A ranged read must return
        // only the requested lines and still report accurate total_lines,
        // without buffering the whole file.
        let root = tmp_workspace();
        let f = root.join("big.txt");
        let mut content = String::new();
        let n = (DEFAULT_BYTE_CAP / 4) + 1000; // well over the cap in lines
        for i in 1..=n {
            content.push_str(&format!("line {i}\n"));
        }
        std::fs::write(&f, &content).unwrap();
        let cache = Arc::new(ReadCache::new());
        let r = execute(
            &root,
            &cache,
            "big.txt",
            Some(ReadRange { start: 1, end: 3 }),
        )
        .unwrap();
        assert_eq!(r.content, "line 1\nline 2\nline 3");
        assert_eq!(r.returned_lines, 3);
        assert_eq!(r.total_lines, n);
    }

    #[test]
    fn out_of_workspace_is_rejected() {
        let root = tmp_workspace();
        let cache = Arc::new(ReadCache::new());
        let err = execute(&root, &cache, "../etc/passwd", None).unwrap_err();
        assert!(format!("{err:#}").contains("escapes workspace root"));
    }

    #[test]
    fn block_listed_paths_rejected() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), b"ref").unwrap();
        let cache = Arc::new(ReadCache::new());
        let err = execute(&root, &cache, ".git/HEAD", None).unwrap_err();
        assert!(format!("{err:#}").contains("block-list"));
    }

    #[test]
    fn truncation_flag_set_when_over_cap() {
        let root = tmp_workspace();
        let f = root.join("big.txt");
        let line = "x".repeat(200);
        let mut content = String::new();
        for _ in 0..1000 {
            content.push_str(&line);
            content.push('\n');
        }
        std::fs::write(&f, &content).unwrap();
        let cache = Arc::new(ReadCache::new());
        let r = execute(&root, &cache, "big.txt", None).unwrap();
        assert!(r.truncated, "expected truncation");
        assert!(r.returned_lines < r.total_lines);
    }
}
