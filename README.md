# skope

LLM-native sandboxed Python session with a plan-first agent. Single Rust binary,
WebSocket transport, append-only on-disk state.

Design docs live in [`design/`](design/README.md). Contribution rules live in
[`AGENTS.md`](AGENTS.md).

## Status

v0, walking skeleton. Builds and tests on macOS, Linux, and Windows (CI covers all three).
No sandbox yet on any platform — the kernel runs as a plain subprocess;
Landlock + seccomp confinement on Linux is the production target
(see `design/core-ideas.md`).

## Requirements

- [`uv`](https://docs.astral.sh/uv/) for the default workspace environment,
  or pixi for a pixi workspace
- Rust stable, a C compiler, and `just` only when building from source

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

## Layout

- `src/` — Rust source (single crate at root for v0)
- `web/` — embedded static UI (`index.html`, `app.js`, `style.css`)
- `design/` — short design docs (read these before changing behavior)
- `AGENTS.md` — contribution rules (read first)
- `justfile` — repo recipes

## Development

```sh
just build
just check
```
