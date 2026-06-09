//! Skill discovery.
//!
//! Walks built-in → workspace → user; same `name` → most specific source
//! wins. Each source layer is independent so a malformed skill in one
//! layer cannot mask a working skill in another.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use include_dir::Dir;

use crate::fs::session::WorkspacePaths;
use crate::skills::parse::parse;
use crate::skills::types::{Skill, SkillSource, SkillWarning};

/// Built-in skills embedded in the binary at compile time.
pub static BUILTIN: Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/src/skills/builtin");

/// Discover all skills available to the current session.
///
/// `workspace_skills` is the resolved workspace skills directory (see
/// `WorkspacePaths::skills_dir`); pass `None` when the workspace has no
/// `.agent/skills` or `.claude/skills`. `user_skills` is typically
/// `~/.config/skope/skills`; pass `None` to skip the layer (e.g. in
/// tests). `include_builtins` toggles whether the embedded `BUILTIN`
/// set is merged in — set `false` to expose only workspace + user
/// skills (see `SkillsSettings::enable_builtins`).
///
/// Returns the merged list (later layers override earlier ones by
/// `name`) plus all collected warnings.
pub fn discover(
    workspace_skills: Option<&Path>,
    user_skills: Option<&Path>,
    include_builtins: bool,
) -> (Vec<Skill>, Vec<SkillWarning>) {
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    let mut warnings = Vec::new();

    if include_builtins {
        for skill in discover_builtin(&BUILTIN, &mut warnings) {
            by_name.insert(skill.name.clone(), skill);
        }
    }
    if let Some(dir) = workspace_skills {
        for skill in discover_dir(dir, SkillSource::Workspace, &mut warnings) {
            by_name.insert(skill.name.clone(), skill);
        }
    }
    if let Some(dir) = user_skills {
        for skill in discover_dir(dir, SkillSource::User, &mut warnings) {
            by_name.insert(skill.name.clone(), skill);
        }
    }

    let mut out: Vec<Skill> = by_name.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    (out, warnings)
}

/// Resolve workspace + user skill directories for a session and run
/// `discover`. Convenience wrapper so the agent run and the `skill` tool
/// share one entry point. `include_builtins` is threaded directly to
/// `discover`; callers typically pass
/// `state.config().skills.enable_builtins()`.
pub fn discover_for_session(
    workspace: &WorkspacePaths,
    include_builtins: bool,
) -> (Vec<Skill>, Vec<SkillWarning>) {
    let ws_dir = workspace.skills_dir();
    let user_dir = user_skills_dir();
    discover(ws_dir.as_deref(), user_dir.as_deref(), include_builtins)
}

/// `~/.config/skope/skills` if `HOME` is set, else `None`.
fn user_skills_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let p = PathBuf::from(home).join(".config/skope/skills");
    Some(p)
}

fn discover_builtin(root: &Dir<'_>, warnings: &mut Vec<SkillWarning>) -> Vec<Skill> {
    let mut out = Vec::new();
    for sub in root.dirs() {
        let dir_rel = sub.path().to_string_lossy().to_string();
        let Some(skill_file) = sub.get_file(sub.path().join("SKILL.md")) else {
            warnings.push(SkillWarning::new(
                format!("dir:{dir_rel}"),
                "no SKILL.md; skipped",
            ));
            continue;
        };
        let Some(src) = skill_file.contents_utf8() else {
            warnings.push(SkillWarning::new(
                format!("dir:{dir_rel}"),
                "SKILL.md is not valid UTF-8; skipped",
            ));
            continue;
        };
        let parsed = parse(src, &dir_rel);
        warnings.extend(parsed.warnings);
        if parsed.frontmatter.name.is_empty() {
            continue;
        }
        let mut files: Vec<String> = Vec::new();
        collect_builtin_files(sub, sub.path(), &mut files);
        files.sort();
        out.push(Skill {
            name: parsed.frontmatter.name,
            description: parsed.frontmatter.description,
            allowed_tools: parsed.frontmatter.allowed_tools,
            source: SkillSource::Builtin,
            location: dir_rel,
            body: parsed.body,
            files,
        });
    }
    out
}

fn collect_builtin_files(dir: &Dir<'_>, base: &Path, out: &mut Vec<String>) {
    for f in dir.files() {
        let rel = f.path().strip_prefix(base).unwrap_or(f.path());
        let s = rel.to_string_lossy().to_string();
        if s == "SKILL.md" {
            continue;
        }
        out.push(s);
    }
    for sub in dir.dirs() {
        collect_builtin_files(sub, base, out);
    }
}

