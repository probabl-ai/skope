//! Session identifiers and per-session paths.
//!
//! A session id has the form `YYYY-MM-DD-HHMMSS-<slug>`, e.g.
//! `2026-05-24-143012-bright-fox`. The slug is an adjective-noun pair drawn
//! from small curated lists to keep ids short and human-readable.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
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

    /// Immutable context-reduction artifacts for a session.
    pub fn handoffs_dir(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("handoffs")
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

    /// Enumerate sessions with picker metadata, most recently active first
    /// (journal mtime; sessions without a journal yet fall back to creation
    /// order). One `stat` per journal for `last_active`, a line count for
    /// `entries`, and a bounded head-scan for `title` — never a full journal
    /// parse. See `design/25-sessions-and-kernel-reset.md`.
    pub fn list_session_meta(&self) -> Result<Vec<SessionMeta>> {
        let mut out = Vec::new();
        for id in self.list_sessions()? {
            let journal = self.journal_file(&id);
            let mut meta = SessionMeta {
                id: id.as_str().to_string(),
                last_active: None,
                entries: 0,
                title: None,
            };
            let mut mtime = None;
            if let Ok(md) = std::fs::metadata(&journal) {
                mtime = md.modified().ok();
                meta.last_active = mtime.and_then(|t| {
                    OffsetDateTime::from(t)
                        .format(&time::format_description::well_known::Rfc3339)
                        .ok()
                });
                if let Ok(file) = std::fs::File::open(&journal) {
                    scan_journal_head(file, &mut meta);
                }
            }
            out.push((mtime, meta));
        }
        // Most recently active on top. `None` mtimes (no journal yet) sort
        // last; the stable sort keeps them in `list_sessions` creation order.
        out.sort_by_key(|b| std::cmp::Reverse(b.0));
        Ok(out.into_iter().map(|(_, meta)| meta).collect())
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

/// Resolve a daemon session from an optional id: parse an explicit id (or
/// fail), or mint a fresh one. Ensures the per-session directory exists.
/// Shared by daemon startup (`--session`) and in-place session creation
/// (`Daemon::session_switch` with `None`).
pub fn resolve_session(paths: &WorkspacePaths, requested: Option<&str>) -> Result<SessionId> {
    let session = match requested {
        Some(raw) => SessionId::parse(raw)
            .context("invalid session id (expected YYYY-MM-DD-HHMMSS-<slug>)")?,
        None => SessionId::new_now()?,
    };
    std::fs::create_dir_all(paths.session_dir(&session))
        .with_context(|| format!("create session dir for {session}"))?;
    Ok(session)
}

fn generate_slug() -> String {
    // Randomize both words so the first session in every daemon process does
    // not get the same slug. The counter still varies consecutive sessions
    // and provides a fallback offset if the OS random source is unavailable.
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SLUG_COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = SLUG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut random = [0u8; 2];
    let _ = getrandom::getrandom(&mut random);
    let adj = ADJECTIVES[(random[0] as usize + n) % ADJECTIVES.len()];
    let noun = NOUNS[(random[1] as usize + n) % NOUNS.len()];
    format!("{adj}-{noun}")
}

/// Per-session metadata for session pickers. Shared on the wire by
/// `Event::SessionList`. See `design/25-sessions-and-kernel-reset.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    /// RFC3339 mtime of `journal.jsonl`; `None` when no journal exists yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active: Option<String>,
    /// Journal entry count (non-blank lines).
    #[serde(default)]
    pub entries: u64,
    /// First `user_intent` text (truncated) as a human-readable title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// How many leading journal bytes are JSON-parsed looking for the first
/// `user_intent` (the session title). Lines past this cap are only counted.
const TITLE_SCAN_BYTES: u64 = 16 * 1024;
const TITLE_MAX_CHARS: usize = 80;

/// Count journal lines into `meta.entries` and extract `meta.title` from
/// the first `user_intent` inside the head-scan window. Lenient: stops
/// counting on a read error (torn/non-UTF-8 tail) and skips unparseable
/// lines — a listing must never fail because one journal is damaged.
fn scan_journal_head(file: std::fs::File, meta: &mut SessionMeta) {
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    let mut scanned: u64 = 0;
    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        meta.entries += 1;
        scanned += n as u64;
        if meta.title.is_none() && scanned <= TITLE_SCAN_BYTES {
            // Parse as a plain Value rather than `journal::Entry` so a
            // schema drift in unrelated variants can't break listing.
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if v.pointer("/kind/type").and_then(|t| t.as_str()) == Some("user_intent") {
                    if let Some(text) = v.pointer("/kind/text").and_then(|t| t.as_str()) {
                        meta.title = Some(truncate_title(text));
                    }
                }
            }
        }
    }
}

