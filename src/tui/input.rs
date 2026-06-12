//! Keyboard input handling + slash-command parsing.
//!
//! `dispatch` is a pure function: given the current `App` state and a
//! `KeyEvent`, it returns an `Action` that the app loop interprets.
//! This keeps the event-loop wiring simple and the key-binding rules
//! unit-testable.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::fs::journal::PermissionDecisionKind;
use crate::tui::state::{App, Mode, PendingConfirm};

/// What the event loop should do in response to a key.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Repaint, no other side-effect.
    Repaint,
    /// Do nothing (key ignored).
    None,
    /// Begin clean shutdown.
    Quit,
    /// Send the buffered prompt as `agent_run`.
    SendAgent(String),
    /// Send the buffered code as `cell_run`.
    SendCell(String),
    /// `agent_cancel` + best-effort `cell_cancel`.
    CancelRunning,
    /// Toggle autonomy L2 ⇄ L3 (the app loop knows the new value).
    ToggleAutonomy,
    /// Set autonomy to the given level.
    SetAutonomy(String),
    /// Respond to the current pending permission.
    ApprovePermission(String, PermissionDecisionKind),
    /// Approve a pending plan as-is (`request_id`).
    ApprovePlan(String),
    /// Deny a pending plan (`request_id`).
    DenyPlan(String),
    /// Open `$EDITOR` on the pending plan markdown, then approve with the
    /// edited contents (`request_id`, seed markdown).
    EditPlan(String, String),
    /// Request `Op::Status` from the server.
    RequestStatus,
    /// Expand a previously-collapsed `agent_reasoning` entry in place.
    ShowEntry(String),
    /// Print backlog snapshot to the footer.
    PrintBacklog,
    /// Print `/help` text.
    PrintHelp,
    /// Open the session picker overlay (sends `Op::SessionList`).
    OpenSessionPicker,
    /// Resolve `/session <query>` once the session list arrives.
    ResolveSessionQuery(String),
    /// Switch sessions. `None` creates a fresh session.
    SwitchSession(Option<String>),
    /// Reset the Python kernel (`Op::KernelReset`).
    KernelReset,
    /// Clear the local transcript view (does not touch the journal).
    ClearTranscript,
    /// Force a full redraw (Ctrl-L).
    ForceRedraw,
}

