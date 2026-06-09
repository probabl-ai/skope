//! Skill data shapes. All `Serialize` for WS broadcast.
//!
//! A skill is a directory rooted at a `SKILL.md`. The `SKILL.md` carries
//! the YAML frontmatter described by the agentskills.io specification
//! (https://agentskills.io/specification): required `name` and
//! `description`, optional `license`, `compatibility`, `metadata`, and
//! `allowed-tools`. Sibling files (`scripts/`, `references/`,
//! `assets/`) are referenced from the body and loaded on demand via the
//! normal `read` tool — they are not enumerated at activation time.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    /// Embedded in the binary via `include_dir!`.
    Builtin,
    /// Found under `<workspace>/.agent/skills/` or `<workspace>/.claude/skills/`.
    Workspace,
    /// Found under `~/.agent/skills/` or `~/.claude/skills/`.
    User,
}

/// One discovered skill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
    pub source: SkillSource,
    /// Where the skill lives. For built-ins this is the relative path
    /// inside the embedded directory (e.g. `example`); for workspace /
    /// user skills it is the absolute on-disk directory. Surfaced in
    /// the tier-1 listing so the model can anchor relative-path reads
    /// of `scripts/` / `references/` / `assets/` siblings.
    pub location: String,
    /// The full `SKILL.md` body (after the frontmatter fence). Captured
    /// at discovery time so the agent run does not need filesystem
    /// access at tool-call time for built-ins.
    #[serde(skip)]
    pub body: String,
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
