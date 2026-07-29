//! TUI application state and reducer.
//!
//! Pure data + a pure `apply` function so the reducer is unit-testable
//! without crossterm or a real WS. The `app` module wires this to live
//! events and key presses.

use std::collections::HashMap;

use crate::fs::journal::{Entry, EntryKind, PermissionDecisionKind};
use crate::fs::session::SessionMeta;
use crate::transport::proto::Event;

/// Top-level UI mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Send the buffer as `Op::AgentRun { prompt }`.
    #[default]
    Ask,
    /// Send the buffer as `Op::CellRun { language: "python", code }`.
    Code,
}

impl Mode {
    pub fn toggled(self) -> Self {
        match self {
            Mode::Ask => Mode::Code,
            Mode::Code => Mode::Ask,
        }
    }

    pub fn prompt(self) -> &'static str {
        match self {
            Mode::Ask => "ask> ",
            Mode::Code => "code> ",
        }
    }
}

/// A pending permission card. The daemon only ever has one in flight at
/// a time, so a single `Option` is enough.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPermission {
    pub request_id: String,
    pub tool: String,
    pub scope: String,
    pub rationale: Option<String>,
    /// True for plan approvals (`plan.create` / `plan.finish`): the TUI
    /// shows the full-plan overlay with `[a]pprove [d]eny [e]dit`.
    pub plan: bool,
    /// Raw `plan.md` markdown to seed `$EDITOR` on edit.
    pub plan_markdown: Option<String>,
}

/// A centered plan window drawn over the whole TUI. Either an approval
/// (when `request_id` is set: shows Approve / Deny / Edit) or a read-only
/// viewer opened via `/plan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanOverlay {
    /// The pending approval this overlay decides, or `None` for a viewer.
    pub request_id: Option<String>,
    /// Raw plan markdown shown in the window (refreshed on edits).
    pub markdown: String,
    /// Vertical scroll offset within the window body.
    pub scroll: usize,
}

/// A centered session-picker window (opened via `/sessions`). Mirrors the
/// `PlanOverlay` overlay pattern: an `Option` on `App`, a key-capture
/// branch in `input::dispatch`, and a pure renderer in `render`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionPicker {
    /// Sessions most-recently-active first, as delivered by
    /// `Event::SessionList`.
    pub sessions: Vec<SessionMeta>,
    /// Highlighted row.
    pub selected: usize,
    /// True until the `Event::SessionList` reply arrives.
    pub loading: bool,
}

/// An armed destructive confirmation awaiting the next keypress (footer
/// `y/N` prompt), mirroring the double-Ctrl-C-to-quit pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingConfirm {
    /// `/reset` — `y` fires `Op::KernelReset`, anything else cancels.
    KernelReset,
}

/// Outcome of resolving a `/session <query>` against the session list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionQueryResult {
    /// Exactly one match — switch to this id.
    One(String),
    /// No session matched the query.
    None,
    /// More than one session matched (ambiguous).
    Many(usize),
}

/// Resolve a `/session <query>` against the known sessions by
/// case-insensitive substring (subsumes prefix and slug matching). An
/// exact id match wins outright even if it is also a substring of others.
pub fn resolve_session_query(sessions: &[SessionMeta], query: &str) -> SessionQueryResult {
    let q = query.to_lowercase();
    if let Some(exact) = sessions.iter().find(|m| m.id.to_lowercase() == q) {
        return SessionQueryResult::One(exact.id.clone());
    }
    let matches: Vec<&SessionMeta> = sessions
        .iter()
        .filter(|m| m.id.to_lowercase().contains(&q))
        .collect();
    match matches.as_slice() {
        [] => SessionQueryResult::None,
        [one] => SessionQueryResult::One(one.id.clone()),
        many => SessionQueryResult::Many(many.len()),
    }
}

