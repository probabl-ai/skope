//! Terminal client for skope — an alternative to the embedded web view.
//!
//! See `design/24-tui.md`. The TUI is a thin WebSocket client: it reuses
//! the existing wire types (`transport::proto`) and journal payloads
//! (`fs::journal`) and never touches the daemon, kernel, or journal
//! layers.
//!
//! PR 2 (this revision) ships the **skeleton**: connect to an existing
//! daemon via UDS (preferred, discovered from `.skope/daemon/lock`) or
//! TCP fallback, subscribe to the journal, and print a one-line summary
//! per event until Ctrl-C. Rendering, input, slash-commands, image
//! sinks, and auto-spawn land in later PRs.

mod client;
mod input;
mod render;
mod spawn;
mod state;
mod ui;

use std::path::PathBuf;

use anyhow::{Context, Result};

pub use client::{connect, ConnectTarget, Connection};
pub use spawn::{spawn_daemon, DaemonChild, SpawnOptions};

/// Arguments for `skope tui`. Mirrors the CLI flags in `src/main.rs`.
#[derive(Debug, Clone, Default)]
pub struct TuiArgs {
    /// Workspace root. Defaults to the current directory.
    pub workspace: Option<PathBuf>,
    /// Force-connect to this TCP address; skips lock-file discovery and
    /// auto-spawn.
    pub addr: Option<std::net::SocketAddr>,
    /// Suppress ANSI styling.
    pub no_color: bool,
    /// Refuse to auto-spawn a daemon when none is running.
    pub no_spawn: bool,
    /// Flags forwarded to the daemon when we auto-spawn it.
    pub spawn: SpawnOptions,
}

/// Entry point: open a connection, subscribe, and stream events until
/// Ctrl-C or the WebSocket closes.
pub async fn run(args: TuiArgs) -> Result<()> {
    let workspace = match args.workspace.clone() {
        Some(p) => p,
        None => std::env::current_dir()?,
    };

    // Try to attach first. If no daemon is running and the user didn't
    // forbid spawning, start one and own it for the lifetime of this
    // TUI session.
    let (target, owned) = resolve_or_spawn(&workspace, &args)?;

    let result = run_session(target, args.no_color).await;

    // SIGTERM the daemon we spawned. If we attached to someone else's,
    // `owned` is `None` and we do nothing.
    if let Some(mut child) = owned {
        // The daemon teardown is fast: it sends Shutdown to the kernel,
        // gives it ~200ms to exit, then SIGKILLs. A 2s headroom here
        // covers that plus a bit of slack for the daemon to flush the
        // journal and remove the lock.
        if let Err(e) = child.shutdown(std::time::Duration::from_secs(2)) {
            tracing::warn!(error = %e, "shutdown owned daemon failed");
        }
        // Explicit drop so the `Drop` impl runs synchronously here
        // rather than at end-of-scope. (Calling `shutdown` twice is a
        // no-op once the daemon is gone.)
        drop(child);
    }

    result
}

/// Pick a connection target, optionally spawning a daemon. Returns the
/// target and, if we spawned, the `DaemonChild` we now own.
fn resolve_or_spawn(
    workspace: &std::path::Path,
    args: &TuiArgs,
) -> Result<(ConnectTarget, Option<DaemonChild>)> {
    if let Some(addr) = args.addr {
        return Ok((ConnectTarget::Tcp(addr), None));
    }
    // Same probe as `ConnectTarget::resolve`, but we treat "no live
    // daemon" as a signal to spawn rather than fall through to the
    // default TCP port (which would fail with `Connection refused`).
    use crate::fs::daemon::{pid_is_alive, LockFile};
    use crate::fs::session::WorkspacePaths;
    let paths = WorkspacePaths::new(workspace.to_path_buf());
    if let Some(lock) = LockFile::read(&paths)? {
        if pid_is_alive(lock.pid) {
            return Ok((connected_target(workspace, &lock.sock), None));
        }
    }
    if args.no_spawn {
        anyhow::bail!(
            "no skope daemon found in {} — start one with `skope daemon`, or drop --no-spawn",
            workspace.display()
        );
    }
    let child = spawn_daemon(workspace, &args.spawn)?;
    // The freshly-spawned daemon wrote the lock; read it back to get
    // its socket path. `spawn_daemon` has already verified the socket
    // is connectable, so we just need to know where it lives.
    let lock = LockFile::read(&paths)?.context("daemon spawned but lock file disappeared")?;
    Ok((connected_target(workspace, &lock.sock), Some(child)))
}

