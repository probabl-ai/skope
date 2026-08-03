# VS Code integration

Status: integration direction retained. Session persistence is superseded by
[41](41-typed-session-log.md).

A thin VS Code extension. Skope's daemon does the heavy lifting; the extension is a webview host + a few commands.

## What the extension does

1. **Spawns or attaches** to the skope daemon for the open workspace (reads `daemon/lock`).
2. **Registers a custom editor** for `.skope` journal files. Opening one renders skope's embedded SPA inside a VS Code webview.
3. **Writes `.vscode/settings.json`** on first launch (prompted) to set `python.defaultInterpreterPath` to the workspace venv's interpreter.
4. **Provides commands** in the palette: "skope: open session", "skope: new cell", "skope: codify cell to file".
5. **Forwards approvals** when the webview is the active client — same WebSocket protocol as a browser.

## What the extension does *not* do

- No custom language server. VS Code's existing Python extension (Pylance/Pyright) handles hover, completion, type-checking. Skope just makes sure VS Code points at the same venv the kernel runs in.
- No custom protocol. The webview opens a WebSocket via the path in `daemon/lock`, same as a browser.
- No file-format translation. Files are files; cells are stored in `.skope/sessions/<session-id>/journal.jsonl`; user-edited `.py` files are visible in VS Code's normal explorer.

## Workspace-shared substrate

Skope kernel + VS Code Python extension + the user's editor all look at the **same files in the same venv**. No sync protocol.

- Agent writes `src/features.py` → VS Code's file watcher sees it.
- User edits `src/features.py` in VS Code → kernel re-imports on next cell run.
- Both see the same packages because both use the workspace's `.venv`.

This is the cleanest possible VS Code integration: cooperate via the filesystem.

## Lifecycle

```
VS Code opens workspace
         │
         ▼
extension checks daemon/lock
         │
   ┌─────┴─────┐
   ▼           ▼
exists?    spawn skope --daemon
   │           │
   ▼           ▼
attach     wait for lock, attach
   │           │
   └─────┬─────┘
         ▼
register custom editor for .skope files
listen for "open session" command
```

Closing VS Code doesn't kill the daemon (other clients may be connected). The daemon idle-shuts-down after N minutes when no clients remain.

## First-run experience

On first launch in a workspace:

1. Extension detects `pyproject.toml` + `uv.lock` (or prompts to `uv init`).
2. Daemon starts, picks the interpreter.
3. Extension prompts: "Set VS Code Python interpreter to `.venv/bin/python`?" with "always do this for skope workspaces" checkbox.
4. On yes, writes `.vscode/settings.json` (merging with anything already there).

## Multi-client coexistence

VS Code and a browser tab can be open at the same time, both connected to the same daemon. Both render the same session live; either can approve.

## Webview considerations

VS Code webviews have:
- No direct filesystem access (have to ask the extension).
- Restricted network (no arbitrary `fetch`).
- Their own CSP.

Skope's SPA already talks WebSocket to localhost; webview restrictions don't change that flow. Static assets are loaded via VS Code's webview asset URI scheme.

## Open questions

1. **Session file extension** — `.skope` or `.skope.jsonl`? (Lean: `.skope` as the custom-editor target; the file is JSONL underneath.)
2. **One workspace, multiple sessions** — v0 is one session. If we add multi-session, the VS Code editor opens whichever file the user clicked. Daemon handles routing.
3. **Webview vs. native panel** — webview is the standard path; native panel would need a Java/Electron rewrite. (Lean: webview always.)
4. **Settings sync** — do we expose skope's per-workspace settings in VS Code's settings UI? (Lean: no v0; edit `daemon/config.toml` directly.)