/// Snapshot of session state we mirror locally for the status line and
/// `/plan`, `/backlog`, `/status` slash commands.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub session_id: String,
    pub pid: u32,
    pub version: String,
    pub autonomy: String, // "L2" | "L3"
    pub plan: Option<crate::plans::Plan>,
    pub backlog: Option<crate::backlog::Backlog>,
    pub agent_running: bool,
    pub cell_running: bool,
    pub footer_note: Option<String>,
    /// Set when the agent provider is unavailable (no credentials, or the
    /// startup probe failed). Surfaced as a persistent red banner above the
    /// composer and an indicator in the status line, so a `/run` attempt
    /// never silently no-ops.
    pub agent_disabled: Option<String>,
    /// Transient yellow notice (provider rate/usage limit). Unlike
    /// `agent_disabled` the agent is still configured — the user may
    /// switch model or wait for the reset. Cleared on the next prompt.
    pub agent_notice: Option<String>,
    /// Latest prompt occupancy and rollover policy from the daemon.
    pub context: crate::agent::reducer::ContextStatus,
}

/// In-memory state for the TUI.
pub struct App {
    pub snapshot: Snapshot,
    pub entries: Vec<Entry>,
    /// Last seen entry id. Tracked for potential resume; the auto-reconnect
    /// path re-subscribes `from: None` and relies on `seen_entry_ids` to
    /// dedupe the replay overlap (robust across a session change too).
    pub last_entry_id: Option<String>,
    /// Live agent streaming buffer (accumulates `agent_token` deltas
    /// until the matching `agent_text` arrives).
    pub streaming_agent: Option<String>,
    /// cell_id → accumulated stdout (live stream).
    pub cell_stdout: HashMap<String, String>,
    pub cell_stderr: HashMap<String, String>,
    /// IDs of cells we know are still running (started but not exec'd).
    pub running_cells: Vec<String>,
    /// IDs of scripts we know are still running (started but not exec'd).
    /// Kept separate from `running_cells` so the live-cell renderer never
    /// tries to draw a (nonexistent) streaming card for a script id.
    pub running_scripts: Vec<String>,
    /// Reasoning entries the user explicitly expanded via `/show <id>`.
    pub expanded: std::collections::HashSet<String>,
    /// Single pending permission card.
    pub pending_permission: Option<PendingPermission>,
    /// Centered plan window (approval or viewer), drawn over everything.
    pub plan_overlay: Option<PlanOverlay>,
    /// Centered session picker (opened via `/sessions`), drawn over
    /// everything (plan overlay wins if both are somehow open).
    pub session_picker: Option<SessionPicker>,
    /// Set by `/session <query>`: resolved when the next `SessionList`
    /// reply arrives, then switched to (or a footer note on miss/ambiguity).
    pub pending_session_query: Option<String>,
    /// Armed destructive confirm (footer `y/N`), e.g. `/reset`.
    pub confirm: Option<PendingConfirm>,
    /// Set when the user pressed Edit: the event loop opens `$EDITOR`
    /// outside the input-stream poll (so stdin can be handed to the
    /// editor). `(request_id, seed_markdown)`.
    pub pending_editor: Option<(String, String)>,
    /// User input.
    pub composer: Composer,
    /// Vertical scroll offset from the live tail. `0` = tail.
    pub scroll_offset: usize,
    /// Track Ctrl-C double-press for quit confirmation.
    pub last_ctrl_c_at: Option<std::time::Instant>,
    /// True once the user has asked to quit; the event loop reads it.
    pub should_quit: bool,
    /// Set by Ctrl-L: the next `paint` does a full `Clear(All)` to recover
    /// from terminal corruption by stray background output.
    pub force_clear: bool,
    /// True until the initial `Subscribed` event arrives (so the
    /// status bar can show `replaying…`).
    pub replaying: bool,
    /// Entry ids already applied. Subscribe replays the journal and the
    /// broadcast redelivers anything appended in between, so the same
    /// entry can arrive twice; without dedupe the transcript shows
    /// duplicate rows and `running_cells` double-pushes.
    pub seen_entry_ids: std::collections::HashSet<String>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            snapshot: Snapshot::default(),
            entries: Vec::new(),
            last_entry_id: None,
            streaming_agent: None,
            cell_stdout: HashMap::new(),
            cell_stderr: HashMap::new(),
            running_cells: Vec::new(),
            running_scripts: Vec::new(),
            expanded: Default::default(),
            pending_permission: None,
            plan_overlay: None,
            session_picker: None,
            pending_session_query: None,
            confirm: None,
            pending_editor: None,
            composer: Composer::default(),
            scroll_offset: 0,
            last_ctrl_c_at: None,
            should_quit: false,
            force_clear: false,
            replaying: true,
            seen_entry_ids: Default::default(),
        }
    }
}

