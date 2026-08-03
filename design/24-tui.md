# TUI client

Status: abandoned. This document is retained as historical design context and
is not part of the implementation plan. Designs 03 and 41 are authoritative
for current transport and session-log behavior.

A terminal client for skope, an alternative to the embedded web view. Same
daemon, same WebSocket protocol; just a different renderer.

## Why

The web UI is great for plots and side panels but heavy for a quick "ask,
read, ask again" loop. A TUI keeps users in the terminal where the rest of
their tools live, and it stays useful over SSH where a browser tab is not.

The TUI is **a client**, not a second front-end. It speaks the existing WS
protocol (`design/03-transport.md`), reuses `transport::proto` and
`fs::journal` types directly from the library crate, and never touches the
daemon, kernel, or journal layers.

## Scope (v0)

In:

- New `skope tui` subcommand on the existing binary.
- Connect to a running daemon through the endpoint in `.skope/daemon/lock`
  (UDS on Unix, loopback TCP on Windows), or force TCP with `--addr`.
  Auto-spawn the daemon if none is running.
- Replay journal, then live-stream events.
- Render every `EntryKind` the web client renders, compactly.
- Compose `agent_run` (ask mode) and `cell_run` (code mode); cancel either.
- Approve / deny permission requests.
- Toggle autonomy L2 ⇄ L3.
- Save image displays to disk and print clickable `file://` links.

Out:

- Markdown → ANSI rendering (we render text as plain text).
- Script output streaming (matches the web client).
- Mouse, themes, configurable keymaps.
- Overview metrics drawer (token totals etc.).
- Inline images via terminal protocols (Kitty / iTerm2 / Sixel). Hook left
  open; not implemented in v0.
- ratatui / widget layouts. Single vertical scrollback + bottom input line
  is enough for v0.

## CLI surface

```text
skope tui [--workspace <path>] [--addr 127.0.0.1:8765] [--http 127.0.0.1:0] [--no-color] [--no-spawn]
```

- `--workspace` — defaults to the current directory; same convention as
  `skope daemon`.
- `--addr` — force TCP. Skips lock-file discovery and auto-spawn.
- `--no-color` — disable ANSI styling (e.g. when piping).
- `--no-spawn` — never start a daemon. Useful for tests and for users who
  want an explicit error rather than a side effect.
- `--http` — exact bind address forwarded only when auto-spawning. If omitted,
  auto-spawn explicitly requests `127.0.0.1:0` rather than the direct daemon's
  `127.0.0.1:8765` default.

## Connection algorithm