fn discover_dir(root: &Path, source: SkillSource, warnings: &mut Vec<SkillWarning>) -> Vec<Skill> {
    let read_dir = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            warnings.push(SkillWarning::new(
                format!("dir:{}", root.display()),
                format!("read failed: {e}"),
            ));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for entry in read_dir.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir = entry.path();
        let skill_file = dir.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let src = match std::fs::read_to_string(&skill_file) {
            Ok(s) => s,
            Err(e) => {
                warnings.push(SkillWarning::new(
                    format!("dir:{}", dir.display()),
                    format!("read SKILL.md failed: {e}"),
                ));
                continue;
            }
        };
        let scope = dir.display().to_string();
        let parsed = parse(&src, &scope);
        warnings.extend(parsed.warnings);
        if parsed.frontmatter.name.is_empty() {
            continue;
        }
        let mut files = Vec::new();
        collect_disk_files(&dir, &dir, &mut files);
        files.sort();
        out.push(Skill {
            name: parsed.frontmatter.name,
            description: parsed.frontmatter.description,
            allowed_tools: parsed.frontmatter.allowed_tools,
            source,
            location: dir.display().to_string(),
            body: parsed.body,
            files,
        });
    }
    out
}

fn collect_disk_files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let p = entry.path();
        if ft.is_dir() {
            collect_disk_files(&p, base, out);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let rel = p.strip_prefix(base).unwrap_or(&p);
        let s = rel.to_string_lossy().to_string();
        if s == "SKILL.md" {
            continue;
        }
        out.push(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::path::PathBuf;
    use ulid::Ulid;

    fn tmp_dir() -> PathBuf {
        let p = env::temp_dir().join(format!("skope-skills-disc-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_skill(dir: &Path, name: &str, description: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(
            dir.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\nbody\n"),
        )
        .unwrap();
    }

    #[test]
    fn discovers_builtin_example() {
        // The crate ships at least one builtin (`example`); the test
        // asserts the loader sees it, which exercises include_dir.
        let (skills, warnings) = discover(None, None, true);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert!(
            skills.iter().any(|s| s.name == "example"),
            "expected the `example` builtin; got: {:?}",
            skills.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
        let example = skills.iter().find(|s| s.name == "example").unwrap();
        assert!(matches!(example.source, SkillSource::Builtin));
        assert!(!example.description.is_empty());
    }

    #[test]
    fn builtins_can_be_disabled() {
        // With include_builtins=false, the `example` builtin must
        // disappear; workspace skills still show up.
        let ws = tmp_dir();
        write_skill(&ws, "fox", "workspace fox");
        let (skills, warnings) = discover(Some(&ws), None, false);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        assert!(
            skills.iter().all(|s| s.name != "example"),
            "example built-in must not appear when disabled; got: {:?}",
            skills.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
        assert!(
            skills.iter().any(|s| s.name == "fox"),
            "workspace skill must still appear; got: {:?}",
            skills.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn workspace_overrides_builtin() {
        let ws = tmp_dir();
        write_skill(&ws, "example", "workspace override");
        let (skills, _) = discover(Some(&ws), None, true);
        let example = skills.iter().find(|s| s.name == "example").unwrap();
        assert!(matches!(example.source, SkillSource::Workspace));
        assert_eq!(example.description, "workspace override");
    }

    #[test]
    fn user_overrides_workspace() {
        let ws = tmp_dir();
        let user = tmp_dir();
        write_skill(&ws, "fox", "workspace fox");
        write_skill(&user, "fox", "user fox");
        let (skills, _) = discover(Some(&ws), Some(&user), true);
        let fox = skills.iter().find(|s| s.name == "fox").unwrap();
        assert!(matches!(fox.source, SkillSource::User));
        assert_eq!(fox.description, "user fox");
    }

    #[test]
    fn nonexistent_workspace_is_silent() {
        let bogus = PathBuf::from("/nonexistent/skope-skills-xyz");
        let (_skills, warnings) = discover(Some(&bogus), None, true);
        // ENOENT is treated as "no skills here" — no warnings.
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
    }

    #[test]
    fn skill_dir_without_skill_md_is_skipped() {
        let ws = tmp_dir();
        std::fs::create_dir_all(ws.join("no-md")).unwrap();
        std::fs::write(ws.join("no-md").join("notes.md"), "hi").unwrap();
        let (skills, _) = discover(Some(&ws), None, true);
        assert!(skills.iter().all(|s| s.name != "no-md"));
    }

    #[test]
    fn malformed_frontmatter_warns_and_skips() {
        let ws = tmp_dir();
        std::fs::create_dir_all(ws.join("broken")).unwrap();
        std::fs::write(ws.join("broken").join("SKILL.md"), "no frontmatter here\n").unwrap();
        let (skills, warnings) = discover(Some(&ws), None, true);
        assert!(skills.iter().all(|s| s.name != "broken"));
        assert!(warnings.iter().any(|w| w.message.contains("no `---`")));
    }

    #[test]
    fn sibling_files_are_collected_and_sorted() {
        let ws = tmp_dir();
        let dir = ws.join("withfiles");
        std::fs::create_dir_all(dir.join("references")).unwrap();
        std::fs::create_dir_all(dir.join("templates")).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: withfiles\ndescription: d\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(dir.join("references").join("a.md"), "a").unwrap();
        std::fs::write(dir.join("templates").join("b.md"), "b").unwrap();
        let (skills, _) = discover(Some(&ws), None, true);
        let s = skills.iter().find(|s| s.name == "withfiles").unwrap();
        assert_eq!(s.files, vec!["references/a.md", "templates/b.md"]);
    }
}