/// Composer (the input line).
#[derive(Debug, Clone, Default)]
pub struct Composer {
    pub mode: Mode,
    pub buffer: String,
    /// Caret position in characters (not bytes) within `buffer`.
    pub cursor: usize,
}

impl Composer {
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn insert(&mut self, ch: char) {
        let byte_idx = self
            .buffer
            .char_indices()
            .nth(self.cursor)
            .map(|(i, _)| i)
            .unwrap_or(self.buffer.len());
        self.buffer.insert(byte_idx, ch);
        self.cursor += 1;
    }

    #[cfg(test)]
    pub fn insert_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.insert(ch);
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.cursor - 1;
        let Some((start, ch)) = self.buffer.char_indices().nth(prev) else {
            // cursor desynced from buffer; nothing safe to remove.
            return;
        };
        let end = start + ch.len_utf8();
        self.buffer.replace_range(start..end, "");
        self.cursor = prev;
    }

    pub fn delete(&mut self) {
        let chars: Vec<(usize, char)> = self.buffer.char_indices().collect();
        if self.cursor >= chars.len() {
            return;
        }
        let (start, ch) = chars[self.cursor];
        let end = start + ch.len_utf8();
        self.buffer.replace_range(start..end, "");
    }

    pub fn move_left(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
        }
    }

    pub fn move_right(&mut self) {
        let len = self.buffer.chars().count();
        if self.cursor < len {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
        self.cursor = 0;
    }

    pub fn take(&mut self) -> String {
        let out = std::mem::take(&mut self.buffer);
        self.cursor = 0;
        out
    }
}

