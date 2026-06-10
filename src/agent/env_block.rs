//! Workspace `<env>` block injected at the head of the first user
//! message every agent run.
//!
//! Mirrors what opencode does with its `<env>` block: tells the model
//! where it is and what's around so it doesn't waste turns guessing
//! directory names. Skope's twist is showing the top-level workspace
//! contents directly — most ML projects do not have a conventional
//! `data/` directory, and the model should not assume one.
//!
//! Filtering policy: the read block-list (`.git/`, `.skope/`,
//! `.venv/`, `target/`, build/cache dirs) plus an env-only suppression
//! list for files the agent reaches through a dedicated tool —
//! `backlog.md` is the canonical example. Hiding these from the env
//! listing steers the model to the structured tool (`backlog(op="read")`)
//! instead of `read("backlog.md")`. Direct reads still succeed.
//! Dotfiles, gitignored files, and symlinks are otherwise included as-is.

use std::path::Path;

use crate::files::paths::is_blocked_read;

/// Top-level files that have a dedicated tool surface and should not
/// be listed in `<env>`. Direct `read(<name>)` is still permitted —
/// this is purely a steering hint to the model.
const ENV_HIDDEN_FILES: &[&str] = &["backlog.md"];

/// Top-level directories the model reaches through a structured tool
/// rather than via direct globbing. Steering hint only — direct reads
/// still resolve. `.agent/` and `.claude/` hold the workspace skills
/// tree (see `design/07-skills.md`); the `<available_skills>` block
/// is the canonical surface for those.
const ENV_HIDDEN_DIRS: &[&str] = &[".agent", ".claude"];

/// Hard cap on top-level entries listed. Keeps the block bounded on
/// busy workspaces; overflow is summarised as `... (N more)`.
const MAX_ENTRIES: usize = 30;

/// Human-readable name of the OS the daemon runs on.
fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

/// Build the `<env>` XML block for `root`. Reads the top-level
/// directory listing once; never recurses. On any I/O error the
/// block degrades gracefully to root + platform only.
pub fn render_env_block(root: &Path) -> String {
    let mut out = String::with_capacity(512);
    out.push_str("<env>\n");
    out.push_str("  Workspace root: ");
    out.push_str(&root.display().to_string());
    out.push('\n');
    out.push_str("  Platform: ");
    out.push_str(platform_name());
    out.push('\n');
    out.push('\n');
    out.push_str("  Top level:\n");

    let entries = read_top_level(root);
    if entries.is_empty() {
        out.push_str("    (empty)\n");
    } else {
        let shown = entries.len().min(MAX_ENTRIES);
        for entry in &entries[..shown] {
            out.push_str("    ");
            out.push_str(entry);
            out.push('\n');
        }
        if entries.len() > MAX_ENTRIES {
            let extra = entries.len() - MAX_ENTRIES;
            out.push_str("    ... (");
            out.push_str(&extra.to_string());
            out.push_str(" more)\n");
        }
    }

    // Python import roots: the kernel adds `<workspace>/src` to
    // PYTHONPATH automatically when it exists, so the model can
    // `from <pkg>.<module> import …` without sys.path boilerplate.
    // Surface this here so the agent knows what's importable without
    // running a discovery cell.
    if let Some(pkgs) = python_path_entries(root) {
        out.push('\n');
        out.push_str("  Python import roots (auto-added to sys.path):\n");
        out.push_str("    src/\n");
        if !pkgs.is_empty() {
            out.push_str("  Importable packages under src/:\n");
            for pkg in &pkgs {
                out.push_str("    ");
                out.push_str(pkg);
                out.push('\n');
            }
        }
    }

    out.push_str("</env>");
    out
}

/// Return `Some(packages)` when `<root>/src` exists. `packages` is the
/// sorted list of direct subdirectories that look like Python packages
/// (contain `__init__.py`). Empty list is fine — `src/` may hold loose
/// modules. Returns `None` when there is no `src/` at all so the caller
/// can omit the section entirely.
fn python_path_entries(root: &Path) -> Option<Vec<String>> {
    let src = root.join("src");
    if !src.is_dir() {
        return None;
    }
    let mut pkgs: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&src) {
        for entry in rd.flatten() {
            let name = match entry.file_name().to_str() {
                Some(s) => s.to_string(),
                None => continue,
            };
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir {
                continue;
            }
            if src.join(&name).join("__init__.py").is_file() {
                pkgs.push(name);
            }
        }
    }
    pkgs.sort();
    Some(pkgs)
}

