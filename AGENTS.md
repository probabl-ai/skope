# AGENTS (skope)

Applies repo-wide. Add child `AGENTS.md` files only when an area's rules
actually diverge from this one.

## Basic recipe

- Read the closest `AGENTS.md` for the area you touch.
- Read the relevant doc in `design/` before changing behavior it covers; if a
  doc is missing, write one (short, in the style of the existing ones) first.
- Keep scope tight: smallest change that solves the requested task. KISS.
- Run hooks/tests locally before opening a PR.
- Open focused PRs with `type(scope): imperative summary` titles.
- All CI checks must pass before merge.

## Style & workflow

- Avoid redundant comments that restate what obvious code already expresses.
- For repo tooling commands (build, test, lint), check `README.md` and the
  `justfile` at the repo root.
- Stack and dependency versions live in `Cargo.toml`, `Cargo.lock`, and
  `package.json` — do not duplicate them in docs.
- Do not add features that aren't in a design doc.
- v0 targets **macOS, Linux, and Windows dev**; CI runs on all three and must stay green.
  Linux is the production target (sandbox hardening comes later — see
  `design/core-ideas.md`). Do not add Linux-only code paths to the hot path
  without macOS and Windows fallbacks.
- Rust toolchain is **stable**; do not require nightly features.

## Rust

- One crate at the repo root for v0; split into a workspace only when a real
  reuse boundary appears.
- Error handling: **`anyhow` everywhere**. Add `thiserror` only when a public
  error type needs structured variants.
- No `unwrap()`/`expect()` in non-test code except in `main` glue with a clear
  message.
- Logging: **`tracing`** with structured fields. No `println!`/`eprintln!`
  outside the CLI front-end.
- Async runtime is **tokio**; do not introduce a second executor.
- Keep modules layered: `transport` (WS) → `core` (session/agent) →
  `kernel` (sandbox/exec) → `fs` (journal layer). Leaves used by
  `core`: `permissions` (gate around tool calls), `files` (read /
  glob / grep / create / edit / delete / move; pure functions over a
  workspace root), `snapshots` (pre-write copies under
  `.skope/sessions/<session-id>/snapshots/<step_id>/`). No upward calls.
- Public items get doc comments; internal helpers only when non-obvious.
- Run `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, and
  `cargo test` before pushing.

## Journal & on-disk state

- `.skope/sessions/<session-id>/journal.jsonl` is the source of truth;
  append-only.
- No database in v0.
- Handle-backed large payloads (`.skope/values/<handle>`) are deferred
  until a real writer lands; envelopes inline previews for now.
- Snapshots in `.skope/sessions/<session-id>/snapshots/<step_id>/` are
  written before every mode-B step; do not bypass.

## Protocol

- The daemon exposes WebSocket for skope clients and stateless MCP Streamable
  HTTP at `/mcp`. Do not add SSE, stdio MCP, or another daemon transport.
- Message shapes are defined once on the Rust side and mirrored in TS;
  changes go through `design/03-transport.md` first.
- Any client can issue any op; first response wins for approvals.

## Frontend (`web/`)

- v0: hand-written `index.html` + `app.js` + `style.css`, embedded into the
  Rust binary via `include_bytes!`. No Node, no bundler, no framework yet.
- A richer Svelte 5 + Vite + CodeMirror 6 frontend is planned (see
  `design/13`); promote to that only when the v0 surface is no longer enough.
- Keep components small; session state lives in the daemon and is mirrored
  through WS events.

## Tests

- Rust: unit tests next to code (`#[cfg(test)] mod tests`), integration tests
  under `tests/`.
- Add/extend tests for each behavior change; don't delete tests without
  explaining why in the PR.

## Commits

- Conventional commits: `feat(daemon): ...`, `fix(kernel): ...`,
  `docs(design): ...`.
- Pushes follow the same flow as commits: after committing, push in the
  same style. Pushing directly to `master`/`main` is fine for now (no PR
  required); this tightens once CI gating matters.
- Do not commit `.skope/` from example workspaces; it is per-user state.
- Never amend or force-push without explicit user request.
