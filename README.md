# skope

LLM-native sandboxed Python session with a plan-first agent. Single Rust binary,
WebSocket transport, append-only on-disk state.

Design docs live in [`design/`](design/README.md). Contribution rules live in
[`AGENTS.md`](AGENTS.md).

## Status

v0, walking skeleton. Builds and tests on macOS and Linux (CI covers both).
No sandbox yet on either platform — the kernel runs as a plain subprocess;
Landlock + seccomp confinement on Linux is the production target
(see `design/core-ideas.md`).

## Install

skope ships as a PyPI wheel — a self-contained binary, no Rust toolchain
needed. **Not published yet**: the `release` workflow builds the wheels as CI
artifacts only; until the first PyPI release, install from source below. The
target UX:

```sh
uv tool install skope     # or: pipx install skope / pip install skope
skope tui                  # opens a terminal client (auto-spawns the daemon)

uvx skope tui              # zero-install trial
```

skope runs Python cells with whatever `python3` is on PATH, **not** its own
install env — so activate your project's environment first (or use
`uv run skope tui`) to give cells access to your packages. Override explicitly
with `--python /path/to/python`. See [design/25-packaging.md](design/25-packaging.md).

## Requirements (development)

- Rust **stable** (pinned in `rust-toolchain.toml`)
- A C compiler (`libgit2`/`zlib` are built from vendored sources)
- `python3` on `PATH` at runtime (or pass `--python`)
- [`just`](https://github.com/casey/just) for repo recipes

## Quickstart (from source)

```sh
just build                              # cargo build
just run -- version                     # run the CLI
just run -- daemon --workspace . --debug
# → open http://127.0.0.1:8765/  (override with --http 127.0.0.1:N)
just run -- tui --workspace .           # terminal client; auto-spawns the
                                        # daemon if none is running. Pass
                                        # --python / --http / --model /
                                        # --autonomy to forward to it.
                                        # See design/24-tui.md.
just check                              # fmt-check + clippy + tests
```

With `ANTHROPIC_API_KEY` set, the agent is enabled. The header has an L2/L3
autonomy toggle: at L2 the agent runs cells and edits files automatically
but always prompts on `file_delete`; at L3 everything inside the writable
allow-list is auto-allowed.

Writable allow-list (hardcoded v0):

- `src/**`, `experiments/**`, `tests/**`
- `data/README.md`, `pyproject.toml`, `.gitignore`

Anything outside this list is hard-denied (no prompt, no override). In
particular `.skope/` (where skope keeps its own state) is off-limits.
The model can force a prompt at any level by setting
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
