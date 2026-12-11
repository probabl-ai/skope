# Desktop app

A native window for skope. A thin Tauri shell that starts the daemon for a
chosen workspace and shows the existing web UI in a webview. Same daemon, same
WebSocket protocol, same embedded `web/` assets; just a different frame.

## Why

Starting skope today means a terminal, `skope daemon`, and copying a URL into a
browser. A desktop app removes those steps for people who do not live in a
terminal, and gives skope its own window, Dock icon and quit behaviour.

The app is **a launcher and a frame**, not a second front-end. It never reads
the journal, talks the WS protocol, or links the daemon crate (`AGENTS.md`:
one crate at the repo root; a real boundary justifies a second crate, and this
is one: different dependencies, different build requirements, different
release cadence).

## Scope (v0)

In:

- New crate in `desktop/`, outside the root crate and not built by root CI.
  Own `Cargo.toml`, `Cargo.lock`, Tauri 2.
- Pick the workspace: the first CLI argument, else a native folder picker.
  Cancelling the picker quits.
- Start `skope daemon --workspace <dir> --http 127.0.0.1:<free port>` as a
  child process. The app picks a free loopback port itself and passes it, so
  it never parses daemon logs.
- Wait until the port accepts connections, then navigate the window to
  `http://127.0.0.1:<port>/`. Until then the window shows a static
  "starting" page (`desktop/ui/index.html`).
- Stop the daemon when the app exits.
- Find the `skope` binary from `SKOPE_BIN`, else next to the app executable,
  else the search path. The search path is `~/.local/bin`, `~/.cargo/bin`,
  `~/.pixi/bin`, `/opt/homebrew/bin` and `/usr/local/bin`, then the inherited `PATH`. The
  daemon gets the same `PATH` so it can find `uv`. This matters because an app
  started from Finder or the Dock inherits only a minimal `PATH`.
- A macOS `skope.app` bundle, unsigned, built locally with the Tauri CLI
  (`cargo install tauri-cli --version "^2" --locked`). Output is in
  `desktop/target/release/bundle/macos/`.
  - `just desktop-app` builds the root `skope` release binary and bundles it
    as a Tauri sidecar (`Contents/MacOS/skope`), via the extra config
    `desktop/tauri.bundle.conf.json`. The app finds it next to its own
    executable, so no separate `skope` install is needed.
  - `cd desktop && cargo tauri build --bundles app` builds a slim app without
    the sidecar; it needs `skope` on the search path. The sidecar lives in a
    separate config because `externalBin` makes every build, including plain
    `cargo run`, require the binary to exist.

Out:

- Bundling `uv`. The workspace environment is still created with `uv`
  (design 09), so `uv` must be installed on the machine.
- Installers (dmg, msi, deb), code signing, notarization, auto-update. The
  local `.app` is unsigned: fine on the machine that built it, but Gatekeeper
  blocks it once downloaded.
- Reusing an already running daemon for the workspace. v0 always starts its own
  and relies on the daemon's per-workspace lock to refuse a second one.
- Tray icon, global hotkeys, multiple windows, native menus beyond defaults.
- Any Tauri IPC. The webview loads a loopback page and is granted no
  capabilities, so the web UI cannot call into the shell.
- CI builds for the desktop crate (Linux needs WebKitGTK system packages).

## Behaviour

1. Resolve the workspace and the `skope` binary, and check that the workspace's
   environment manager is installed (`pixi` if the workspace has `pixi.toml` or
   `pixi.lock`, else `uv`). Fail with a native dialog if any is missing; for the
   manager, the dialog says what it is for and how to install it.
2. Reserve a free loopback port, spawn the daemon, poll the port (up to 180 s:
   the first run of a new workspace runs `uv sync`).
3. Navigate the window. If the daemon exits early or the wait times out, show a
   native error dialog and quit.
4. On exit, kill the daemon.

## Security

The daemon binds loopback only, as today. The webview origin is
`http://127.0.0.1:<port>` and has no Tauri capabilities. Any local process can
already reach the daemon's loopback port; the desktop app does not change that.

## Open questions

- Bundling `uv` (and a Python) so the app is fully self-contained.
- Whether to remember recent workspaces.
- Windows: `skope` resolves to `skope.exe`; verify the child is killed on exit.