/// Map a key press onto an `Action`. Mutates the composer (insert /
/// backspace / cursor moves) and may flip flags on `App` (mode, etc.).
pub fn dispatch(app: &mut App, key: KeyEvent) -> Action {
    use KeyCode::*;

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let _alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Ctrl-C: cancel running ops, or quit on double-press.
    if ctrl && matches!(key.code, Char('c')) {
        let now = std::time::Instant::now();
        let double = app
            .last_ctrl_c_at
            .map(|t| now.duration_since(t) < std::time::Duration::from_secs(1))
            .unwrap_or(false);
        app.last_ctrl_c_at = Some(now);
        if double {
            return Action::Quit;
        }
        if app.snapshot.agent_running || app.snapshot.cell_running {
            app.snapshot.footer_note = Some("cancelling… press Ctrl-C again to quit".into());
            return Action::CancelRunning;
        }
        app.snapshot.footer_note = Some("press Ctrl-C again to quit".into());
        return Action::Repaint;
    } else {
        // Any other key resets the double-press timer.
        app.last_ctrl_c_at = None;
    }

    // Armed destructive confirm (e.g. /reset). It stays armed until a
    // decisive key: `y` fires the action, `n`/Esc cancels, and any other key
    // is swallowed but leaves the prompt up (so a stray keystroke never
    // aborts the reset nor lands in the composer). Ctrl-C is handled above,
    // so it still cancels/quits even while a confirm is armed.
    if let Some(confirm) = app.confirm {
        match key.code {
            Char('y') | Char('Y') => {
                app.confirm = None;
                return match confirm {
                    PendingConfirm::KernelReset => Action::KernelReset,
                };
            }
            Char('n') | Char('N') | Esc => {
                app.confirm = None;
                app.snapshot.footer_note = Some("reset cancelled".into());
            }
            _ => {}
        }
        return Action::Repaint;
    }

    // Session picker overlay captures keys (plan overlay, below, wins if
    // both are open — checked after this only because the daemon never
    // opens both at once).
    if let Some(picker) = app.session_picker.as_ref() {
        let len = picker.sessions.len();
        let selected_id = picker.sessions.get(picker.selected).map(|m| m.id.clone());
        match key.code {
            Up | Char('k') => {
                if let Some(p) = app.session_picker.as_mut() {
                    p.selected = p.selected.saturating_sub(1);
                }
                return Action::Repaint;
            }
            Down | Char('j') => {
                if let Some(p) = app.session_picker.as_mut() {
                    if len > 0 {
                        p.selected = (p.selected + 1).min(len - 1);
                    }
                }
                return Action::Repaint;
            }
            Home => {
                if let Some(p) = app.session_picker.as_mut() {
                    p.selected = 0;
                }
                return Action::Repaint;
            }
            End => {
                if let Some(p) = app.session_picker.as_mut() {
                    p.selected = len.saturating_sub(1);
                }
                return Action::Repaint;
            }
            Char('n') => {
                app.session_picker = None;
                return Action::SwitchSession(None);
            }
            Enter => {
                app.session_picker = None;
                return match selected_id {
                    Some(id) if id == app.snapshot.session_id => {
                        app.snapshot.footer_note = Some("already on this session".into());
                        Action::Repaint
                    }
                    Some(id) => Action::SwitchSession(Some(id)),
                    None => Action::Repaint,
                };
            }
            Esc | Char('q') => {
                app.session_picker = None;
                return Action::Repaint;
            }
            _ => return Action::None,
        }
    }

    // Plan window overlay captures keys before anything else (except
    // Ctrl-C handled above). Approve / Deny / Edit + scroll + Esc.
    if let Some(overlay) = app.plan_overlay.as_ref() {
        let req = overlay.request_id.clone();
        match key.code {
            Char('a') => {
                return match req {
                    Some(id) => Action::ApprovePlan(id),
                    None => Action::None,
                };
            }
            Char('d') => {
                return match req {
                    Some(id) => Action::DenyPlan(id),
                    None => Action::None,
                };
            }
            Char('e') => {
                return match req {
                    Some(id) => Action::EditPlan(id, overlay.markdown.clone()),
                    None => Action::None,
                };
            }
            Up => {
                if let Some(o) = app.plan_overlay.as_mut() {
                    o.scroll = o.scroll.saturating_sub(1);
                }
                return Action::Repaint;
            }
            Down => {
                if let Some(o) = app.plan_overlay.as_mut() {
                    o.scroll = o.scroll.saturating_add(1);
                }
                return Action::Repaint;
            }
            PageUp => {
                if let Some(o) = app.plan_overlay.as_mut() {
                    o.scroll = o.scroll.saturating_sub(10);
                }
                return Action::Repaint;
            }
            PageDown => {
                if let Some(o) = app.plan_overlay.as_mut() {
                    o.scroll = o.scroll.saturating_add(10);
                }
                return Action::Repaint;
            }
            Home => {
                if let Some(o) = app.plan_overlay.as_mut() {
                    o.scroll = 0;
                }
                return Action::Repaint;
            }
            End => {
                // Render clamps to max_scroll, so MAX safely jumps to the bottom.
                if let Some(o) = app.plan_overlay.as_mut() {
                    o.scroll = usize::MAX;
                }
                return Action::Repaint;
            }
            Esc => {
                // Viewer closes; a pending approval stays open (decide
                // explicitly with a / d).
                if req.is_none() {
                    app.plan_overlay = None;
                }
                return Action::Repaint;
            }
            _ => return Action::None,
        }
    }

    // Ctrl-D on empty buffer: quit.
    if ctrl && matches!(key.code, Char('d')) {
        if app.composer.is_empty() {
            return Action::Quit;
        }
        // Otherwise: delete-forward.
        app.composer.delete();
        return Action::Repaint;
    }

    // Ctrl-S: force-send (works in any mode, single- or multi-line).
    if ctrl && matches!(key.code, Char('s')) {
        return submit(app);
    }

    // Ctrl-L: force a full redraw (recover from terminal corruption by
    // stray background output).
    if ctrl && matches!(key.code, Char('l')) {
        return Action::ForceRedraw;
    }

    // F2 toggles autonomy; F10 quits.
    match key.code {
        F(2) => return Action::ToggleAutonomy,
        F(10) => return Action::Quit,
        Tab => {
            app.composer.mode = app.composer.mode.toggled();
            return Action::Repaint;
        }
        Esc => {
            if !app.composer.is_empty() {
                app.composer.clear();
                return Action::Repaint;
            }
            return Action::None;
        }
        PageUp => {
            app.scroll_offset = app.scroll_offset.saturating_add(5);
            return Action::Repaint;
        }
        PageDown => {
            app.scroll_offset = app.scroll_offset.saturating_sub(5);
            return Action::Repaint;
        }
        End => {
            app.scroll_offset = 0;
            return Action::Repaint;
        }
        Home => {
            app.composer.move_home();
            return Action::Repaint;
        }
        Left => {
            app.composer.move_left();
            return Action::Repaint;
        }
        Right => {
            app.composer.move_right();
            return Action::Repaint;
        }
        Backspace => {
            app.composer.backspace();
            return Action::Repaint;
        }
        Delete => {
            app.composer.delete();
            return Action::Repaint;
        }
        _ => {}
    }

    // Enter: smart send.
    if matches!(key.code, Enter) {
        // Shift-Enter / Alt-Enter inserts a newline explicitly.
        if shift || _alt {
            app.composer.insert('\n');
            return Action::Repaint;
        }
        // If the buffer already has a newline, this Enter inserts
        // another; user must press Ctrl-S to send.
        if app.composer.buffer.contains('\n') {
            app.composer.insert('\n');
            return Action::Repaint;
        }
        return submit(app);
    }

    // Permission hotkeys: only when buffer is empty AND a permission is
    // pending.
    if app.composer.is_empty() {
        if let (Some(pending), Char(c)) = (app.pending_permission.as_ref(), key.code) {
            let id = pending.request_id.clone();
            if pending.plan {
                // Plan approvals: Approve / Deny / Edit.
                match c {
                    'a' => return Action::ApprovePlan(id),
                    'd' => return Action::DenyPlan(id),
                    'e' => {
                        let md = pending.plan_markdown.clone().unwrap_or_default();
                        return Action::EditPlan(id, md);
                    }
                    _ => {}
                }
            } else {
                let decision = match c {
                    'a' => Some(PermissionDecisionKind::AllowOnce),
                    's' => Some(PermissionDecisionKind::AllowSession),
                    'w' => Some(PermissionDecisionKind::AllowAlways),
                    'd' => Some(PermissionDecisionKind::Deny),
                    _ => None,
                };
                if let Some(d) = decision {
                    return Action::ApprovePermission(id, d);
                }
            }
        }
    }

    // Plain character → insert into the composer.
    if let Char(c) = key.code {
        // Ignore stray control combos we didn't recognize.
        if ctrl {
            return Action::None;
        }
        app.composer.insert(c);
        return Action::Repaint;
    }

    Action::None
}