/// Apply a server event to the state.
///
/// Returns `true` if the change should trigger an immediate repaint.
pub fn apply_event(app: &mut App, event: &Event) -> bool {
    match event {
        Event::Welcome {
            session_id,
            pid,
            version,
            plan,
            backlog,
            context,
            ..
        } => {
            // If we reconnected onto a *different* session than we were
            // showing (daemon switched or restarted with a fresh session
            // while we were away), wipe the stale transcript first — the
            // subscribe replay that follows repaints the new session.
            if !app.snapshot.session_id.is_empty() && app.snapshot.session_id != *session_id {
                app.reset_for_session(session_id);
            }
            app.snapshot.session_id = session_id.clone();
            app.snapshot.pid = *pid;
            app.snapshot.version = version.clone();
            app.snapshot.plan = plan.clone();
            app.snapshot.backlog = backlog.clone();
            app.snapshot.context = context.clone();
        }
        Event::Subscribed { .. } => {
            app.replaying = false;
        }
        Event::JournalEntry { entry } => {
            apply_entry(app, entry);
            app.last_entry_id = Some(entry.id.clone());
        }
        Event::Pong => {}
        Event::Status {
            pid,
            uptime_ms,
            clients,
            entries_in_session,
            context,
            ..
        } => {
            let secs = uptime_ms / 1000;
            let uptime = if secs >= 3600 {
                format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
            } else if secs >= 60 {
                format!("{}m{}s", secs / 60, secs % 60)
            } else {
                format!("{secs}s")
            };
            app.snapshot.footer_note = Some(format!(
                "status: pid {pid} · up {uptime} · {clients} client(s) · {entries_in_session} entries"
            ));
            app.snapshot.context = context.clone();
        }
        Event::Error { message, op } => {
            let label = match op {
                Some(o) => format!("error ({o}): {message}"),
                None => format!("error: {message}"),
            };
            app.snapshot.footer_note = Some(label);
        }
        Event::CellStdout { cell_id, chunk } => {
            app.cell_stdout
                .entry(cell_id.clone())
                .or_default()
                .push_str(chunk);
        }
        Event::CellStderr { cell_id, chunk } => {
            app.cell_stderr
                .entry(cell_id.clone())
                .or_default()
                .push_str(chunk);
        }
        Event::ScriptStdout { .. } | Event::ScriptStderr { .. } => {
            // Matches web: ignored.
        }
        Event::AgentToken { delta } => {
            app.streaming_agent
                .get_or_insert_with(String::new)
                .push_str(delta);
        }
        Event::ContextStatus { context } => {
            app.snapshot.context = context.clone();
        }
        Event::AgentProviderRequest { .. } | Event::AgentProviderResponse { .. } => {
            // Debug-only on web; ignored in v0 TUI.
        }
        Event::PermissionPending {
            request_id,
            tool,
            scope,
            rationale,
            plan,
            plan_markdown,
        } => {
            app.pending_permission = Some(PendingPermission {
                request_id: request_id.clone(),
                tool: tool.clone(),
                scope: scope.clone(),
                rationale: rationale.clone(),
                plan: *plan,
                plan_markdown: plan_markdown.clone(),
            });
            // Plan approvals open the centered window instead of relying on
            // the inline card for the decision.
            if *plan {
                app.plan_overlay = Some(PlanOverlay {
                    request_id: Some(request_id.clone()),
                    markdown: plan_markdown.clone().unwrap_or_default(),
                    scroll: 0,
                });
            }
        }
        Event::PermissionResolved { request_id, .. } => {
            if app
                .pending_permission
                .as_ref()
                .map(|p| &p.request_id == request_id)
                .unwrap_or(false)
            {
                app.pending_permission = None;
            }
            // Close the approval window if this resolves it.
            if app
                .plan_overlay
                .as_ref()
                .and_then(|o| o.request_id.as_ref())
                .map(|id| id == request_id)
                .unwrap_or(false)
            {
                app.plan_overlay = None;
            }
        }
        Event::AutonomyChanged { level } => {
            app.snapshot.autonomy = level.clone();
        }
        Event::PlanUpdated { plan, .. } => {
            app.snapshot.plan = Some(plan.clone());
            // If an approval window is open, refresh its body so a user
            // edit shows up immediately (the approval stays pending).
            if let Some(o) = app.plan_overlay.as_mut() {
                if o.request_id.is_some() {
                    o.markdown = crate::plans::render(plan);
                }
            }
        }
        Event::BacklogUpdated { backlog, .. } => {
            app.snapshot.backlog = Some(backlog.clone());
        }
        Event::AgentProviderStatus {
            disabled, error, ..
        } => {
            // Show the "agent disabled" hint only when the daemon actually
            // nulled the provider (no creds at boot or a Permanent probe
            // error). Transient probe failures leave `disabled=false` —
            // the provider is still alive, `AgentRun` still works, and we
            // don't want a misleading red banner. Daemon owns the
            // user-facing text via `core::AGENT_DISABLED_HINT`.
            app.snapshot.agent_disabled = if *disabled {
                Some(error.clone().unwrap_or_else(|| "agent disabled".into()))
            } else {
                None
            };
        }
        Event::AgentRateLimited { message, .. } => {
            // The journal Error entry carries the transcript card; this
            // notice keeps the condition visible above the composer
            // until the user tries again.
            app.snapshot.agent_notice = Some(message.clone());
        }
        Event::AgentTurnBudgetReset { .. } | Event::AgentTurnBudgetExhausted { .. } => {
            // Surfaced via the corresponding journal entry; nothing
            // extra to do at the ephemeral-event level.
        }
        Event::Lagged { stream, skipped } => {
            // Server told us our broadcast lagged. The journal stays
            // authoritative; surface a footer note so the user knows
            // the live view may be ahead/behind. A future client can
            // re-Subscribe with `from: last_entry_id` to catch up.
            app.snapshot.footer_note = Some(format!("[lagged on {stream} ({skipped} skipped)]"));
        }
        Event::SessionList { sessions, .. } => {
            // Fill an open picker. The `/session <query>` flow resolves the
            // list in the event loop (it needs to *send* a switch), so when
            // no picker is open this is a no-op here.
            if let Some(picker) = app.session_picker.as_mut() {
                picker.sessions = sessions.clone();
                picker.loading = false;
                picker.selected = sessions
                    .iter()
                    .position(|m| m.id == app.snapshot.session_id)
                    .unwrap_or(0);
            }
        }
        Event::SessionChanged { session_id } => {
            app.reset_for_session(session_id);
        }
    }
    true
}