/// Build the connect target for a live daemon: its UDS socket on unix,
/// loopback TCP on Windows (which has no UDS — see `client::ConnectTarget`).
#[cfg(unix)]
fn connected_target(workspace: &std::path::Path, sock: &std::path::Path) -> ConnectTarget {
    let sock = if sock.is_absolute() {
        sock.to_path_buf()
    } else {
        workspace.join(sock)
    };
    ConnectTarget::Uds(sock)
}

#[cfg(windows)]
fn connected_target(_workspace: &std::path::Path, _sock: &std::path::Path) -> ConnectTarget {
    ConnectTarget::Tcp(std::net::SocketAddr::from(([127, 0, 0, 1], 8765)))
}

async fn run_session(target: ConnectTarget, no_color: bool) -> Result<()> {
    use crate::transport::proto::{Event, Op, PlanApprovalAction};
    use crossterm::event::{Event as TEvent, EventStream, KeyEventKind};
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    use crate::tui::input::{self, Action};
    use crate::tui::state::{self, App, Mode};
    use crate::tui::ui::Terminal;

    let mut conn = connect(target.clone())
        .await
        .context("connect to daemon (auto-spawn may have failed; check daemon.log)")?;

    // Hello + subscribe-from-start.
    let hello = serde_json::to_string(&Op::Hello {
        client: Some("tui".into()),
    })?;
    conn.send(Message::Text(hello)).await?;
    let sub = serde_json::to_string(&Op::Subscribe { from: None })?;
    conn.send(Message::Text(sub)).await?;

    let mut term = Terminal::enter(no_color).context("enter terminal")?;
    let mut app = App::default();
    app.snapshot.autonomy = "L2".into();
    term.paint(&mut app).ok();

    let mut input_events = EventStream::new();

    let result: Result<()> = loop {
        if app.should_quit {
            break Ok(());
        }

        // Deferred editor: opened here, where `input_events` is not being
        // polled. We drop the stdin reader so the editor owns the TTY, run
        // it off the async thread, then rebuild a fresh reader. Sending the
        // edited markdown is a *non-terminal* `edit_plan` — the approval
        // stays open so the user re-reviews and then approves/denies.
        if let Some((request_id, seed)) = app.pending_editor.take() {
            drop(input_events);
            let res = run_editor(&mut term, seed).await;
            input_events = EventStream::new();
            match res {
                Ok(Some(content)) => {
                    let _ = send(
                        &mut conn,
                        &Op::EditPlan {
                            request_id,
                            content,
                        },
                    )
                    .await;
                    app.snapshot.footer_note = Some("plan edited — review then approve".into());
                }
                Ok(None) => {
                    app.snapshot.footer_note = Some("plan unchanged".into());
                }
                Err(e) => {
                    if !term.is_active() {
                        // Raw mode could not be restored; the TUI cannot
                        // keep painting. Exit cleanly with the cause.
                        break Err(e.context("editor left the terminal unusable"));
                    }
                    app.snapshot.footer_note = Some(format!("editor failed: {e}"));
                }
            }
            term.paint(&mut app).ok();
            continue;
        }

        tokio::select! {
            // WS frame.
            msg = conn.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => break Err(e.into()),
                    None => {
                        // Connection dropped. Try to reconnect (bounded
                        // backoff), keeping the transcript — the dedupe set
                        // guards against replay overlap, and a fresh Welcome
                        // resets it if the session changed underneath us.
                        match reconnect(&target, &mut app, &mut term).await {
                            Some(new_conn) => {
                                conn = new_conn;
                                let _ = send(
                                    &mut conn,
                                    &Op::Hello {
                                        client: Some("tui".into()),
                                    },
                                )
                                .await;
                                let _ = send(&mut conn, &Op::Subscribe { from: None }).await;
                                app.snapshot.footer_note = Some("reconnected".into());
                                term.paint(&mut app).ok();
                                continue;
                            }
                            None => {
                                app.snapshot.footer_note = Some("disconnected".into());
                                term.paint(&mut app).ok();
                                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                                break Ok(());
                            }
                        }
                    }
                };
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Close(_) => break Ok(()),
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Binary(_) | Message::Frame(_) => continue,
                };
                match serde_json::from_str::<Event>(&text) {
                    Ok(event) => {
                        // Resolve a pending `/session <query>` against a fresh
                        // list (needs to *send* a switch, so it can't live in
                        // the pure reducer).
                        if let Event::SessionList { sessions, .. } = &event {
                            if let Some(q) = app.pending_session_query.take() {
                                use state::SessionQueryResult as R;
                                match state::resolve_session_query(sessions, &q) {
                                    R::One(id) if id == app.snapshot.session_id => {
                                        app.snapshot.footer_note =
                                            Some(format!("already on {}", crate::tui::render::session_label(&id)));
                                    }
                                    R::One(id) => {
                                        let _ = send(
                                            &mut conn,
                                            &Op::SessionSwitch { session: Some(id) },
                                        )
                                        .await;
                                    }
                                    R::None => {
                                        app.snapshot.footer_note = Some(format!(
                                            "no session matches `{q}` — try /sessions"
                                        ));
                                    }
                                    R::Many(n) => {
                                        app.snapshot.footer_note = Some(format!(
                                            "`{q}` matches {n} sessions — try /sessions"
                                        ));
                                    }
                                }
                            }
                        }
                        let was_switch = matches!(event, Event::SessionChanged { .. });
                        state::apply_event(&mut app, &event);
                        // A session swap is a soft reconnect: re-bootstrap the
                        // new session's view (fresh welcome + full replay).
                        if was_switch {
                            let _ = send(
                                &mut conn,
                                &Op::Hello {
                                    client: Some("tui".into()),
                                },
                            )
                            .await;
                            let _ = send(&mut conn, &Op::Subscribe { from: None }).await;
                        }
                    }
                    Err(e) => {
                        app.snapshot.footer_note = Some(format!("bad event: {e}"));
                    }
                }
                term.paint(&mut app).ok();
            }
            // Keyboard / resize.
            key = input_events.next() => {
                let event = match key {
                    Some(Ok(e)) => e,
                    Some(Err(e)) => {
                        app.snapshot.footer_note = Some(format!("input error: {e}"));
                        term.paint(&mut app).ok();
                        continue;
                    }
                    None => break Ok(()),
                };
                match event {
                    TEvent::Key(k) => {
                        // Terminals speaking the kitty keyboard protocol
                        // also report key releases; treating those as
                        // presses inserts every keystroke twice. Repeat
                        // stays in so held keys (arrows, backspace) work.
                        if k.kind == KeyEventKind::Release {
                            continue;
                        }
                        let action = input::dispatch(&mut app, k);
                        match action {
                            Action::None => {}
                            Action::Repaint => {}
                            Action::Quit => {
                                app.should_quit = true;
                            }
                            Action::SendAgent(prompt) => {
                                let op = Op::AgentRun { prompt };
                                if send(&mut conn, &op).await.is_ok() {
                                    app.mark_agent_started();
                                    app.snapshot.footer_note = None;
                                }
                            }
                            Action::SendCell(code) => {
                                let op = Op::CellRun {
                                    cell_id: None,
                                    language: "python".into(),
                                    code,
                                };
                                if send(&mut conn, &op).await.is_ok() {
                                    app.mark_cell_started();
                                    app.snapshot.footer_note = None;
                                }
                                // After sending a cell, switch back to ask
                                // mode (matches the "code-then-discuss"
                                // pattern most folks want).
                                app.composer.mode = Mode::Ask;
                            }
                            Action::CancelRunning => {
                                if send(&mut conn, &Op::AgentCancel).await.is_err() {
                                    app.snapshot.footer_note =
                                        Some("failed to send cancel (daemon unreachable?)".into());
                                }
                                // Best-effort: cancel any running cells.
                                for cid in app.running_cells.clone() {
                                    let _ = send(
                                        &mut conn,
                                        &Op::CellCancel { cell_id: cid },
                                    )
                                    .await;
                                }
                            }
                            Action::ToggleAutonomy => {
                                let new = if app.snapshot.autonomy == "L3" { "L2" } else { "L3" };
                                let _ = send(
                                    &mut conn,
                                    &Op::SetAutonomy { level: new.into() },
                                )
                                .await;
                            }
                            Action::SetAutonomy(level) => {
                                let _ = send(&mut conn, &Op::SetAutonomy { level }).await;
                            }
                            Action::ApprovePermission(id, decision) => {
                                if send(
                                    &mut conn,
                                    &Op::ApprovePermission {
                                        request_id: id,
                                        decision,
                                    },
                                )
                                .await
                                .is_err()
                                {
                                    app.snapshot.footer_note =
                                        Some("failed to send decision (daemon unreachable?)".into());
                                }
                            }
                            Action::ApprovePlan(id) => {
                                if send(
                                    &mut conn,
                                    &Op::ApprovePlan {
                                        request_id: id,
                                        action: PlanApprovalAction::Approve,
                                    },
                                )
                                .await
                                .is_err()
                                {
                                    app.snapshot.footer_note = Some(
                                        "failed to send plan approval (daemon unreachable?)".into(),
                                    );
                                }
                            }
                            Action::DenyPlan(id) => {
                                if send(
                                    &mut conn,
                                    &Op::ApprovePlan {
                                        request_id: id,
                                        action: PlanApprovalAction::Deny,
                                    },
                                )
                                .await
                                .is_err()
                                {
                                    app.snapshot.footer_note = Some(
                                        "failed to send plan denial (daemon unreachable?)".into(),
                                    );
                                }
                            }
                            Action::EditPlan(id, seed) => {
                                // Defer: opening $EDITOR must happen outside
                                // the input-stream poll so stdin can be handed
                                // to the editor cleanly. Handled at loop top.
                                app.pending_editor = Some((id, seed));
                            }
                            Action::RequestStatus => {
                                let _ = send(&mut conn, &Op::Status).await;
                            }
                            Action::ShowEntry(_id) => {
                                // state was already mutated in input
                            }
                            Action::PrintBacklog => {
                                app.snapshot.footer_note = Some(match &app.snapshot.backlog {
                                    Some(b) => format!(
                                        "backlog: {} open",
                                        b.open().count()
                                    ),
                                    None => "no backlog".into(),
                                });
                            }
                            Action::PrintHelp => {
                                app.snapshot.footer_note = Some(input::help_text().into());
                            }
                            Action::OpenSessionPicker => {
                                app.session_picker = Some(state::SessionPicker {
                                    sessions: Vec::new(),
                                    selected: 0,
                                    loading: true,
                                });
                                let _ = send(&mut conn, &Op::SessionList).await;
                            }
                            Action::ResolveSessionQuery(query) => {
                                // Defer until the list arrives (resolved in the
                                // WS branch above).
                                app.pending_session_query = Some(query);
                                let _ = send(&mut conn, &Op::SessionList).await;
                            }
                            Action::SwitchSession(session) => {
                                app.snapshot.footer_note = Some(match &session {
                                    Some(_) => "switching…".into(),
                                    None => "creating new session…".into(),
                                });
                                let _ = send(&mut conn, &Op::SessionSwitch { session }).await;
                            }
                            Action::KernelReset => {
                                app.snapshot.footer_note = Some("resetting kernel…".into());
                                let _ = send(&mut conn, &Op::KernelReset).await;
                            }
                            Action::ClearTranscript => {
                                // Local view only; the journal is untouched and
                                // the dedupe set is kept so a broadcast
                                // redelivery doesn't resurrect rows.
                                app.entries.clear();
                                app.scroll_offset = 0;
                                app.snapshot.footer_note = Some("transcript cleared".into());
                            }
                            Action::ForceRedraw => {
                                app.force_clear = true;
                            }
                        }
                        term.paint(&mut app).ok();
                    }
                    TEvent::Resize(_, _) => {
                        term.paint(&mut app).ok();
                    }
                    TEvent::Mouse(_) | TEvent::Paste(_) | TEvent::FocusGained | TEvent::FocusLost => {}
                }
            }
        }
    };

    let _ = conn.close().await;
    term.leave().ok();
    result
}