/// Submit the composer buffer (Enter on single-line, or Ctrl-S always).
/// Returns the corresponding `Action`.
fn submit(app: &mut App) -> Action {
    let buf = app.composer.take();
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return Action::None;
    }

    // Slash-commands.
    if let Some(rest) = trimmed.strip_prefix('/') {
        return parse_slash(app, rest);
    }

    match app.composer.mode {
        Mode::Ask => Action::SendAgent(trimmed.to_string()),
        Mode::Code => Action::SendCell(buf), // preserve original whitespace
    }
}

fn parse_slash(app: &mut App, rest: &str) -> Action {
    let mut it = rest.split_whitespace();
    let cmd = match it.next() {
        Some(c) => c,
        None => return Action::None,
    };
    match cmd {
        "quit" | "q" | "exit" => Action::Quit,
        "help" | "h" => Action::PrintHelp,
        "status" => Action::RequestStatus,
        "plan" => {
            // Open a read-only plan window from the cached plan snapshot.
            match &app.snapshot.plan {
                Some(p) if !p.goal.is_empty() || !p.steps.is_empty() => {
                    app.plan_overlay = Some(crate::tui::state::PlanOverlay {
                        request_id: None,
                        markdown: crate::plans::render(p),
                        scroll: 0,
                    });
                    Action::Repaint
                }
                _ => note(app, "no plan yet"),
            }
        }
        "backlog" => Action::PrintBacklog,
        "sessions" => Action::OpenSessionPicker,
        "session" => match it.next() {
            Some(q) => Action::ResolveSessionQuery(q.to_string()),
            None => Action::OpenSessionPicker,
        },
        "new" => Action::SwitchSession(None),
        "reset" => {
            app.confirm = Some(PendingConfirm::KernelReset);
            note(
                app,
                "reset kernel? in-memory python state will be lost — [y/n]",
            )
        }
        "clear" => Action::ClearTranscript,
        "auto" => match it.next() {
            Some(level @ ("L2" | "L3")) => Action::SetAutonomy(level.to_string()),
            _ => note(app, "usage: /auto L2|L3"),
        },
        "cancel" => match it.next() {
            Some("agent") | Some("cell") | None => Action::CancelRunning,
            Some(other) => note(app, &format!("unknown cancel target: {other}")),
        },
        "show" => match it.next() {
            Some(id) => {
                // Match by short prefix too: find the journal entry id
                // that contains this string.
                if let Some(found) = app
                    .entries
                    .iter()
                    .find(|e| e.id.contains(id))
                    .map(|e| e.id.clone())
                {
                    app.expanded.insert(found.clone());
                    Action::ShowEntry(found)
                } else {
                    note(app, &format!("no entry matches `{id}`"))
                }
            }
            None => note(app, "usage: /show <entry_id>"),
        },
        "allow" => parse_allow(app, &mut it),
        "deny" => {
            let id = match it.next() {
                Some(s) => s.to_string(),
                None => return note(app, "usage: /deny <request_id>"),
            };
            Action::ApprovePermission(id, PermissionDecisionKind::Deny)
        }
        other => note(app, &format!("unknown command: /{other} (try /help)")),
    }
}

