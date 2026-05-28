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
    /// Everything below — notebooks, values, state, per-session
    /// snapshots — composes on top of this.
    pub fn skope_dir(&self) -> PathBuf {
        self.root.join(".skope")
    }

    pub fn notebooks_dir(&self) -> PathBuf {
        self.skope_dir().join("notebooks")
    }

    pub fn values_dir(&self) -> PathBuf {
        self.skope_dir().join("values")
    }

    pub fn daemon_dir(&self) -> PathBuf {
        self.skope_dir().join("daemon")
    }

    pub fn session_dir(&self, id: &SessionId) -> PathBuf {
        self.notebooks_dir().join(id.as_str())
    }

    pub fn notebook_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("notebook.jsonl")
    }

    pub fn plan_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("plan.md")
    }

    /// Workspace-scoped backlog file. Lives at the workspace root so it
    /// ships in git diffs alongside source. See `design/17-backlog.md`.
    pub fn backlog_file(&self) -> PathBuf {
        self.root.join("backlog.md")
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
        assert_eq!(
            ws.notebooks_dir(),
            PathBuf::from("/tmp/ws/.skope/notebooks")
        );
        assert_eq!(
            ws.session_dir(&id),
            PathBuf::from("/tmp/ws/.skope/notebooks/2026-05-24-143012-bright-fox")
        );
        assert_eq!(
            ws.notebook_file(&id),
            PathBuf::from("/tmp/ws/.skope/notebooks/2026-05-24-143012-bright-fox/notebook.jsonl")
        );
        assert_eq!(ws.values_dir(), PathBuf::from("/tmp/ws/.skope/values"));
        assert_eq!(ws.daemon_dir(), PathBuf::from("/tmp/ws/.skope/daemon"));
        // backlog.md remains at the workspace root — it ships in git
        // diffs alongside source.
        assert_eq!(ws.backlog_file(), PathBuf::from("/tmp/ws/backlog.md"));
    }

    #[test]
    fn fresh_ids_have_expected_shape() {
        let id = SessionId::new_now().unwrap();
        let s = id.as_str();
        assert!(s.len() > "YYYY-MM-DD-HHMMSS-x-y".len(), "got {s}");
        assert!(s.bytes().filter(|b| *b == b'-').count() >= 4);
    }
}
