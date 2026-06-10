//! Skills — markdown methodology files loaded on demand by the agent.
//!
//! Layout (see `design/07-skills.md`):
//! - `types`: `Skill`, `SkillSource`, `SkillWarning`.
//! - `parse`: lenient `SKILL.md` parser (YAML frontmatter + markdown
//!   body).
//! - `discover`: built-in (embedded via `include_dir!`) + workspace
//!   (`<root>/.agent/skills` with `.claude/skills` fallback) + user
//!   (`~/.config/skope/skills`).

mod discover;
mod parse;
mod types;

pub use discover::{discover, discover_for_session};
pub use types::{log_warnings_once, Skill, SkillSource, SkillWarning};
