//! Session identifiers and per-session paths.
//!
//! Session IDs are UUIDv7 values. Optional labels can provide readable names
//! without participating in identity or path validation.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// A session identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(Uuid);

impl SessionId {
    /// Generate a fresh UUIDv7 session identity.
    pub fn new_now() -> Result<Self> {
        Ok(Self(Uuid::now_v7()))
    }

    /// Parse a UUIDv7 session identity.
    pub fn parse(raw: impl Into<String>) -> Option<Self> {
        let parsed = Uuid::parse_str(&raw.into()).ok()?;
        (parsed.get_version_num() == 7).then_some(Self(parsed))
    }

    pub(crate) fn validate(self, field: &str) -> Result<()> {
        anyhow::ensure!(self.0.get_version_num() == 7, "{field} must be UUIDv7");
        Ok(())
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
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
        self.sessions_dir().join(id.to_string())
    }

    /// Durable V1 typed session-log path.
    pub fn session_log_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("session.jsonl")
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

    /// Enumerate sessions with picker metadata, most recently active first.
    ///
    /// One `stat` per session log supplies `last_active`; a bounded head scan
    /// counts records and extracts the first user message without full replay.
    pub fn list_session_meta(&self) -> Result<Vec<SessionMeta>> {
        let mut out = Vec::new();
        for id in self.list_sessions()? {
            let session_log = self.session_log_file(&id);
            let mut meta = SessionMeta {
                id: id.to_string(),
                last_active: None,
                entries: 0,
                title: None,
            };
            let mut mtime = None;
            if let Ok(md) = std::fs::metadata(&session_log) {
                mtime = md.modified().ok();
                meta.last_active = mtime.and_then(|t| {
                    OffsetDateTime::from(t)
                        .format(&time::format_description::well_known::Rfc3339)
                        .ok()
                });
                if let Ok(file) = std::fs::File::open(&session_log) {
                    scan_session_log_head(file, &mut meta);
                }
            }
            out.push((mtime, meta));
        }
        // Most recently active on top. `None` mtimes (no session log yet) sort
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
        // UUIDv7 values sort in creation order.
        ids.sort_by_key(|id| std::cmp::Reverse(id.to_string()));
        Ok(ids)
    }
}

/// Resolve a daemon session from an optional id: parse an explicit id (or
/// fail), or mint a fresh one. Ensures the per-session directory exists.
/// Shared by daemon startup (`--session`) and in-place session creation
/// (`Daemon::session_switch` with `None`).
pub fn resolve_session(paths: &WorkspacePaths, requested: Option<&str>) -> Result<SessionId> {
    let session = match requested {
        Some(raw) => SessionId::parse(raw).context("invalid session id (expected UUIDv7)")?,
        None => SessionId::new_now()?,
    };
    std::fs::create_dir_all(paths.session_dir(&session))
        .with_context(|| format!("create session dir for {session}"))?;
    Ok(session)
}

/// Per-session metadata for session pickers. Shared on the wire by
/// `Event::SessionList`. See `design/25-sessions-and-kernel-reset.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    /// RFC3339 mtime of `session.jsonl`; `None` when no session log exists yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active: Option<String>,
    /// Session record count (header excluded).
    #[serde(default)]
    pub entries: u64,
    /// First user message (truncated) as a human-readable title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// How many leading session-log bytes are inspected for the first user message.
/// Lines past this cap are only counted.
const TITLE_SCAN_BYTES: u64 = 16 * 1024;
const TITLE_MAX_CHARS: usize = 80;

