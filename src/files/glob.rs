//! Glob walker using the `ignore` crate.
//!
//! Respects `.gitignore`, hidden files, and the v0 read block-list.
//! Returns workspace-relative paths sorted alphabetically. Capped at
//! `MAX_RESULTS` to keep tool output bounded.

use std::path::Path;

use anyhow::{Context, Result};
use ignore::WalkBuilder;

use crate::files::paths::{is_blocked_read, relative_display};

pub const MAX_RESULTS: usize = 1000;

#[derive(Debug, Clone)]
pub struct GlobResult {
    pub pattern: String,
    pub matches: Vec<String>,
    pub truncated: bool,
}

/// Walk the workspace and return paths whose workspace-relative form
/// matches `pattern`. Pattern grammar follows shell globs:
///   - `*` matches anything except `/`.
///   - `**` matches anything including `/`.
///   - `?` matches a single character except `/`.
///   - Literal characters match themselves.
///
/// Patterns that start with `/` are treated as anchored at the workspace
/// root. Bare patterns are anchored too (we don't search prefixes).
pub fn execute(root: &Path, pattern: &str) -> Result<GlobResult> {
    let canonical_root =
        std::fs::canonicalize(root).with_context(|| format!("canonicalize {}", root.display()))?;
    let matcher = compile_pattern(pattern)?;
    let mut matches = Vec::new();
    let mut truncated = false;
    let walker = WalkBuilder::new(&canonical_root)
        .standard_filters(true)
        .hidden(true)
        .git_ignore(true)
        .git_exclude(true)
        .require_git(false)
        .build();
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if path == canonical_root {
            continue;
        }
        let file_type = entry.file_type();
        let is_dir = file_type.map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            continue;
        }
        let rel = relative_display(&canonical_root, path);
        if is_blocked_read(&rel) {
            continue;
        }
        if !matcher.matches(&rel) {
            continue;
        }
        if matches.len() >= MAX_RESULTS {
            truncated = true;
            break;
        }
        matches.push(rel);
    }
    matches.sort();
    Ok(GlobResult {
        pattern: pattern.to_string(),
        matches,
        truncated,
    })
}

/// Compiled glob: a small regex-backed matcher.
struct GlobMatcher {
    regex: regex::Regex,
}

impl GlobMatcher {
    fn matches(&self, path: &str) -> bool {
        self.regex.is_match(path)
    }
}

fn compile_pattern(pattern: &str) -> Result<GlobMatcher> {
    let trimmed = pattern.strip_prefix('/').unwrap_or(pattern);
    let mut regex = String::from("^");
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    // ** matches anything (including separators). Consume
                    // optional trailing slash so `src/**/*.rs` works as
                    // expected.
                    regex.push_str(".*");
                    i += 2;
                    if i < bytes.len() && bytes[i] == b'/' {
                        i += 1;
                    }
                } else {
                    regex.push_str("[^/]*");
                    i += 1;
                }
            }
            b'?' => {
                regex.push_str("[^/]");
                i += 1;
            }
            c @ (b'.' | b'+' | b'(' | b')' | b'^' | b'$' | b'{' | b'}' | b'|' | b'\\') => {
                regex.push('\\');
                regex.push(c as char);
                i += 1;
            }
            c => {
                regex.push(c as char);
                i += 1;
            }
        }
    }
    regex.push('$');
    let compiled =
        regex::Regex::new(&regex).with_context(|| format!("compile glob pattern `{pattern}`"))?;
    Ok(GlobMatcher { regex: compiled })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_workspace() -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-glob-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn matches_top_level_glob() {
        let root = tmp_workspace();
        std::fs::write(root.join("a.md"), "").unwrap();
        std::fs::write(root.join("b.md"), "").unwrap();
        std::fs::write(root.join("c.txt"), "").unwrap();
        let r = execute(&root, "*.md").unwrap();
        assert_eq!(r.matches, vec!["a.md", "b.md"]);
        assert!(!r.truncated);
    }

    #[test]
    fn double_star_recurses() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("src/inner")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("src/inner/foo.rs"), "").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        let r = execute(&root, "src/**/*.rs").unwrap();
        assert_eq!(r.matches, vec!["src/inner/foo.rs", "src/main.rs"]);
    }

    #[test]
    fn respects_block_list() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "").unwrap();
        std::fs::write(root.join("a.md"), "").unwrap();
        let r = execute(&root, "**/*").unwrap();
        assert!(r.matches.contains(&"a.md".to_string()));
        assert!(!r.matches.iter().any(|m| m.starts_with(".git/")));
    }
}
