# skope

LLM-native sandboxed notebook with a plan-first agent. Single Rust binary,
WebSocket transport, append-only on-disk state.

Design docs live in [`design/`](design/README.md). Contribution rules live in
[`AGENTS.md`](AGENTS.md).

## Status

v0, walking skeleton. macOS dev only.

## Requirements

- Rust **stable** (pinned in `rust-toolchain.toml`)
- [`just`](https://github.com/casey/just) for repo recipes

## Quickstart

```sh
just build                              # cargo build
just run -- version                     # run the CLI
just run -- daemon --workspace . --debug
# → open the URL printed under "daemon listening (HTTP/WS)"
just check                              # fmt-check + clippy + tests
```

## Layout

- `src/` — Rust source (single crate at root for v0)
- `web/` — embedded static UI (`index.html`, `app.js`, `style.css`)
- `design/` — short design docs (read these before changing behavior)
- `AGENTS.md` — contribution rules (read first)
- `justfile` — repo recipes