fn parse_allow(app: &mut App, it: &mut std::str::SplitWhitespace<'_>) -> Action {
    let id = match it.next() {
        Some(s) => s.to_string(),
        None => return note(app, "usage: /allow <request_id> [once|session|always]"),
    };
    let decision = match it.next() {
        None | Some("once") => PermissionDecisionKind::AllowOnce,
        Some("session") => PermissionDecisionKind::AllowSession,
        Some("always") => PermissionDecisionKind::AllowAlways,
        Some(other) => {
            return note(
                app,
                &format!("unknown allow scope `{other}` (once|session|always)"),
            );
        }
    };
    Action::ApprovePermission(id, decision)
}

fn note(app: &mut App, msg: &str) -> Action {
    app.snapshot.footer_note = Some(msg.to_string());
    Action::Repaint
}

/// Every slash command, for `/help` and the live composer hint.
pub const SLASH_COMMANDS: &[&str] = &[
    "sessions", "session", "new", "reset", "clear", "status", "plan", "backlog", "auto", "cancel",
    "show", "allow", "deny", "help", "quit", "exit",
];

/// Commands whose name starts with what the user has typed after `/`.
/// Display-only (the composer shows these as a dim hint). Returns empty
/// once a space is typed — the command word is complete.
pub fn slash_suggestions(buffer: &str) -> Vec<&'static str> {
    let Some(rest) = buffer.strip_prefix('/') else {
        return Vec::new();
    };
    if rest.contains(char::is_whitespace) {
        return Vec::new();
    }
    let rest = rest.to_lowercase();
    SLASH_COMMANDS
        .iter()
        .copied()
        .filter(|c| c.starts_with(&rest))
        .take(6)
        .collect()
}

