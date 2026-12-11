> [!WARNING]
> **Research preview.** skope is early and changing fast. There is no sandbox
> yet: Python cells and agent edits run as your user, so do not point it at a
> workspace or credentials you cannot afford to lose. Commands, protocol
> messages and the on-disk journal format may change without notice.

# skope

A Python session you share with an AI agent. One persistent kernel, an approval
gate on every write, and an append-only journal of everything that happened.
Use it from the built-in web UI, or let Claude Code or OpenCode drive the same
session over MCP.

## What works today

- **Persistent Python kernel** shared by you and the agent; cells run against
  one long-lived namespace.
- **Append-only journal** per session under `.skope/sessions/`: every cell,
  edit and approval is recorded and can be read back.
- **Approval gate** with L2/L3 autonomy levels, a writable allow-list, and a
  snapshot before every write.
- **Web UI and MCP endpoint** (`/mcp`) served by one local daemon.
- **Provider login** for Probabl, Anthropic, OpenAI, or a custom compatible
  endpoint.

## Where it is going

Landlock + seccomp confinement of the kernel on Linux, and a plan-first agent
workflow. These are design goals, not shipped features. See
[`design/core-ideas.md`](design/core-ideas.md) and the rest of
[`design/`](design/README.md). Contribution rules live in
[`AGENTS.md`](AGENTS.md).

## Status

**🚧 Experimental**. Builds and tests on macOS, Linux, and Windows (CI covers
all three). The PyPI release currently ships a macOS arm64 wheel only.

## Requirements

- [`uv`](https://docs.astral.sh/uv/) for the default workspace environment,
  or pixi for a pixi workspace
- Rust stable, a C compiler, and `just` only when building from source

## Install

skope ships as a PyPI wheel — a self-contained binary:

```sh
uv tool install skope     # or: pip install skope
skope tui                  # opens a terminal client (auto-spawns the daemon)

uvx skope tui              # zero-install trial
```

skope runs Python cells with whatever `python3` is on PATH, **not** its own
install env — so activate your project's environment first (or use
`uv run skope tui`) to give cells access to your packages. Override explicitly
with `--python /path/to/python`.

## Quickstart

```sh
skope login                             # connect a provider (optional)
skope daemon                            # current directory is the workspace
# Open the Web UI URL printed by the daemon.
```

The daemon hosts both the Web UI and MCP endpoint. The printed URLs are:

```text
http://127.0.0.1:<port>/       Web UI
http://127.0.0.1:<port>/mcp    MCP
```

For a remote workspace, forward the daemon port over SSH:

```sh
ssh -L 8765:127.0.0.1:8765 user@remote-host
```

Then configure Claude Code with `claude mcp add --transport http skope
http://127.0.0.1:8765/mcp`, or add the same URL as a remote MCP server in
OpenCode. Keep `skope daemon` running in the remote SSH session.

`skope login` supports Probabl, Anthropic, OpenAI Subscription, OpenAI, and
one custom OpenAI- or Anthropic-compatible endpoint. In agent/CI shells, pass
the provider explicitly and supply its key through stdin or an environment
variable; the command returns JSON and never prompts.

With a provider configured, the agent is enabled. The header has an L2/L3
autonomy toggle: at L2 the agent runs cells and edits files automatically
but always prompts on `file_delete`; at L3 everything inside the writable
allow-list is auto-allowed.

Writable scope: by default the **whole workspace** is writable, except
skope's own state and machine dirs (`.skope/`, `.git/`, `.venv/`,
`target/`, `node_modules/`, `dist/`, `build/`). Paths outside the
workspace are always refused. To clamp writes to specific subtrees, set
`writable` in `${XDG_CONFIG_HOME:-~/.config}/skope/config.json` on macOS/Linux
or `%APPDATA%\skope\config.json` on Windows:

```json
{ "writable": ["src/", "notebooks/", "pyproject.toml"] }
```

With a list set, anything outside it is hard-denied (no prompt, no
override). The model can force a prompt at any level by setting
`require_approval: true` on a write tool call.

## Tools (v0)

| Tool | Purpose |
|---|---|
| `cell_run` | Run a Python cell on the persistent kernel. |
| `read` | Read a workspace file (with optional 1-indexed line range). |
| `glob` | List files matching a `*` / `**` / `?` pattern. |
| `grep` | Regex search across the workspace. |
| `file_create` | Create a new file inside the allow-list. |
| `file_edit` | Replace one exact substring; read-before-edit enforced. |
| `file_delete` | Delete a file; prompts at L2, auto at L3. |
| `file_move` | Move/rename a file; both ends must be in the allow-list. |

Every write tool snapshots the prior state under
`.skope/sessions/<session-id>/snapshots/<step_id>/` for future revert support.

Long agent sessions roll over automatically between top-level tasks. Skope
keeps the prior session journal and writes the validated handoff artifact under
`.skope/sessions/<session-id>/handoffs/`.

## Desktop app (experimental)

A native window that starts the daemon for a folder you pick and shows the web
UI. Needs `skope` installed. Build from source (see
[`design/34-desktop-app.md`](design/34-desktop-app.md)):

```sh
cd desktop && cargo run            # folder picker
cd desktop && cargo run -- ~/work  # or pass the workspace
```

For a double-clickable `skope.app` with the `skope` binary bundled inside
(unsigned, local use; still needs `uv`):

```sh
cargo install tauri-cli --version "^2" --locked
just desktop-app
open desktop/target/release/bundle/macos/skope.app
```

## Layout

- `src/` — Rust source (single crate at root for v0)
- `web/` — embedded static UI (`index.html`, `app.js`, `style.css`)
- `desktop/` — Tauri desktop shell (separate crate)
- `design/` — short design docs (read these before changing behavior)
- `AGENTS.md` — contribution rules (read first)
- `justfile` — repo recipes

## Development

```sh
just build
just check
```
