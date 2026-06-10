//! Session identifiers and per-session paths.
//!
//! A session id has the form `YYYY-MM-DD-HHMMSS-<slug>`, e.g.
//! `2026-05-24-143012-bright-fox`. The slug is an adjective-noun pair drawn
//! from small curated lists to keep ids short and human-readable.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use time::OffsetDateTime;

const ADJECTIVES: &[&str] = &[
    "bright", "quiet", "swift", "calm", "bold", "eager", "merry", "neat", "warm", "sharp", "happy",
    "lucky", "wise", "kind", "brave", "tidy", "silent", "sunny", "lively", "smooth", "gentle",
    "steady", "clever", "agile", "mellow", "crisp", "snug", "vivid", "rapid", "fierce",
];

const NOUNS: &[&str] = &[
    "fox", "river", "stone", "ember", "moon", "wave", "pine", "ridge", "harbor", "meadow", "comet",
    "willow", "lark", "otter", "falcon", "mountain", "valley", "ocean", "garden", "lantern",
    "thorn", "petal", "feather", "current", "horizon", "field", "delta", "dune", "spark",
    "thicket",
];

/// A session identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(String);

impl SessionId {
    /// Generate a fresh id from the current UTC time.
    pub fn new_now() -> Result<Self> {
        let now = OffsetDateTime::now_utc();
        Self::new_at(now, generate_slug())
    }

    /// Build an id from explicit components (used by tests).
    pub fn new_at(ts: OffsetDateTime, slug: String) -> Result<Self> {
        let fmt = time::macros::format_description!("[year]-[month]-[day]-[hour][minute][second]");
        let stem = ts.format(&fmt).context("format session timestamp")?;
        Ok(Self(format!("{stem}-{slug}")))
    }

    /// Wrap an existing id string. Returns `None` if it does not match the
    /// expected shape (cheap structural check, not a strict parse).
    pub fn parse(raw: impl Into<String>) -> Option<Self> {
        let raw = raw.into();
        // Expect at least YYYY-MM-DD-HHMMSS-x (4 dashes).
        let dashes = raw.bytes().filter(|b| *b == b'-').count();
        if dashes >= 4 && !raw.contains('/') && !raw.contains('\\') {
            Some(Self(raw))
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Paths to all on-disk artifacts for a workspace and (optionally) a session.
#[derive(Debug, Clone)]
pub struct WorkspacePaths {
    root: PathBuf,
}

impl WorkspacePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Root of all skope internal state. Hidden so it doesn't clutter
    /// the user's project; ignored via a single `.gitignore` line.
    /// Everything below — sessions, daemon state, per-session
    /// snapshots — composes on top of this.
    pub fn skope_dir(&self) -> PathBuf {
        self.root.join(".skope")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.skope_dir().join("sessions")
    }

    pub fn daemon_dir(&self) -> PathBuf {
        self.skope_dir().join("daemon")
    }

    pub fn session_dir(&self, id: &SessionId) -> PathBuf {
        self.sessions_dir().join(id.as_str())
    }

    pub fn journal_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("journal.jsonl")
    }

    pub fn plan_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("plan.md")
    }

    /// Workspace-scoped backlog file. Lives at the workspace root so it
    /// ships in git diffs alongside source. See `design/17-backlog.md`.
    pub fn backlog_file(&self) -> PathBuf {
        self.root.join("backlog.md")
    }

    /// Workspace-scoped skills directory. Prefers `<root>/.agent/skills`
    /// (agentskills.io convention); falls back to `<root>/.claude/skills`
    /// when only the Claude Code layout is present. Returns `None` when
    /// neither exists — discovery treats the workspace as having no
    /// local skills. See `design/07-skills.md`.
    pub fn skills_dir(&self) -> Option<PathBuf> {
        let agent = self.root.join(".agent");
        if agent.is_dir() {
            return Some(agent.join("skills"));
        }
        let claude = self.root.join(".claude");
        if claude.is_dir() {
            return Some(claude.join("skills"));
        }
        None
    }

    /// Enumerate existing sessions under `.skope/sessions/`, newest first.
    /// Only directories whose names parse as a [`SessionId`] are returned;
    /// stray files and malformed names are skipped. Yields an empty vec
    /// when the sessions directory does not exist yet. Foundation for
    /// session restart/history (`design/14-state-and-checkpoints.md`).
    pub fn list_sessions(&self) -> Result<Vec<SessionId>> {
        let dir = self.sessions_dir();
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.context("read session dir entry")?;
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            if let Some(id) = entry.file_name().to_str().and_then(SessionId::parse) {
                ids.push(id);
            }
        }
        // Ids are time-prefixed, so a lexical sort is chronological.
        ids.sort_by(|a, b| b.as_str().cmp(a.as_str()));
        Ok(ids)
    }
}