fn truncate_title(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(TITLE_MAX_CHARS).collect();
    if collapsed.chars().count() > TITLE_MAX_CHARS {
        out.push('…');
    }
    out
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
    fn list_session_meta_counts_titles_and_tolerates_damage() {
        let base = std::env::temp_dir().join(format!("skope-meta-{}", ulid::Ulid::new()));
        let ws = WorkspacePaths::new(&base);

        // Session with a title, noise lines before the user_intent, and a
        // malformed line that must be counted but not parsed.
        let a = SessionId::parse("2026-06-09-090000-bright-fox").unwrap();
        std::fs::create_dir_all(ws.session_dir(&a)).unwrap();
        std::fs::write(
            ws.journal_file(&a),
            concat!(
                "{\"id\":\"01\",\"ts\":\"t\",\"kind\":{\"type\":\"autonomy_changed\",\"from\":\"L2\",\"to\":\"L3\"}}\n",
                "not-json\n",
                "{\"id\":\"02\",\"ts\":\"t\",\"kind\":{\"type\":\"user_intent\",\"text\":\"clean   the\\nchurn dataset\"}}\n",
                "\n",
                "{\"id\":\"03\",\"ts\":\"t\",\"kind\":{\"type\":\"agent_text\",\"text\":\"ok\"}}\n",
            ),
        )
        .unwrap();

        // Session directory without a journal yet.
        let b = SessionId::parse("2026-06-10-100000-calm-river").unwrap();
        std::fs::create_dir_all(ws.session_dir(&b)).unwrap();

        let metas = ws.list_session_meta().unwrap();
        assert_eq!(metas.len(), 2);
        // The active session sorts first; the journal-less one sorts last.
        assert_eq!(metas[0].id, "2026-06-09-090000-bright-fox");
        assert_eq!(metas[0].entries, 4, "blank line skipped, garbage counted");
        assert!(metas[0].last_active.is_some());
        assert_eq!(metas[0].title.as_deref(), Some("clean the churn dataset"));

        assert_eq!(metas[1].id, "2026-06-10-100000-calm-river");
        assert_eq!(metas[1].entries, 0);
        assert_eq!(metas[1].last_active, None);
        assert_eq!(metas[1].title, None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn list_session_meta_orders_by_last_activity() {
        let base = std::env::temp_dir().join(format!("skope-meta-order-{}", ulid::Ulid::new()));
        let ws = WorkspacePaths::new(&base);

        // Older-created session used just now; newer-created session idle
        // for an hour. The recently active one must sort first.
        let old = SessionId::parse("2026-06-01-090000-bright-fox").unwrap();
        let new = SessionId::parse("2026-06-10-100000-calm-river").unwrap();
        for id in [&old, &new] {
            std::fs::create_dir_all(ws.session_dir(id)).unwrap();
            std::fs::write(ws.journal_file(id), "{}\n").unwrap();
        }
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(ws.journal_file(&new))
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();

        let ids: Vec<String> = ws
            .list_session_meta()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            vec![
                "2026-06-01-090000-bright-fox".to_string(),
                "2026-06-10-100000-calm-river".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn truncate_title_caps_and_collapses() {
        assert_eq!(truncate_title("a  b\n\nc"), "a b c");
        let long = "x".repeat(200);
        let t = truncate_title(&long);
        assert_eq!(t.chars().count(), TITLE_MAX_CHARS + 1);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn fresh_ids_have_expected_shape() {
        let id = SessionId::new_now().unwrap();
        let s = id.as_str();
        assert!(s.len() > "YYYY-MM-DD-HHMMSS-x-y".len(), "got {s}");
        assert!(s.bytes().filter(|b| *b == b'-').count() >= 4);
    }

    #[test]
    fn fresh_ids_do_not_always_use_the_first_noun() {
        let ids: Vec<String> = (0..8)
            .map(|_| SessionId::new_now().unwrap().to_string())
            .collect();
        assert!(ids.iter().any(|id| !id.ends_with("-fox")), "slugs: {ids:?}");
    }
}
