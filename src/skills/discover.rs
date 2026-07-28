//! Skill discovery.
//!
//! Walks built-in → workspace → user; same `name` → most specific source
//! wins. Each source layer is independent so a malformed skill in one
//! layer cannot mask a working skill in another.
//!
//! Sibling files (`scripts/`, `references/`, `assets/`) are *not*
//! enumerated here — per the agentskills.io progressive-disclosure
//! model, those load on demand via the normal `read` tool, anchored at
//! the skill's `location`. The SKILL.md body uses relative paths to
//! point the agent at them.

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
/// `~/.agent/skills` (or `~/.claude/skills` as a fallback); pass `None`
/// to skip the layer (e.g. in tests). `include_builtins` toggles
/// whether the embedded `BUILTIN` set is merged in — set `false` to
/// expose only workspace + user skills (see
/// `SkillsSettings::enable_builtins`).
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

/// User-level skills directory — prefers `~/.agent/skills`
/// (agentskills.io convention), falls back to `~/.claude/skills`
/// (Claude Code layout). Returns `None` when `HOME` is unset or
/// neither directory exists.
fn user_skills_dir() -> Option<PathBuf> {
    let home = crate::config::home_dir()?;
    let home = PathBuf::from(home);
    let agent = home.join(".agent/skills");
    if agent.is_dir() {
        return Some(agent);
    }
    let claude = home.join(".claude/skills");
    if claude.is_dir() {
        return Some(claude);
    }
    None
}

fn discover_builtin(root: &Dir<'_>, warnings: &mut Vec<SkillWarning>) -> Vec<Skill> {
    let mut out = Vec::new();
    for sub in root.dirs() {
        let dir_rel = sub.path().to_string_lossy().to_string();
        let dir_name = sub
            .path()
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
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
        let mut parsed = parse(src, &dir_rel);
        warnings.extend(std::mem::take(&mut parsed.warnings));
        if parsed.frontmatter.name.is_empty() {
            continue;
        }
        if !name_matches_dir(&parsed.frontmatter.name, &dir_name, &dir_rel, warnings) {
            continue;
        }
        out.push(skill_from_parsed(parsed, SkillSource::Builtin, dir_rel));
    }
    out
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
        let dir_display = dir.display().to_string();
        let dir_name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        // Use the directory (== skill) name as the warning scope so logs
        // identify the skill rather than burying the name at the end of a
        // long path. `name-mismatch` warnings still carry the full path.
        let scope = if dir_name.is_empty() {
            dir_display.clone()
        } else {
            dir_name.clone()
        };
        let mut parsed = parse(&src, &scope);
        warnings.extend(std::mem::take(&mut parsed.warnings));
        if parsed.frontmatter.name.is_empty() {
            continue;
        }
        if !name_matches_dir(&parsed.frontmatter.name, &dir_name, &dir_display, warnings) {
            continue;
        }
        out.push(skill_from_parsed(parsed, source, dir_display));
    }
    out
}

fn skill_from_parsed(
    parsed: crate::skills::parse::ParseResult,
    source: SkillSource,
    location: String,
) -> Skill {
    Skill {
        name: parsed.frontmatter.name,
        description: parsed.frontmatter.description,
        license: parsed.frontmatter.license,
        compatibility: parsed.frontmatter.compatibility,
        metadata: parsed.frontmatter.metadata,
        allowed_tools: parsed.frontmatter.allowed_tools,
        source,
        location,
        body: parsed.body,
    }
}

/// Enforce the spec rule: `name` must match the parent directory name.
/// Returns `true` when names match; otherwise emits a warning and
/// returns `false` so the caller skips the skill.
fn name_matches_dir(
    name: &str,
    dir_name: &str,
    scope: &str,
    warnings: &mut Vec<SkillWarning>,
) -> bool {
    if name == dir_name {
        return true;
    }
    warnings.push(SkillWarning::new(
        format!("name-mismatch:{scope}"),
        format!(
            "frontmatter `name: {name}` does not match directory `{dir_name}`; skipped per spec"
        ),
    ));
    false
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
    fn discovers_all_v0_builtins() {
        // The v0 catalogue per design/07-skills.md: three consolidated
        // ML skills + the `example` placeholder. All must load as
        // `SkillSource::Builtin` with non-empty descriptions and zero
        // discovery warnings.
        let (skills, warnings) = discover(None, None, true);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        for expected in ["example", "ml-pipeline", "ml-evaluation", "ml-workspace"] {
            let s = skills
                .iter()
                .find(|s| s.name == expected)
                .unwrap_or_else(|| {
                    panic!(
                        "missing built-in `{expected}`; got: {:?}",
                        skills.iter().map(|s| &s.name).collect::<Vec<_>>()
                    )
                });
            assert!(matches!(s.source, SkillSource::Builtin));
            assert!(
                !s.description.is_empty(),
                "{expected} has empty description"
            );
            assert!(!s.body.is_empty(), "{expected} has empty body");
        }
    }

    #[test]
    fn builtins_can_be_disabled() {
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
    fn name_dir_mismatch_warns_and_skips() {
        // Spec: `name` must match parent directory name. Authors
        // sometimes rename the directory but forget to update the
        // frontmatter — we surface that immediately instead of leaving
        // a broken tier-1 entry.
        let ws = tmp_dir();
        let dir = ws.join("renamed-dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: original-name\ndescription: d\n---\nbody\n",
        )
        .unwrap();
        let (skills, warnings) = discover(Some(&ws), None, false);
        assert!(skills.iter().all(|s| s.name != "original-name"));
        assert!(
            warnings
                .iter()
                .any(|w| w.scope.starts_with("name-mismatch:")
                    && w.message.contains("does not match directory")),
            "got warnings: {warnings:?}",
        );
    }

    #[test]
    fn workspace_skill_with_assets_subdir_does_not_recurse() {
        // Per spec, sibling files load on demand via `read`. Discovery
        // must not walk into `scripts/` / `references/` / `assets/`;
        // any nested SKILL.md inside those is *not* a separate skill.
        let ws = tmp_dir();
        let dir = ws.join("withrefs");
        std::fs::create_dir_all(dir.join("references")).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: withrefs\ndescription: d\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(dir.join("references").join("note.md"), "n").unwrap();
        let (skills, warnings) = discover(Some(&ws), None, false);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let s = skills.iter().find(|s| s.name == "withrefs").unwrap();
        // The body is loaded verbatim; sibling files are not enumerated
        // anywhere on the Skill struct.
        assert!(s.body.contains("body"));
    }
}