/// Count V1 records into `meta.entries` and extract the first user message.
/// Listings remain lenient: a corrupt log is handled strictly only when opened.
fn scan_session_log_head(file: std::fs::File, meta: &mut SessionMeta) {
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    let mut scanned: u64 = 0;
    let mut is_header = true;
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
        if is_header {
            is_header = false;
            continue;
        }
        meta.entries += 1;
        scanned += n as u64;
        if meta.title.is_none() && scanned <= TITLE_SCAN_BYTES {
            // Parse a plain value so an unrelated event cannot break listing.
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                let event_type = v.pointer("/event/type").and_then(|t| t.as_str());
                let text = match event_type {
                    Some("user_message") => v.pointer("/event/data/text").and_then(|t| t.as_str()),
                    Some("audit") => v
                        .pointer("/event/data/event/text")
                        .filter(|_| {
                            v.pointer("/event/data/event/type").and_then(|t| t.as_str())
                                == Some("user_intent")
                        })
                        .and_then(|t| t.as_str()),
                    _ => None,
                };
                if let Some(text) = text {
                    meta.title = Some(truncate_title(text));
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
    use crate::fs::session_log::{AuditEvent, Event, SessionLog};
    use std::io::Write;

    const FIRST: &str = "018f0000-0000-7000-8000-000000000001";
    const SECOND: &str = "018f0000-0001-7000-8000-000000000002";

    fn id(value: &str) -> SessionId {
        SessionId::parse(value).unwrap()
    }

    #[test]
    fn id_is_uuid_v7() {
        let session = SessionId::new_now().unwrap();
        assert_eq!(
            Uuid::parse_str(&session.to_string())
                .unwrap()
                .get_version_num(),
            7
        );
    }

    #[test]
    fn id_parse_accepts_uuid_v7() {
        assert_eq!(id(FIRST).to_string(), FIRST);
    }

    #[test]
    fn id_parse_rejects_invalid_values() {
        assert!(SessionId::parse("../escape").is_none());
        assert!(SessionId::parse("019cce8a-a2e4-6ce4-9a15-19b8f5f81b55").is_none());
    }

    #[test]
    fn workspace_paths_layout() {
        let ws = WorkspacePaths::new("/tmp/ws");
        let session = id(FIRST);
        assert_eq!(ws.skope_dir(), PathBuf::from("/tmp/ws/.skope"));
        assert_eq!(ws.sessions_dir(), PathBuf::from("/tmp/ws/.skope/sessions"));
        assert_eq!(
            ws.session_dir(&session),
            PathBuf::from(format!("/tmp/ws/.skope/sessions/{FIRST}"))
        );
        assert_eq!(
            ws.session_log_file(&session),
            PathBuf::from(format!("/tmp/ws/.skope/sessions/{FIRST}/session.jsonl"))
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
        // Two valid UUIDv7 sessions plus noise that must be ignored.
        std::fs::create_dir_all(sessions.join(FIRST)).unwrap();
        std::fs::create_dir_all(sessions.join(SECOND)).unwrap();
        std::fs::create_dir_all(sessions.join("not-a-session")).unwrap();
        std::fs::write(sessions.join("018f0000-0002-7000-8000-000000000003"), b"x").unwrap();

        let ids: Vec<String> = ws
            .list_sessions()
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(ids, vec![SECOND.to_string(), FIRST.to_string(),]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn list_session_meta_counts_titles_and_tolerates_damage() {
        let base = std::env::temp_dir().join(format!("skope-meta-{}", ulid::Ulid::new()));
        let ws = WorkspacePaths::new(&base);

        // Session with a title, noise lines before the user_intent, and a
        // malformed line that must be counted but not parsed.
        let a = id(FIRST);
        std::fs::create_dir_all(ws.session_dir(&a)).unwrap();
        let mut log = SessionLog::create(ws.session_log_file(&a), a).unwrap();
        for event in [
            AuditEvent::AutonomyChanged {
                from: "L2".into(),
                to: "L3".into(),
            },
            AuditEvent::UserIntent {
                text: "clean   the\nchurn dataset".into(),
            },
            AuditEvent::AgentText { text: "ok".into() },
        ] {
            log.append(Event::Audit {
                execution_id: None,
                event,
            })
            .unwrap();
        }
        drop(log);
        std::fs::OpenOptions::new()
            .append(true)
            .open(ws.session_log_file(&a))
            .unwrap()
            .write_all(b"not-json\n")
            .unwrap();

        // Session directory without a journal yet.
        let b = id(SECOND);
        std::fs::create_dir_all(ws.session_dir(&b)).unwrap();

        let metas = ws.list_session_meta().unwrap();
        assert_eq!(metas.len(), 2);
        // The active session sorts first; the journal-less one sorts last.
        assert_eq!(metas[0].id, FIRST);
        assert_eq!(metas[0].entries, 4, "blank line skipped, garbage counted");
        assert!(metas[0].last_active.is_some());
        assert_eq!(metas[0].title.as_deref(), Some("clean the churn dataset"));

        assert_eq!(metas[1].id, SECOND);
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
        let old = id(FIRST);
        let new = id(SECOND);
        for id in [&old, &new] {
            std::fs::create_dir_all(ws.session_dir(id)).unwrap();
            SessionLog::create(ws.session_log_file(id), *id).unwrap();
        }
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(ws.session_log_file(&new))
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();

        let ids: Vec<String> = ws
            .list_session_meta()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![FIRST.to_string(), SECOND.to_string(),]);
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
        let session = SessionId::new_now().unwrap();
        let rendered = session.to_string();
        assert_eq!(rendered.len(), 36);
        assert_eq!(rendered.bytes().filter(|byte| *byte == b'-').count(), 4);
        assert_eq!(Uuid::parse_str(&rendered).unwrap().get_version_num(), 7);
    }
}
