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

- Rust **stable** (pinned in `rust-toolchain.toml`)
- A C compiler (`libgit2`/`zlib` are built from vendored sources)
- Python on `PATH` at runtime (`python3`/`python` on Unix, `py`/`python` on Windows), or pass `--python`
- [`just`](https://github.com/casey/just) for repo recipes

## Quickstart

```sh
just build                              # cargo build
just run -- version                     # run the CLI
just run -- daemon --workspace . --debug
# → open http://127.0.0.1:8765/  (override with --http 127.0.0.1:N)
just run -- tui --workspace .           # terminal client; auto-spawns the
                                        # daemon on an OS-picked port if none
                                        # is running. Pass
                                        # --python / --http / --model /
                                        # --autonomy to forward to it.
                                        # See design/24-tui.md.
just check                              # fmt-check + clippy + tests
```

With `ANTHROPIC_API_KEY` set, the agent is enabled. The header has an L2/L3
autonomy toggle: at L2 the agent runs cells and edits files automatically
but always prompts on `file_delete`; at L3 everything inside the writable
allow-list is auto-allowed.

Writable scope: by default the **whole workspace** is writable, except
skope's own state and machine dirs (`.skope/`, `.git/`, `.venv/`,
`target/`, `node_modules/`, `dist/`, `build/`). Paths outside the
workspace are always refused. To clamp writes to specific subtrees, set
`writable` in `~/.skope/config.json`:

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

## Layout

- `src/` — Rust source (single crate at root for v0)
- `web/` — embedded static UI (`index.html`, `app.js`, `style.css`)
- `design/` — short design docs (read these before changing behavior)
- `AGENTS.md` — contribution rules (read first)
- `justfile` — repo recipes