/// Help text printed by `/help`. Returned by the app loop as a footer
/// note for now; pretty rendering is a follow-up.
pub fn help_text() -> &'static str {
    "Enter send · Tab mode · Esc clear · Ctrl-S send (multi) · Ctrl-C cancel/quit · Ctrl-L redraw · F2 autonomy · F10 quit · PgUp/PgDn scroll | /sessions /session <id> /new /reset /clear /status /plan /backlog /auto L2|L3 /cancel /show <id> /allow <id> [once|session|always] /deny <id> /help /quit (/exit)"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn kc(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn enter_on_single_line_sends() {
        let mut app = App::default();
        app.composer.insert_str("hello");
        let action = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(action, Action::SendAgent("hello".into()));
    }

    #[test]
    fn enter_on_multiline_inserts_newline() {
        let mut app = App::default();
        app.composer.insert_str("line1\n");
        let before = app.composer.buffer.clone();
        let action = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(action, Action::Repaint);
        assert!(app.composer.buffer.len() > before.len());
    }

    #[test]
    fn ctrl_s_sends_multiline() {
        let mut app = App::default();
        app.composer.insert_str("foo\nbar");
        let action = dispatch(&mut app, kc(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(action, Action::SendAgent("foo\nbar".into()));
    }

    #[test]
    fn tab_toggles_mode() {
        let mut app = App::default();
        assert_eq!(app.composer.mode, Mode::Ask);
        dispatch(&mut app, k(KeyCode::Tab));
        assert_eq!(app.composer.mode, Mode::Code);
    }

    #[test]
    fn ctrl_c_double_quits() {
        let mut app = App::default();
        app.snapshot.agent_running = false;
        let a1 = dispatch(&mut app, kc(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(a1, Action::Repaint); // first press: arms quit
        let a2 = dispatch(&mut app, kc(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(a2, Action::Quit);
    }

    #[test]
    fn ctrl_c_while_running_cancels_first() {
        let mut app = App::default();
        app.snapshot.agent_running = true;
        let a = dispatch(&mut app, kc(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(a, Action::CancelRunning);
    }

    #[test]
    fn permission_hotkey_on_empty_buffer() {
        let mut app = App {
            pending_permission: Some(crate::tui::state::PendingPermission {
                request_id: "r1".into(),
                tool: "x".into(),
                scope: "y".into(),
                rationale: None,
                plan: false,
                plan_markdown: None,
            }),
            ..Default::default()
        };
        let a = dispatch(&mut app, k(KeyCode::Char('a')));
        assert_eq!(
            a,
            Action::ApprovePermission("r1".into(), PermissionDecisionKind::AllowOnce)
        );
    }

    #[test]
    fn permission_hotkey_ignored_when_buffer_nonempty() {
        let mut app = App {
            pending_permission: Some(crate::tui::state::PendingPermission {
                request_id: "r1".into(),
                tool: "x".into(),
                scope: "y".into(),
                rationale: None,
                plan: false,
                plan_markdown: None,
            }),
            ..Default::default()
        };
        app.composer.insert('h');
        let a = dispatch(&mut app, k(KeyCode::Char('a')));
        assert_eq!(a, Action::Repaint);
        assert_eq!(app.composer.buffer, "ha");
    }

    #[test]
    fn plan_approval_hotkeys() {
        // An approval window captures a/d/e.
        let mk = || App {
            plan_overlay: Some(crate::tui::state::PlanOverlay {
                request_id: Some("p1".into()),
                markdown: "# Plan\n".into(),
                scroll: 0,
            }),
            ..Default::default()
        };
        assert_eq!(
            dispatch(&mut mk(), k(KeyCode::Char('a'))),
            Action::ApprovePlan("p1".into())
        );
        assert_eq!(
            dispatch(&mut mk(), k(KeyCode::Char('d'))),
            Action::DenyPlan("p1".into())
        );
        assert_eq!(
            dispatch(&mut mk(), k(KeyCode::Char('e'))),
            Action::EditPlan("p1".into(), "# Plan\n".into())
        );
    }

    #[test]
    fn plan_viewer_esc_closes_but_approval_does_not() {
        use crate::tui::state::PlanOverlay;
        // Viewer (no request_id): Esc closes.
        let mut viewer = App {
            plan_overlay: Some(PlanOverlay {
                request_id: None,
                markdown: "# Plan\n".into(),
                scroll: 0,
            }),
            ..Default::default()
        };
        dispatch(&mut viewer, k(KeyCode::Esc));
        assert!(viewer.plan_overlay.is_none());

        // Approval: Esc is a no-op (must decide with a/d).
        let mut approval = App {
            plan_overlay: Some(PlanOverlay {
                request_id: Some("p1".into()),
                markdown: "# Plan\n".into(),
                scroll: 0,
            }),
            ..Default::default()
        };
        dispatch(&mut approval, k(KeyCode::Esc));
        assert!(approval.plan_overlay.is_some());
    }

    #[test]
    fn plan_overlay_scroll_keys() {
        use crate::tui::state::PlanOverlay;
        let mut app = App {
            plan_overlay: Some(PlanOverlay {
                request_id: Some("p1".into()),
                markdown: "# Plan\n".into(),
                scroll: 0,
            }),
            ..Default::default()
        };
        dispatch(&mut app, k(KeyCode::PageUp));
        assert_eq!(app.plan_overlay.as_ref().unwrap().scroll, 0); // clamped at 0
        dispatch(&mut app, k(KeyCode::PageDown));
        assert_eq!(app.plan_overlay.as_ref().unwrap().scroll, 10);
        dispatch(&mut app, k(KeyCode::Up));
        assert_eq!(app.plan_overlay.as_ref().unwrap().scroll, 9);
        dispatch(&mut app, k(KeyCode::Down));
        assert_eq!(app.plan_overlay.as_ref().unwrap().scroll, 10);
        dispatch(&mut app, k(KeyCode::Home));
        assert_eq!(app.plan_overlay.as_ref().unwrap().scroll, 0);
    }

    #[test]
    fn slash_quit() {
        let mut app = App::default();
        app.composer.insert_str("/quit");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::Quit);
    }

    #[test]
    fn slash_exit_is_quit_alias() {
        let mut app = App::default();
        app.composer.insert_str("/exit");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::Quit);
    }

    #[test]
    fn slash_auto_sets_autonomy() {
        let mut app = App::default();
        app.composer.insert_str("/auto L3");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::SetAutonomy("L3".into()));
    }

    fn picker_app() -> App {
        use crate::fs::session::SessionMeta;
        use crate::tui::state::SessionPicker;
        let mut app = App::default();
        app.snapshot.session_id = "2026-06-10-100000-calm-river".into();
        app.session_picker = Some(SessionPicker {
            sessions: vec![
                SessionMeta {
                    id: "2026-06-10-100000-calm-river".into(),
                    last_active: None,
                    entries: 0,
                    title: None,
                },
                SessionMeta {
                    id: "2026-06-09-090000-bright-fox".into(),
                    last_active: None,
                    entries: 0,
                    title: None,
                },
            ],
            selected: 0,
            loading: false,
        });
        app
    }

    #[test]
    fn slash_sessions_opens_picker() {
        let mut app = App::default();
        app.composer.insert_str("/sessions");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::OpenSessionPicker);
    }

    #[test]
    fn slash_session_with_query_resolves() {
        let mut app = App::default();
        app.composer.insert_str("/session calm");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::ResolveSessionQuery("calm".into()));
    }

    #[test]
    fn slash_new_switches_none() {
        let mut app = App::default();
        app.composer.insert_str("/new");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::SwitchSession(None));
    }

    #[test]
    fn picker_jk_and_arrows_clamp() {
        let mut app = picker_app();
        // Down moves to index 1 and clamps there (len == 2).
        dispatch(&mut app, k(KeyCode::Char('j')));
        assert_eq!(app.session_picker.as_ref().unwrap().selected, 1);
        dispatch(&mut app, k(KeyCode::Down));
        assert_eq!(app.session_picker.as_ref().unwrap().selected, 1);
        // Up / k back to 0 and clamp.
        dispatch(&mut app, k(KeyCode::Char('k')));
        assert_eq!(app.session_picker.as_ref().unwrap().selected, 0);
        dispatch(&mut app, k(KeyCode::Up));
        assert_eq!(app.session_picker.as_ref().unwrap().selected, 0);
    }

    #[test]
    fn picker_enter_switches_selected() {
        let mut app = picker_app();
        // Move to the second (non-current) session and switch.
        dispatch(&mut app, k(KeyCode::Char('j')));
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(
            a,
            Action::SwitchSession(Some("2026-06-09-090000-bright-fox".into()))
        );
        assert!(app.session_picker.is_none(), "picker closes on switch");
    }

    #[test]
    fn picker_enter_on_current_session_just_closes() {
        let mut app = picker_app();
        // selected == 0 == current session.
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::Repaint);
        assert!(app.session_picker.is_none());
    }

    #[test]
    fn picker_n_is_new_session() {
        let mut app = picker_app();
        let a = dispatch(&mut app, k(KeyCode::Char('n')));
        assert_eq!(a, Action::SwitchSession(None));
        assert!(app.session_picker.is_none());
    }

    #[test]
    fn picker_esc_closes() {
        let mut app = picker_app();
        dispatch(&mut app, k(KeyCode::Esc));
        assert!(app.session_picker.is_none());
    }

    #[test]
    fn reset_arms_confirm_then_y_fires() {
        let mut app = App::default();
        app.composer.insert_str("/reset");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::Repaint); // armed, footer note set
        assert!(app.confirm.is_some());
        let a = dispatch(&mut app, k(KeyCode::Char('y')));
        assert_eq!(a, Action::KernelReset);
        assert!(app.confirm.is_none());
    }

    #[test]
    fn reset_confirm_n_cancels_and_swallows() {
        let mut app = App::default();
        app.composer.insert_str("/reset");
        dispatch(&mut app, k(KeyCode::Enter));
        assert!(app.confirm.is_some());
        // `n` cancels and must NOT be inserted into the composer.
        let a = dispatch(&mut app, k(KeyCode::Char('n')));
        assert_eq!(a, Action::Repaint);
        assert!(app.confirm.is_none());
        assert_eq!(app.composer.buffer, "", "cancel key must be swallowed");
    }

    #[test]
    fn reset_confirm_esc_cancels() {
        let mut app = App::default();
        app.composer.insert_str("/reset");
        dispatch(&mut app, k(KeyCode::Enter));
        assert!(app.confirm.is_some());
        let a = dispatch(&mut app, k(KeyCode::Esc));
        assert_eq!(a, Action::Repaint);
        assert!(app.confirm.is_none());
    }

    #[test]
    fn reset_confirm_other_key_stays_armed_and_swallows() {
        let mut app = App::default();
        app.composer.insert_str("/reset");
        dispatch(&mut app, k(KeyCode::Enter));
        assert!(app.confirm.is_some());
        // A non-decisive key is swallowed but leaves the prompt armed.
        let a = dispatch(&mut app, k(KeyCode::Char('x')));
        assert_eq!(a, Action::Repaint);
        assert!(app.confirm.is_some(), "stray key must not disarm");
        assert_eq!(app.composer.buffer, "", "key must be swallowed");
        // A following `y` still fires.
        let a = dispatch(&mut app, k(KeyCode::Char('y')));
        assert_eq!(a, Action::KernelReset);
        assert!(app.confirm.is_none());
    }

    #[test]
    fn ctrl_l_forces_redraw() {
        let mut app = App::default();
        let a = dispatch(&mut app, kc(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert_eq!(a, Action::ForceRedraw);
    }

    #[test]
    fn slash_clear_clears_transcript() {
        let mut app = App::default();
        app.composer.insert_str("/clear");
        let a = dispatch(&mut app, k(KeyCode::Enter));
        assert_eq!(a, Action::ClearTranscript);
    }

    #[test]
    fn slash_suggestions_prefix_match() {
        // `/s` matches sessions, session, status, show (in command order).
        let s = slash_suggestions("/s");
        assert!(s.contains(&"sessions"));
        assert!(s.contains(&"session"));
        assert!(s.contains(&"status"));
        assert!(s.contains(&"show"));
        // A full word + space: no suggestions (command is complete).
        assert!(slash_suggestions("/auto ").is_empty());
        // Not a slash command at all.
        assert!(slash_suggestions("hello").is_empty());
        // Unique prefix.
        assert_eq!(slash_suggestions("/res"), vec!["reset"]);
    }
}