1. If `--addr` is set → dial TCP `ws://<addr>/ws`. No spawn.
2. Else read `<workspace>/.skope/daemon/lock`:
   - If present and `pid` is alive, connect to `lock.sock` via Unix domain
     socket on Unix or `lock.tcp_addr` on Windows.
   - If present and pid is dead, treat as absent. (The daemon's own
     `acquire()` already takes over stale locks; we don't touch the file.)
3. If absent and `--no-spawn` is not set → spawn a daemon (see below) and
   poll for the lock file to appear; connect.
4. Else error: `no skope daemon found — run \`skope daemon\` in this workspace`.

## Auto-spawn and lifetime

The TUI owns the daemon it spawns and shuts it down on exit. We do not
auto-spawn when the user passed `--addr` or `--no-spawn`, and we do not
shut down a daemon we attached to (someone else owns it).

Spawn mechanics:

- Find the current binary via `std::env::current_exe()`.
- Launch `<binary> daemon --workspace <ws> --http <addr>` as a child process,
  using the forwarded address or `127.0.0.1:0`, with stdio redirected to
  `<ws>/.skope/daemon/daemon.log`.
- Poll `LockFile::read` for the lock to contain a live pid and a connectable
  platform endpoint. Retain the child handle until then so a failed startup
  can be terminated and reaped.
- On timeout, surface the last 50 lines of `daemon.log` so the user sees
  the cause.

Ownership and shutdown:

- The TUI tracks an optional owned daemon child. It is present
  only when this invocation spawned the daemon; `None` if we attached.
- On normal quit: request cooperative interruption, wait up to 2 s, then
  force termination. Unix uses signals; Windows uses Ctrl-Break followed by
  `TerminateProcess`.
- On panic or abnormal exit: a `Drop` impl on `DaemonChild` performs the same
  best-effort synchronous shutdown.
- The retained child handle is authoritative for shutdown, including startup
  failures before metadata publication. Owned children are waited and reaped;
  only the daemon removes its metadata lock. Workspace ownership is enforced
  independently by the lifetime-held `owner.lock`, while a live legacy pid is
  still honored when attaching or acquiring ownership.

Trade-off: closing the TUI also disconnects any browser tab attached to
the same daemon. Acceptable for v0; the web client already shows a
"disconnected, reconnecting…" banner, and the user can restart `skope
daemon` directly to keep it independent.

## Layout

Single vertical screen, alt-screen mode, raw input.

```
skope · session 2026-05-28-142301-quiet-fox · pid 49213 · L2 · running: cell  [F2 L2/L3] [F10 quit]
─────────────────────────────────────────────────────────────────────────────────
> user: train a model on adult.csv                                          14:23:01
agent: I'll start by reading the file…                                      14:23:02
[cell 01H… python · running]
  >>> import pandas as pd
       df = pd.read_csv("adult.csv")
  stdout: (32 lines)
    1  age workclass …
    …
  result: DataFrame (48842, 15)
  display: image/png 640x480 → file:///…/displays/01H…/0.png
  done · 412ms
[permission needed] tool=files.write scope=workspace
  rationale: write report.md (1.2 KiB)
  [a]llow once   [s]ession   [w]always   [d]eny
─────────────────────────────────────────────────────────────────────────────────
ask> █
```

- One-row status line at top: session id, pid, autonomy, running flags,
  hotkey legend.
- Transcript fills the middle. Bounded scrollback (~5 000 rendered lines).
- One-row input at the bottom. Prompt shows the current mode (`ask>` or
  `code>`).
- Permission cards are rendered inline where they arrive. The most recent
  unresolved card receives the `a/s/w/d` hotkeys when the input is empty.
- **Plan approvals** (`plan.create` / `plan.finish`) open a **centered
  plan window** drawn over the whole interface (not an inline card; the
  transcript only gets a one-line breadcrumb). The window shows the plan
  and a footer legend `[a]pprove [d]eny [e]dit · PgUp/PgDn scroll`. `e`
  suspends the TUI and opens `$EDITOR` (falling back to `vi`) on the plan
  markdown; saving sends `edit_plan` (non-terminal) — the window refreshes
  with the edit and **stays open** so the user then presses `a`/`d`. `Esc`
  is a no-op on a pending approval. `/plan` opens the same window
  read-only (`Esc` closes it). See `design/16-planning.md`.

  Editor handling: the event loop drops the stdin `EventStream` before
  spawning `$EDITOR` (so the editor owns the TTY) and rebuilds it on
  return; the editor's blocking wait runs on a blocking thread so WS
  events keep flowing.

## Key bindings

- **Enter** — send. In code mode, or when the buffer already contains a
  newline, Enter inserts a newline; **Ctrl-S** sends.
- **Shift-Enter** / **Alt-Enter** — explicit newline.
- **Ctrl-C** — first press: `agent_cancel` + `cell_cancel`. Second press
  within 1 s: quit.
- **Ctrl-D** on empty input — quit.
- **Tab** — toggle ask / code mode.
- **F2** — toggle autonomy L2/L3 (`set_autonomy`).
- **F10** — quit.
- **PgUp / PgDn** — scroll transcript.
- **End** — jump to live tail.
- **a / s / w / d** on empty input — answer the most recent pending
  permission request. When the **plan window** is open the keys are
  **a** (approve) / **d** (deny) / **e** (edit in `$EDITOR`), with
  **PgUp/PgDn** scrolling the window and **Esc** closing a read-only
  viewer (no-op on a pending approval). The editor fallback is `vi` on Unix
  and `notepad` on Windows.

## Slash commands

Typed into the input. Short, mirroring the WS ops. Anything else is sent
as the prompt / cell code.

| Command | Effect |
|---|---|
| `/status` | Sends `status`; prints pid, uptime, client count, entries. |
| `/plan` | Opens the plan window read-only (Esc closes). |
| `/backlog` | Dumps the cached backlog snapshot. |
| `/auto L2` / `/auto L3` | Sends `set_autonomy`. |
| `/allow <id> once\|session\|always` | Sends `approve_permission`. |
| `/deny <id>` | Sends `approve_permission { decision: deny }`. |

Plan approvals are answered with the `a/d/e` hotkeys (Approve / Deny /
Edit-in-`$EDITOR`), not the `/allow` / `/deny` commands.
| `/cancel cell\|agent` | Sends the matching cancel op. |
| `/show <entry_id>` | Expand a collapsed entry (e.g. `agent_reasoning`). |
| `/replay` | Re-render the transcript from in-memory state. |
| `/help` | List commands and key bindings. |
| `/quit` (alias `/exit`) | Same as F10. |

## Rendering rules

A pure function `render::format_entry(&EntryKind) → Vec<Line>`. One arm
per variant; unknown variants fall through to a one-line
`<id> <variant>` summary, mirroring `web/app.js`'s `renderGeneric`.

Per `EntryKind`:

- `user_intent` — `> user: <text>`.
- `agent_text` — `agent: <text>`. On arrival, clear the streaming
  placeholder built from `agent_token` deltas.
- `agent_reasoning` — collapsed: `agent (reasoning, N lines, /show <id>)`.
- `agent_turn` — single dim line: `agent_turn · model=… · in=… out=… ·
  Xms · stop=… · tools=…`.
- `cell_started` — bordered card with the code; status badge `running`.
  Stash `cell_id → card index` so live chunks append in place.
- `cell_exec` — fill the card: stdout / stderr tails (already capped by
  the daemon at 32 KiB), result preview, displays, duration, status.
- `cell_aborted` — `cell aborted · <reason>`.
- `file_*`, `glob`, `grep` — one-liner each (`path · +A -R`,
  `pattern · N matches`, etc.).
- `permission_request` — card with the four-choice prompt. Remember
  `request_id`. For `plan.create` / `plan.finish` only a one-line
  breadcrumb is shown; the decision lives in the centered plan window,
  opened from the live `permission_pending` event (which carries
  `plan_markdown` to seed `$EDITOR`).
- `permission_decision` — find the card by `request_id`; rewrite its
  last line.
- `plan_*`, `backlog_*`, `git_commit*`, `skill_loaded`, `turn_budget_*`,
  `doom_loop`, `autonomy_changed`, `error` — one-liner each.

Color (TTY only, suppressed by `--no-color`):

- dim: timestamps, durations, ULIDs.
- yellow: warnings (`turn_budget_reset`, `git_commit_failed`).
- red: errors, aborted, deny.
- green: successful cell, allow.
- cyan: `agent` prefix.

### Block separation

Each entry is a "block". Blocks are separated by one blank line (none
after the last, so the transcript tail hugs the input). Multi-line
blocks get a dim `│ ` gutter on their continuation lines so a
cell card or wrapped agent message reads as a single unit; the first
line (the header / title) stays bare. One-liners (`file_read`, `glob`,
`agent_turn`, `git_commit`, …) render with no gutter — a bar on a
single line is just noise.

The gutter is applied before soft-wrapping, so wrapped continuation
lines keep their bar.

### Paint correctness

The renderer never writes into the terminal's final column. Writing the
last cell triggers an auto-wrap on most terminals, which shifts the
fixed-row layout down a line and corrupts subsequent paints. Everything
is clamped to `cols - 1`, and soft-wrap uses the same width so wrap
points and paint width agree.

## Streaming and ephemeral state

The same three event streams the web client handles:

- `agent_token { delta }` — appends to a streaming agent placeholder line.
  Replaced when `agent_text` arrives.
- `cell_stdout` / `cell_stderr` — append to the running cell's panels.
- `script_stdout` / `script_stderr` — ignored (matches the web client).

The daemon does **not** persist these streams. A late subscriber sees
the joined values in the final envelope but no per-chunk delivery. The
TUI accepts this: on reconnect it shows the final envelope when it
arrives and skips ephemeral updates.

## Images

`CellEnvelope.displays[]` carries inline base64 `image/png` and
`image/jpeg`. The TUI writes each one to
`.skope/sessions/<id>/displays/<entry_id>/<idx>.<ext>` and renders a
`file://` link. Most modern terminals (iTerm2, Kitty, WezTerm,
Ghostty, recent VS Code, Warp) make `file://` URLs clickable.

The renderer talks to images through a trait:

```rust
pub trait ImageSink {
    fn emit(&mut self, entry_id: &str, idx: usize, display: &Display)
        -> Result<ImageEmit>;
}
pub enum ImageEmit { Link(PathBuf), Inline }
```

v0 ships `FileLinkSink`. An iTerm2 / Kitty / Sixel implementation drops
in later behind `--image-protocol auto|file|kitty|iterm2` without
touching the renderer or the event loop.

## Replay and reconnect

- On connect: `hello` → `subscribe { from: null }` → drain events until
  `subscribed { replayed: N }` arrives → paint → enter live mode.
- The TUI tracks the last seen entry id. On WS close it prints a dim
  `[disconnected, reconnecting…]` banner, waits 1.5 s, re-`hello`s, and
  re-`subscribe`s **from the last seen id** to avoid double rendering.
- During shutdown the reconnect loop checks a `quitting` flag and bails
  out cleanly so the alt-screen restore runs.

## Architecture and dependencies

New module `src/tui/`:

```
src/tui/
  mod.rs        // entry: pub async fn run(args: TuiArgs) -> Result<()>
  client.rs     // WS dial (UDS-then-TCP), send/recv channels, op helpers
  state.rs      // mirror of web client state: entries, running flags,
                // pending permissions, autonomy, plan/backlog snapshots
  render.rs     // EntryKind / Event → Vec<Line>
  input.rs      // line editor, key bindings, slash-command parser
  images.rs     // ImageSink trait + FileLinkSink
  spawn.rs      // DaemonChild + auto-spawn + Drop
  app.rs        // event loop wiring channels together
```

Three async tasks joined by `tokio::select!` inside `app::run`:

1. **WS reader** — parses `Event`, forwards on a `mpsc<Event>`.
2. **Input reader** — `crossterm::event::EventStream`; parses keys into
   either a `Op` to send or a local `UiMsg`.
3. **Renderer** — owns `state::App`, applies events, repaints.

No third thread. No shared mutable state.

Dependencies (single addition):

- `crossterm` — raw mode, key events, alt-screen, colors.

We reuse from the library crate:

- `skope::transport::proto::{Op, Event}` — the wire types.
- `skope::fs::journal::{Entry, EntryKind, CellEnvelope, Display, ...}` —
  payload types, deserialized from `journal_entry` events.
- `skope::fs::daemon::LockFile` — discovery.
- `skope::fs::session::WorkspacePaths` — directory layout.
- `skope::plans::Plan`, `skope::backlog::Backlog` — for `welcome` and
  `*_updated` events.

No third-party TUI framework (no ratatui, no tui-rs). Single vertical
scrollback + bottom input line doesn't need widgets or a layout solver.
If we later add a real status bar or side panel, we promote to ratatui
the same way `design/13-frontend.md` plans to promote vanilla JS to
Svelte once the surface stops fitting.

## Tests

- Pure reducer tests in `src/tui/state.rs`: feed scripted `Event`
  sequences, assert rendered lines.
- Renderer tests in `src/tui/render.rs`: per-`EntryKind` snapshot of the
  produced lines (no terminal needed).
- Integration test in `tests/tui_smoke.rs`: starts an in-process daemon
  (same harness as `tests/common/mod.rs`), drives the TUI via a
  `run_with_io` entry that accepts generic readers / writers, and
  asserts on the captured output buffer. No real PTY required.

## Open questions

1. **OSC 8 hyperlinks** for `file://` image links. Cleaner-looking but
   not all terminals support them and they break copy-paste. Lean: leave
   them off in v0; add a `--osc8` flag later.
2. **Reasoning visibility.** v0 renders `agent_reasoning` collapsed
   (matches `web/app.js:987`). Revisit if users ask for a global toggle.
3. **Auto-spawn back-off.** Currently an 8 s poll; if the daemon's
   bootstrap grows we'll need a longer cap or a smarter signal (e.g.
   the daemon writing a "ready" marker to its log).