fn apply_entry(app: &mut App, entry: &Entry) {
    // Replay + broadcast can deliver the same entry twice; apply once.
    if !app.seen_entry_ids.insert(entry.id.clone()) {
        return;
    }
    match &entry.kind {
        EntryKind::AgentText { .. } => {
            // The streamed agent text is now finalized; drop the live
            // placeholder.
            app.streaming_agent = None;
        }
        EntryKind::CellStarted { cell_id, .. } => {
            app.snapshot.cell_running = true;
            app.running_cells.push(cell_id.clone());
        }
        EntryKind::CellExec { cell_id, .. } | EntryKind::CellAborted { cell_id, .. } => {
            app.running_cells.retain(|c| c != cell_id);
            app.snapshot.cell_running =
                !app.running_cells.is_empty() || !app.running_scripts.is_empty();
            app.cell_stdout.remove(cell_id);
            app.cell_stderr.remove(cell_id);
        }
        EntryKind::ScriptStarted { script_id, .. } => {
            app.snapshot.cell_running = true;
            app.running_scripts.push(script_id.clone());
        }
        EntryKind::ScriptExec { script_id, .. } | EntryKind::ScriptAborted { script_id, .. } => {
            app.running_scripts.retain(|s| s != script_id);
            app.snapshot.cell_running =
                !app.running_cells.is_empty() || !app.running_scripts.is_empty();
        }
        EntryKind::PermissionDecision { decision, .. } => {
            // Belt-and-suspenders: a synchronous reading of the journal
            // (no `permission_resolved` event seen yet) still clears the
            // card.
            if app.pending_permission.is_some() {
                app.pending_permission = None;
            }
            let _ = decision;
        }
        EntryKind::AutonomyChanged { to, .. } => {
            app.snapshot.autonomy = to.clone();
        }
        EntryKind::UserIntent { .. } => {
            // Submitting a prompt resets agent_running flag soon after
            // through `agent_turn`; nothing to do at submit-receipt time.
        }
        EntryKind::AgentTurn { .. } => {
            app.snapshot.agent_running = false;
        }
        // A run can also end without an AgentTurn: a failed journal
        // append aborts the loop and the daemon journals an agent-sourced
        // Error instead. Without this the status line shows
        // "agent: running" until the next run.
        EntryKind::Error { source, .. } if source.as_deref() == Some("agent") => {
            app.snapshot.agent_running = false;
        }
        EntryKind::TurnBudgetExhausted { .. } => {
            app.snapshot.agent_running = false;
        }
        EntryKind::KernelRestarted { .. } => {
            // A fresh kernel killed any in-flight cell. Clear running-cell
            // state and live buffers so the transcript doesn't keep drawing
            // a phantom streaming card (defensive — the daemon also journals
            // cell_aborted for an interrupted cell).
            app.running_cells.clear();
            app.running_scripts.clear();
            app.cell_stdout.clear();
            app.cell_stderr.clear();
            app.snapshot.cell_running = false;
        }
        _ => {}
    }
    app.entries.push(entry.clone());
}

/// Helpers for the input layer.
impl App {
    /// Mark that the agent run we initiated should now be considered
    /// in-flight (until an `agent_turn` entry says otherwise).
    pub fn mark_agent_started(&mut self) {
        self.snapshot.agent_running = true;
        // A new prompt is the user saying "try again" — drop any
        // rate-limit notice from the previous run.
        self.snapshot.agent_notice = None;
    }

    pub fn mark_cell_started(&mut self) {
        self.snapshot.cell_running = true;
    }

    /// Reset all transcript-derived state for a session switch. The event
    /// loop follows this with a fresh `hello` + `subscribe`, so the new
    /// session's journal repaints from scratch. Deliberately keeps the
    /// composer draft, mode, and autonomy (replay corrects autonomy), and
    /// the daemon-level agent-disabled/notice banners.
    pub fn reset_for_session(&mut self, session_id: &str) {
        self.entries.clear();
        self.seen_entry_ids.clear();
        self.last_entry_id = None;
        self.streaming_agent = None;
        self.cell_stdout.clear();
        self.cell_stderr.clear();
        self.running_cells.clear();
        self.running_scripts.clear();
        self.expanded.clear();
        self.pending_permission = None;
        self.plan_overlay = None;
        self.session_picker = None;
        self.pending_session_query = None;
        self.confirm = None;
        self.pending_editor = None;
        self.scroll_offset = 0;
        self.snapshot.plan = None;
        self.snapshot.backlog = None;
        self.snapshot.agent_running = false;
        self.snapshot.cell_running = false;
        self.snapshot.session_id = session_id.to_string();
        self.replaying = true;
        self.snapshot.footer_note = Some(format!(
            "switched to {}",
            crate::tui::render::session_label(session_id)
        ));
    }