async fn send(conn: &mut Connection, op: &crate::transport::proto::Op) -> Result<()> {
    use tokio_tungstenite::tungstenite::Message;
    let text = serde_json::to_string(op)?;
    conn.send(Message::Text(text)).await
}

/// Try to reconnect to `target` after a drop, with bounded exponential
/// backoff (250ms → 5s, ~30s total). Repaints a "reconnecting…" footer
/// each attempt. Returns the new connection, or `None` once it gives up
/// (the caller then exits cleanly). The caller re-sends hello + subscribe.
async fn reconnect(
    target: &ConnectTarget,
    app: &mut crate::tui::state::App,
    term: &mut crate::tui::ui::Terminal,
) -> Option<Connection> {
    let mut backoff = std::time::Duration::from_millis(250);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        app.snapshot.footer_note =
            Some(format!("disconnected — reconnecting… (attempt {attempt})"));
        term.paint(app).ok();
        match connect(target.clone()).await {
            Ok(conn) => return Some(conn),
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    return None;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(std::time::Duration::from_secs(5));
            }
        }
    }
}

/// Suspend the TUI, open `$EDITOR` (falling back to `vi`) on a temp file
/// seeded with `seed`, and return the edited contents. Returns `Ok(None)`
/// when the user left the plan unchanged. The terminal is restored before
/// returning, on every path.
///
/// The caller must drop the stdin `EventStream` before calling and rebuild
/// it after, so the editor and crossterm's reader don't both consume stdin.
/// The editor's blocking wait runs on a blocking thread so the async
/// runtime keeps processing WS events.
async fn run_editor(term: &mut crate::tui::ui::Terminal, seed: String) -> Result<Option<String>> {
    use std::io::Write;

    let default_editor = if cfg!(windows) { "notepad" } else { "vi" };
    let editor = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| default_editor.to_string());

    let mut path = std::env::temp_dir();
    path.push(format!("skope-plan-{}.md", ulid::Ulid::new()));
    {
        let mut f = std::fs::File::create(&path).context("create temp plan file")?;
        f.write_all(seed.as_bytes())
            .context("seed temp plan file")?;
    }

    let no_color = term.no_color();
    // Leave the alt-screen / raw mode so the editor owns the terminal.
    term.leave().ok();

    // Run the (blocking) editor on a blocking thread.
    let editor_path = path.clone();
    let status = tokio::task::spawn_blocking(move || {
        // `$EDITOR` may contain args (e.g. "code --wait"); split on space.
        let mut parts = editor.split_whitespace();
        let bin = parts.next().unwrap_or("vi").to_string();
        let args: Vec<String> = parts.map(|s| s.to_string()).collect();
        std::process::Command::new(bin)
            .args(args)
            .arg(&editor_path)
            .status()
    })
    .await
    .context("join editor task")?;

    // Re-enter the TUI regardless of how the editor exited. If raw mode
    // cannot be restored, surface the error — the caller checks
    // `term.is_active()` and bails instead of painting ANSI garbage
    // over a cooked terminal.
    match crate::tui::ui::Terminal::enter(no_color) {
        Ok(t) => *term = t,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            return Err(e).context("re-enter TUI after editor");
        }
    }

    let status = status.context("spawn editor")?;
    if !status.success() {
        let _ = std::fs::remove_file(&path);
        anyhow::bail!("editor exited with status {status}");
    }

    let edited = std::fs::read_to_string(&path).context("read edited plan")?;
    let _ = std::fs::remove_file(&path);

    if edited == seed {
        Ok(None)
    } else {
        Ok(Some(edited))
    }
}
