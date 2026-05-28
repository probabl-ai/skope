//! Regex search across the workspace.
//!
//! Visibility policy mirrors `glob`: only the v0 read block-list at
//! `crate::files::paths::is_blocked_read` filters paths. Dotfiles and
//! gitignored files are searched. Keeping glob and grep in sync means
//! "if I can list it, I can search it." Line matches are capped at
//! `MAX_MATCHES` and per-line at `MAX_LINE_CHARS`.

use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use regex::Regex;

use crate::files::error::FileError;
use crate::files::paths::{canonicalize_within, is_blocked_read, relative_display};

pub const MAX_MATCHES: usize = 200;
pub const MAX_LINE_CHARS: usize = 200;

#[derive(Debug, Clone)]
pub struct GrepMatch {
    pub path: String,
    pub line_number: usize,
    pub line: String,
}

#[derive(Debug, Clone)]
pub struct GrepResult {
    pub pattern: String,
    pub matches: Vec<GrepMatch>,
    pub truncated: bool,
}

/// Run `pattern` (a Rust regex) across the workspace. If `path` is given,
/// scope to that subtree (file or directory).
pub fn execute(root: &Path, pattern: &str, path: Option<&str>) -> Result<GrepResult> {
    let re = Regex::new(pattern).with_context(|| format!("compile regex `{pattern}`"))?;
    let canonical_root =
        std::fs::canonicalize(root).with_context(|| format!("canonicalize {}", root.display()))?;
    let scope_root = match path {
        Some(p) => canonicalize_within(&canonical_root, Path::new(p))?,
        None => canonical_root.clone(),
    };
    if !scope_root.exists() {
        return Err(FileError::NotFound {
            path: scope_root.display().to_string(),
        }
        .into());
    }

    // Walker visibility: every ignore-crate filter OFF; we rely on
    // is_blocked_read below. Keeps grep and glob in lockstep so the
    // model never sees a file via one tool that the other can't
    // touch.
    let walker = WalkBuilder::new(&scope_root)
        .standard_filters(false)
        .hidden(false)
        .git_ignore(false)
        .git_exclude(false)
        .git_global(false)
        .require_git(false)
        .build();

    let mut matches = Vec::new();
    let mut truncated = false;
    'outer: for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let file_path = entry.path();
        let file_type = entry.file_type();
        let is_file = file_type.map(|t| t.is_file()).unwrap_or(false);
        if !is_file {
            continue;
        }
        let rel = relative_display(&canonical_root, file_path);
        if is_blocked_read(&rel) {
            continue;
        }
        let file = match std::fs::File::open(file_path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let reader = BufReader::new(file);
        for (idx, line) in reader.lines().enumerate() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break, // binary or non-UTF8 line; skip rest of file
            };
            if !re.is_match(&line) {
                continue;
            }
            let trimmed = truncate_line(&line);
            matches.push(GrepMatch {
                path: rel.clone(),
                line_number: idx + 1,
                line: trimmed,
            });
            if matches.len() >= MAX_MATCHES {
                truncated = true;
                break 'outer;
            }
        }
    }

    Ok(GrepResult {
        pattern: pattern.to_string(),
        matches,
        truncated,
    })
}

fn truncate_line(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let mut out: String = line.chars().take(MAX_LINE_CHARS).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_workspace() -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-grep-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn finds_simple_pattern() {
        let root = tmp_workspace();
        std::fs::write(root.join("a.rs"), "fn main() {}\nfn other() {}\n").unwrap();
        std::fs::write(root.join("b.rs"), "// nothing here\n").unwrap();
        let r = execute(&root, "fn main", None).unwrap();
        assert_eq!(r.matches.len(), 1);
        assert_eq!(r.matches[0].path, "a.rs");
        assert_eq!(r.matches[0].line_number, 1);
    }

    #[test]
    fn scopes_to_subdir() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "TODO: x\n").unwrap();
        std::fs::write(root.join("b.rs"), "TODO: y\n").unwrap();
        let r = execute(&root, "TODO", Some("src")).unwrap();
        assert_eq!(r.matches.len(), 1);
        assert_eq!(r.matches[0].path, "src/a.rs");
    }

    #[test]
    fn truncates_long_lines() {
        let root = tmp_workspace();
        let long = "a".repeat(MAX_LINE_CHARS + 100);
        std::fs::write(root.join("x.txt"), format!("{long}\n")).unwrap();
        let r = execute(&root, "aaa", None).unwrap();
        assert_eq!(r.matches.len(), 1);
        let chars = r.matches[0].line.chars().count();
        assert!(chars <= MAX_LINE_CHARS + 1, "got {chars} chars");
        assert!(r.matches[0].line.ends_with('…'));
    }

    #[test]
    fn invalid_regex_returns_error() {
        let root = tmp_workspace();
        let err = execute(&root, "(unclosed", None).unwrap_err();
        assert!(format!("{err:#}").contains("compile regex"));
    }

    #[test]
    fn out_of_workspace_rejected() {
        let root = tmp_workspace();
        let err = execute(&root, ".", Some("../escape")).unwrap_err();
        assert!(format!("{err:#}").contains("escapes workspace"));
    }

    #[test]
    fn searches_inside_gitignored_files() {
        // Mirrors glob: gitignored files are searchable.
        let root = tmp_workspace();
        std::fs::write(root.join(".gitignore"), "secret.txt\n").unwrap();
        std::fs::write(root.join("secret.txt"), "passwd=hunter2\n").unwrap();
        let r = execute(&root, "hunter2", None).unwrap();
        assert_eq!(r.matches.len(), 1);
        assert_eq!(r.matches[0].path, "secret.txt");
    }

    #[test]
    fn searches_inside_dotfiles() {
        let root = tmp_workspace();
        std::fs::write(root.join(".env.example"), "NEEDLE=value\n").unwrap();
        let r = execute(&root, "NEEDLE", None).unwrap();
        assert_eq!(r.matches.len(), 1);
        assert_eq!(r.matches[0].path, ".env.example");
    }

    #[test]
    fn block_list_still_filters_internal_dirs() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "NEEDLE_GIT=1\n").unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("target/log"), "NEEDLE_TARGET=1\n").unwrap();
        std::fs::write(root.join("keep.txt"), "NEEDLE_KEEP=1\n").unwrap();
        let r = execute(&root, "NEEDLE_", None).unwrap();
        assert_eq!(r.matches.len(), 1);
        assert_eq!(r.matches[0].path, "keep.txt");
    }
}