/// List `root`'s direct children, sorted, with `/` suffix for dirs.
/// Skips block-listed prefixes (`.git/`, `.skope/`, build dirs, etc.)
/// but keeps everything else — dotfiles and gitignored files alike.
fn read_top_level(root: &Path) -> Vec<String> {
    let read_dir = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };
    let mut entries: Vec<String> = Vec::new();
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let name = match file_name.to_str() {
            Some(s) => s.to_string(),
            None => continue,
        };
        // Block-list keys on a trailing slash for directories; mirror
        // that here. Anything matching becomes invisible at the top
        // level.
        let probe_dir = format!("{name}/");
        if is_blocked_read(&probe_dir) || is_blocked_read(&name) {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        // Suppress files that have a dedicated tool surface (see
        // ENV_HIDDEN_FILES). Steers the agent to the structured tool;
        // does not block direct reads.
        if !is_dir && ENV_HIDDEN_FILES.contains(&name.as_str()) {
            continue;
        }
        if is_dir && ENV_HIDDEN_DIRS.contains(&name.as_str()) {
            continue;
        }
        if is_dir {
            entries.push(format!("{name}/"));
        } else {
            entries.push(name);
        }
    }
    entries.sort();
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_workspace() -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-env-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn lists_top_level_entries() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("README.md"), "got: {out}");
        assert!(out.contains("src/"), "got: {out}");
        assert!(out.contains("tests/"), "got: {out}");
    }

    #[test]
    fn marks_dirs_with_trailing_slash() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("subdir")).unwrap();
        std::fs::write(root.join("file.txt"), "").unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("subdir/"));
        assert!(out.contains("file.txt"));
        // Bare "subdir" without slash should not appear (substring
        // check would false-pass; check the indented form instead).
        assert!(!out.contains("    subdir\n"));
    }

    #[test]
    fn skips_block_listed_dirs() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".skope")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("keep.md"), "").unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("keep.md"));
        assert!(!out.contains(".git/"), "got: {out}");
        assert!(!out.contains(".skope/"), "got: {out}");
        assert!(!out.contains("target/"), "got: {out}");
        assert!(!out.contains("node_modules/"), "got: {out}");
    }

    #[test]
    fn includes_dotfiles_and_gitignored() {
        let root = tmp_workspace();
        // `.gitignore` itself is a dotfile; previously hidden, now
        // visible (user said "show all files").
        std::fs::write(root.join(".gitignore"), "secret.csv\n").unwrap();
        std::fs::write(root.join(".python-version"), "3.12\n").unwrap();
        std::fs::write(root.join("secret.csv"), "x").unwrap();
        let out = render_env_block(&root);
        assert!(out.contains(".gitignore"), "got: {out}");
        assert!(out.contains(".python-version"), "got: {out}");
        assert!(out.contains("secret.csv"), "got: {out}");
    }

    #[test]
    fn hides_agent_and_claude_dirs_from_env_listing() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join(".agent/skills/foo")).unwrap();
        std::fs::create_dir_all(root.join(".claude/skills/bar")).unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("README.md"), "got: {out}");
        assert!(!out.contains(".agent/"), "got: {out}");
        assert!(!out.contains(".claude/"), "got: {out}");
    }

    #[test]
    fn hides_backlog_md_from_env_listing() {
        let root = tmp_workspace();
        std::fs::write(root.join("backlog.md"), "# Backlog\n").unwrap();
        std::fs::write(root.join("README.md"), "").unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("README.md"), "got: {out}");
        assert!(
            !out.contains("backlog.md"),
            "backlog.md should be suppressed from env listing; got: {out}"
        );
    }

    #[test]
    fn caps_at_30_with_more_suffix() {
        let root = tmp_workspace();
        for i in 0..40 {
            std::fs::write(root.join(format!("f{i:02}.txt")), "").unwrap();
        }
        let out = render_env_block(&root);
        assert!(out.contains("f00.txt"));
        assert!(out.contains("... (10 more)"), "got: {out}");
    }

    #[test]
    fn sorts_alphabetically() {
        let root = tmp_workspace();
        std::fs::write(root.join("zebra.txt"), "").unwrap();
        std::fs::write(root.join("apple.txt"), "").unwrap();
        std::fs::write(root.join("mango.txt"), "").unwrap();
        let out = render_env_block(&root);
        let a = out.find("apple.txt").unwrap();
        let m = out.find("mango.txt").unwrap();
        let z = out.find("zebra.txt").unwrap();
        assert!(a < m && m < z, "expected sorted order; got:\n{out}");
    }

    #[test]
    fn header_includes_root_and_platform() {
        let root = tmp_workspace();
        let out = render_env_block(&root);
        assert!(out.contains("Workspace root:"));
        assert!(out.contains(&root.display().to_string()));
        assert!(out.contains(&format!("Platform: {}\n", platform_name())));
    }

    #[test]
    fn empty_workspace_renders_gracefully() {
        let root = tmp_workspace();
        let out = render_env_block(&root);
        assert!(out.contains("(empty)"), "got: {out}");
    }

    #[test]
    fn missing_workspace_does_not_panic() {
        // Bogus path: render_env_block must degrade to header-only.
        let p = PathBuf::from("/nonexistent/skope/path/that/does/not/exist");
        let out = render_env_block(&p);
        assert!(out.contains("(empty)"));
    }

    #[test]
    fn omits_python_import_roots_when_no_src() {
        let root = tmp_workspace();
        std::fs::write(root.join("README.md"), "").unwrap();
        let out = render_env_block(&root);
        assert!(!out.contains("Python import roots"), "got: {out}");
    }

    #[test]
    fn shows_python_import_roots_with_packages() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("src/spaceship")).unwrap();
        std::fs::write(root.join("src/spaceship/__init__.py"), "").unwrap();
        std::fs::create_dir_all(root.join("src/utils")).unwrap();
        std::fs::write(root.join("src/utils/__init__.py"), "").unwrap();
        // A dir under src/ without __init__.py must NOT appear as a
        // package (it's not importable as one).
        std::fs::create_dir_all(root.join("src/notapkg")).unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("Python import roots"), "got: {out}");
        assert!(out.contains("src/"), "got: {out}");
        assert!(out.contains("spaceship"), "got: {out}");
        assert!(out.contains("utils"), "got: {out}");
        // The non-package dir does still show up in top-level via
        // src/, but should not be listed as importable.
        assert!(!out.contains("    notapkg\n"), "got: {out}");
    }

    #[test]
    fn shows_src_root_even_with_no_packages() {
        let root = tmp_workspace();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let out = render_env_block(&root);
        assert!(out.contains("Python import roots"), "got: {out}");
        assert!(out.contains("src/"), "got: {out}");
        assert!(!out.contains("Importable packages"), "got: {out}");
    }
}
