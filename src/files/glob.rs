//! Glob walker using the `ignore` crate for traversal and `globset`
//! for pattern matching.
//!
//! Respects `.gitignore`, hidden files, and the v0 read block-list.
//! Returns workspace-relative paths sorted alphabetically. Capped at
//! `MAX_RESULTS` to keep tool output bounded.

use std::path::Path;

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobMatcher};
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
/// matches `pattern`. Pattern grammar is the shell-style globset syntax:
///
/// - `*`         matches anything except `/`
/// - `**`        matches anything including `/`
/// - `?`         matches a single character except `/`
/// - `[abc]`     character class; `[a-z]` range; `[!abc]` negation
/// - `{a,b,c}`   alternates (brace expansion)
/// - `\`         escape the next metacharacter
///
/// A leading `/` is stripped (patterns are always workspace-anchored).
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
        if !matcher.is_match(&rel) {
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

/// Compile a workspace-relative shell-style glob into a `globset`
/// matcher. `literal_separator(true)` is the important flag — it makes
/// `*` *not* cross `/`, so `src/*.rs` matches `src/main.rs` but not
/// `src/inner/foo.rs`. `**` still spans separators.
fn compile_pattern(pattern: &str) -> Result<GlobMatcher> {
    let trimmed = pattern.strip_prefix('/').unwrap_or(pattern);
    let glob = GlobBuilder::new(trimmed)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .with_context(|| format!("compile glob pattern `{pattern}`"))?;
    Ok(glob.compile_matcher())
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

    #[test]
    fn brace_expansion_matches_alternatives() {
        // The bug that motivated the move to globset: the hand-rolled
        // matcher treated `{md,toml}` as literal braces and returned 0.
        let root = tmp_workspace();
        std::fs::write(root.join("a.md"), "").unwrap();
        std::fs::write(root.join("b.toml"), "").unwrap();
        std::fs::write(root.join("c.txt"), "").unwrap();
        let r = execute(&root, "**/*.{md,toml}").unwrap();
        assert_eq!(r.matches, vec!["a.md", "b.toml"]);
    }

    #[test]
    fn char_class_matches_set() {
        let root = tmp_workspace();
        std::fs::write(root.join("a.md"), "").unwrap();
        std::fs::write(root.join("a.jd"), "").unwrap();
        std::fs::write(root.join("a.txt"), "").unwrap();
        let r = execute(&root, "**/*.[mj]d").unwrap();
        assert_eq!(r.matches, vec!["a.jd", "a.md"]);
    }

    #[test]
    fn single_star_does_not_cross_slash() {
        // `literal_separator(true)`: `src/*.rs` matches files directly
        // under `src/` but not under nested subdirectories. The double
        // star still spans separators.
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("src/inner")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("src/inner/foo.rs"), "").unwrap();
        let r = execute(&root, "src/*.rs").unwrap();
        assert_eq!(r.matches, vec!["src/main.rs"]);
    }

    #[test]
    fn leading_slash_is_stripped() {
        let root = tmp_workspace();
        std::fs::write(root.join("a.md"), "").unwrap();
        let r1 = execute(&root, "*.md").unwrap();
        let r2 = execute(&root, "/*.md").unwrap();
        assert_eq!(r1.matches, r2.matches);
    }
}