    /// Pretty-print the pending permission decision shorthand.
    pub fn decision_label(d: PermissionDecisionKind) -> &'static str {
        match d {
            PermissionDecisionKind::AllowOnce => "allow_once",
            PermissionDecisionKind::AllowSession => "allow_session",
            PermissionDecisionKind::AllowAlways => "allow_always",
            PermissionDecisionKind::Deny => "deny",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::journal::{Entry, EntryKind};

    fn entry(kind: EntryKind) -> Entry {
        Entry::new(kind).unwrap()
    }

    #[test]
    fn welcome_populates_snapshot() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::Welcome {
                session_id: "S".into(),
                pid: 42,
                version: "0.0.1".into(),
                plan: None,
                plan_warnings: Vec::new(),
                backlog: None,
                backlog_warnings: Vec::new(),
                context: crate::agent::reducer::ContextStatus::default(),
            },
        );
        assert_eq!(app.snapshot.session_id, "S");
        assert_eq!(app.snapshot.pid, 42);
        assert!(app.replaying);

        apply_event(
            &mut app,
            &Event::Subscribed {
                from: None,
                replayed: 0,
            },
        );
        assert!(!app.replaying);
    }

    #[test]
    fn streaming_agent_accumulates_then_clears_on_agent_text() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::AgentToken {
                delta: "hel".into(),
            },
        );
        apply_event(&mut app, &Event::AgentToken { delta: "lo".into() });
        assert_eq!(app.streaming_agent.as_deref(), Some("hello"));
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::AgentText {
                    text: "hello".into(),
                })),
            },
        );
        assert!(app.streaming_agent.is_none());
    }

    #[test]
    fn pending_permission_set_and_cleared() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::PermissionPending {
                request_id: "r1".into(),
                tool: "files.write".into(),
                scope: "workspace".into(),
                rationale: None,
                plan: false,
                plan_markdown: None,
            },
        );
        assert!(app.pending_permission.is_some());
        assert!(
            app.plan_overlay.is_none(),
            "non-plan should not open window"
        );
        apply_event(
            &mut app,
            &Event::PermissionResolved {
                request_id: "r1".into(),
                decision: PermissionDecisionKind::AllowOnce,
            },
        );
        assert!(app.pending_permission.is_none());
    }

    #[test]
    fn plan_pending_opens_window_and_resolve_closes_it() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::PermissionPending {
                request_id: "p1".into(),
                tool: "plan.create".into(),
                scope: "goal".into(),
                rationale: None,
                plan: true,
                plan_markdown: Some("# Plan\n".into()),
            },
        );
        let o = app.plan_overlay.as_ref().expect("window opened");
        assert_eq!(o.request_id.as_deref(), Some("p1"));
        assert_eq!(o.markdown, "# Plan\n");

        apply_event(
            &mut app,
            &Event::PermissionResolved {
                request_id: "p1".into(),
                decision: PermissionDecisionKind::AllowOnce,
            },
        );
        assert!(app.plan_overlay.is_none());
    }

    #[test]
    fn cell_lifecycle_clears_streams() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::CellStarted {
                    cell_id: "c1".into(),
                    language: "python".into(),
                    code: "1+1".into(),
                })),
            },
        );
        assert!(app.snapshot.cell_running);
        apply_event(
            &mut app,
            &Event::CellStdout {
                cell_id: "c1".into(),
                chunk: "2\n".into(),
            },
        );
        assert_eq!(app.cell_stdout.get("c1").map(|s| s.as_str()), Some("2\n"));

        // CellAborted clears too.
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::CellAborted {
                    cell_id: "c1".into(),
                    reason: "user".into(),
                })),
            },
        );
        assert!(!app.snapshot.cell_running);
        assert!(!app.cell_stdout.contains_key("c1"));
    }

    #[test]
    fn script_lifecycle_drives_cell_running() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::ScriptStarted {
                    script_id: "s1".into(),
                    path: "experiments/train.py".into(),
                    args: Vec::new(),
                })),
            },
        );
        assert!(app.snapshot.cell_running, "script start lights cell status");
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::ScriptAborted {
                    script_id: "s1".into(),
                    reason: "user".into(),
                })),
            },
        );
        assert!(!app.snapshot.cell_running, "script end clears cell status");
    }

    #[test]
    fn duplicate_entries_are_applied_once() {
        // Subscribe replays the journal and the broadcast can redeliver
        // an entry appended in between; the reducer must dedupe by id.
        let mut app = App::default();
        let e = entry(EntryKind::CellStarted {
            cell_id: "c1".into(),
            language: "python".into(),
            code: "1+1".into(),
        });
        let ev = Event::JournalEntry { entry: Box::new(e) };
        apply_event(&mut app, &ev);
        apply_event(&mut app, &ev);
        assert_eq!(app.entries.len(), 1, "duplicate transcript row");
        assert_eq!(app.running_cells.len(), 1, "double-pushed running cell");
    }

    #[test]
    fn agent_sourced_error_clears_agent_running() {
        let mut app = App::default();
        app.mark_agent_started();
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::Error {
                    message: "agent run failed: boom".into(),
                    source: Some("agent".into()),
                })),
            },
        );
        assert!(!app.snapshot.agent_running, "stuck on agent: running");

        // Non-agent errors must not clear the flag.
        app.mark_agent_started();
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::Error {
                    message: "kernel hiccup".into(),
                    source: Some("kernel".into()),
                })),
            },
        );
        assert!(app.snapshot.agent_running);
    }

    #[test]
    fn composer_basic_editing() {
        let mut c = Composer::default();
        c.insert_str("hello");
        assert_eq!(c.buffer, "hello");
        assert_eq!(c.cursor, 5);
        c.move_left();
        c.backspace(); // delete the 'l' before the 'o'
        assert_eq!(c.buffer, "helo");
        c.move_home();
        c.delete(); // delete 'h'
        c.insert('H');
        assert_eq!(c.buffer, "Helo");
        let taken = c.take();
        assert_eq!(taken, "Helo");
        assert!(c.is_empty());
    }

    fn meta(id: &str, title: Option<&str>) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            last_active: None,
            entries: 0,
            title: title.map(|s| s.into()),
        }
    }

    #[test]
    fn session_list_fills_open_picker_and_marks_current() {
        let mut app = App::default();
        app.snapshot.session_id = "2026-06-09-090000-bright-fox".into();
        app.session_picker = Some(SessionPicker {
            sessions: Vec::new(),
            selected: 0,
            loading: true,
        });
        apply_event(
            &mut app,
            &Event::SessionList {
                current: "2026-06-09-090000-bright-fox".into(),
                sessions: vec![
                    meta("2026-06-10-100000-calm-river", Some("new")),
                    meta("2026-06-09-090000-bright-fox", Some("old")),
                ],
            },
        );
        let p = app.session_picker.as_ref().unwrap();
        assert!(!p.loading);
        assert_eq!(p.sessions.len(), 2);
        // selected points at the active session (index 1).
        assert_eq!(p.selected, 1);
    }

    #[test]
    fn session_list_with_picker_closed_is_noop() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::SessionList {
                current: "x".into(),
                sessions: vec![meta("2026-06-10-100000-calm-river", None)],
            },
        );
        assert!(app.session_picker.is_none());
    }

    #[test]
    fn session_changed_clears_transcript_streams_and_pending() {
        let mut app = App::default();
        // Seed a bunch of state that a switch must wipe.
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::CellStarted {
                    cell_id: "c1".into(),
                    language: "python".into(),
                    code: "1+1".into(),
                })),
            },
        );
        app.streaming_agent = Some("partial".into());
        app.pending_permission = Some(PendingPermission {
            request_id: "r1".into(),
            tool: "x".into(),
            scope: "y".into(),
            rationale: None,
            plan: false,
            plan_markdown: None,
        });
        app.scroll_offset = 9;

        apply_event(
            &mut app,
            &Event::SessionChanged {
                session_id: "2026-06-10-100000-calm-river".into(),
            },
        );
        assert!(app.entries.is_empty());
        assert!(app.seen_entry_ids.is_empty());
        assert!(app.running_cells.is_empty());
        assert!(app.streaming_agent.is_none());
        assert!(app.pending_permission.is_none());
        assert_eq!(app.scroll_offset, 0);
        assert!(app.replaying);
        assert_eq!(app.snapshot.session_id, "2026-06-10-100000-calm-river");
    }

    #[test]
    fn kernel_restarted_clears_running_cells() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::CellStarted {
                    cell_id: "c1".into(),
                    language: "python".into(),
                    code: "x=1".into(),
                })),
            },
        );
        assert!(app.snapshot.cell_running);
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::KernelRestarted {
                    reason: crate::fs::journal::KernelRestartReason::UserRequested,
                    old_pid: Some(1),
                    new_pid: 2,
                })),
            },
        );
        assert!(!app.snapshot.cell_running);
        assert!(app.running_cells.is_empty());
    }

    #[test]
    fn status_event_renders_footer_note() {
        let mut app = App::default();
        apply_event(
            &mut app,
            &Event::Status {
                pid: 4242,
                session_id: "s".into(),
                uptime_ms: 125_000,
                clients: 2,
                entries_in_session: 17,
                context: crate::agent::reducer::ContextStatus::default(),
            },
        );
        let note = app
            .snapshot
            .footer_note
            .expect("status renders a footer note");
        assert!(note.contains("pid 4242"), "{note}");
        assert!(note.contains("2m5s"), "{note}");
        assert!(note.contains("2 client"), "{note}");
        assert!(note.contains("17 entries"), "{note}");
    }

    #[test]
    fn welcome_with_changed_session_resets_transcript() {
        let mut app = App::default();
        // First welcome establishes the session.
        apply_event(
            &mut app,
            &Event::Welcome {
                session_id: "2026-06-09-090000-bright-fox".into(),
                pid: 1,
                version: "v".into(),
                plan: None,
                plan_warnings: Vec::new(),
                backlog: None,
                backlog_warnings: Vec::new(),
                context: crate::agent::reducer::ContextStatus::default(),
            },
        );
        // Some transcript accrues.
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(entry(EntryKind::AgentText { text: "hi".into() })),
            },
        );
        assert_eq!(app.entries.len(), 1);
        // A reconnect Welcome with a *different* session wipes the transcript.
        apply_event(
            &mut app,
            &Event::Welcome {
                session_id: "2026-06-10-100000-calm-river".into(),
                pid: 1,
                version: "v".into(),
                plan: None,
                plan_warnings: Vec::new(),
                backlog: None,
                backlog_warnings: Vec::new(),
                context: crate::agent::reducer::ContextStatus::default(),
            },
        );
        assert!(app.entries.is_empty(), "stale transcript must be cleared");
        assert_eq!(app.snapshot.session_id, "2026-06-10-100000-calm-river");
    }

    #[test]
    fn resolve_session_query_one_none_many() {
        let sessions = vec![
            meta("2026-06-10-100000-calm-river", None),
            meta("2026-06-09-090000-bright-fox", None),
            meta("2026-06-08-080000-calm-ember", None),
        ];
        assert_eq!(
            resolve_session_query(&sessions, "river"),
            SessionQueryResult::One("2026-06-10-100000-calm-river".into())
        );
        assert_eq!(
            resolve_session_query(&sessions, "nope"),
            SessionQueryResult::None
        );
        // "calm" matches two.
        assert_eq!(
            resolve_session_query(&sessions, "calm"),
            SessionQueryResult::Many(2)
        );
        // Exact id wins even though it's also a substring of nothing else.
        assert_eq!(
            resolve_session_query(&sessions, "2026-06-09-090000-bright-fox"),
            SessionQueryResult::One("2026-06-09-090000-bright-fox".into())
        );
    }

    #[test]
    fn composer_handles_unicode() {
        let mut c = Composer::default();
        c.insert_str("héllo");
        assert_eq!(c.buffer.chars().count(), 5);
        c.move_home();
        c.move_right(); // after 'h'
        c.delete(); // remove 'é'
        assert_eq!(c.buffer, "hllo");
    }
}