fn generate_slug() -> String {
    // Cheap "random" without pulling rand: mix nanoseconds.
    let now = OffsetDateTime::now_utc();
    let nanos = now.unix_timestamp_nanos() as u128;
    let adj = ADJECTIVES[(nanos as usize) % ADJECTIVES.len()];
    let noun = NOUNS[((nanos >> 32) as usize) % NOUNS.len()];
    format!("{adj}-{noun}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn id_format_is_stable() {
        let ts = datetime!(2026-05-24 14:30:12 UTC);
        let id = SessionId::new_at(ts, "bright-fox".into()).unwrap();
        assert_eq!(id.as_str(), "2026-05-24-143012-bright-fox");
    }

    #[test]
    fn id_parse_accepts_canonical_shape() {
        let id = SessionId::parse("2026-05-24-143012-bright-fox").unwrap();
        assert_eq!(id.as_str(), "2026-05-24-143012-bright-fox");
    }

    #[test]
    fn id_parse_rejects_path_separators() {
        assert!(SessionId::parse("../escape").is_none());
        assert!(SessionId::parse("foo/bar/baz/qux/quux").is_none());
    }

    #[test]
    fn workspace_paths_layout() {
        let ws = WorkspacePaths::new("/tmp/ws");
        let id = SessionId::parse("2026-05-24-143012-bright-fox").unwrap();
        assert_eq!(ws.skope_dir(), PathBuf::from("/tmp/ws/.skope"));
        assert_eq!(ws.sessions_dir(), PathBuf::from("/tmp/ws/.skope/sessions"));
        assert_eq!(
            ws.session_dir(&id),
            PathBuf::from("/tmp/ws/.skope/sessions/2026-05-24-143012-bright-fox")
        );
        assert_eq!(
            ws.journal_file(&id),
            PathBuf::from("/tmp/ws/.skope/sessions/2026-05-24-143012-bright-fox/journal.jsonl")
        );
        assert_eq!(ws.daemon_dir(), PathBuf::from("/tmp/ws/.skope/daemon"));
        // backlog.md remains at the workspace root — it ships in git
        // diffs alongside source.
        assert_eq!(ws.backlog_file(), PathBuf::from("/tmp/ws/backlog.md"));
    }

    fn tmp_workspace() -> WorkspacePaths {
        let p = std::env::temp_dir().join(format!("skope-skills-dir-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        WorkspacePaths::new(p)
    }

    #[test]
    fn skills_dir_returns_none_when_neither_present() {
        let ws = tmp_workspace();
        assert_eq!(ws.skills_dir(), None);
    }

    #[test]
    fn skills_dir_prefers_dot_agent() {
        let ws = tmp_workspace();
        std::fs::create_dir_all(ws.root().join(".agent")).unwrap();
        std::fs::create_dir_all(ws.root().join(".claude")).unwrap();
        assert_eq!(ws.skills_dir(), Some(ws.root().join(".agent/skills")));
    }

    #[test]
    fn skills_dir_falls_back_to_dot_claude() {
        let ws = tmp_workspace();
        std::fs::create_dir_all(ws.root().join(".claude")).unwrap();
        assert_eq!(ws.skills_dir(), Some(ws.root().join(".claude/skills")));
    }

    #[test]
    fn skills_dir_uses_dot_agent_when_only_dot_agent_present() {
        let ws = tmp_workspace();
        std::fs::create_dir_all(ws.root().join(".agent")).unwrap();
        assert_eq!(ws.skills_dir(), Some(ws.root().join(".agent/skills")));
    }

    #[test]
    fn list_sessions_missing_dir_is_empty() {
        let ws = WorkspacePaths::new("/tmp/skope-nonexistent-ws-xyz");
        assert!(ws.list_sessions().unwrap().is_empty());
    }

    #[test]
    fn list_sessions_returns_parsed_ids_newest_first() {
        let base = std::env::temp_dir().join(format!("skope-list-{}", std::process::id()));
        let ws = WorkspacePaths::new(&base);
        let sessions = ws.sessions_dir();
        std::fs::create_dir_all(&sessions).unwrap();
        // Two valid sessions plus noise that must be ignored.
        std::fs::create_dir_all(sessions.join("2026-05-24-100000-bright-fox")).unwrap();
        std::fs::create_dir_all(sessions.join("2026-05-25-090000-calm-river")).unwrap();
        std::fs::create_dir_all(sessions.join("not-a-session")).unwrap();
        std::fs::write(sessions.join("2026-05-26-120000-stray-file"), b"x").unwrap();

        let ids: Vec<String> = ws
            .list_sessions()
            .unwrap()
            .iter()
            .map(|i| i.as_str().to_string())
            .collect();
        assert_eq!(
            ids,
            vec![
                "2026-05-25-090000-calm-river".to_string(),
                "2026-05-24-100000-bright-fox".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fresh_ids_have_expected_shape() {
        let id = SessionId::new_now().unwrap();
        let s = id.as_str();
        assert!(s.len() > "YYYY-MM-DD-HHMMSS-x-y".len(), "got {s}");
        assert!(s.bytes().filter(|b| *b == b'-').count() >= 4);
    }
}
