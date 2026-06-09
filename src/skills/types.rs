//! Skill data shapes. All `Serialize` for WS broadcast.
//!
//! A skill is a directory rooted at a `SKILL.md`, plus zero or more
//! sibling resource files (references, templates, …). The directory is
//! the unit of identity; the `SKILL.md` carries the YAML frontmatter
//! (`name`, `description`, optional `allowed-tools`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    /// Embedded in the binary via `include_dir!`.
    Builtin,
    /// Found under `<workspace>/.agent/skills/` or `<workspace>/.claude/skills/`.
    Workspace,
    /// Found under `~/.config/skope/skills/`.
    User,
}

/// One discovered skill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    pub source: SkillSource,
    /// Where the skill lives. For built-ins this is the relative path
    /// inside the embedded directory (e.g. `example`); for workspace /
    /// user skills it is the absolute on-disk directory.
    pub location: String,
    /// The full `SKILL.md` body (after the frontmatter fence). Captured
    /// at discovery time so the agent run does not need filesystem
    /// access at tool-call time for built-ins.
    #[serde(skip)]
    pub body: String,
    /// Sibling files in the skill directory, relative to that directory.
    /// Surfaced verbatim to the model via the `<skill_files>` block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillWarning {
    /// `skill:<name>`, `dir:<path>`, or `frontmatter:<path>`.
    pub scope: String,
    pub message: String,
}

impl SkillWarning {
    pub fn new(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            message: message.into(),
        }
    }
}
