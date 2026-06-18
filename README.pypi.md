# skope

LLM-native sandboxed Python session with a plan-first agent. A single
self-contained binary: local web UI and terminal UI over one WebSocket
protocol, a persistent Python kernel for cells, append-only on-disk session
state.

## Install

```sh
uv tool install skope     # or: pipx install skope / pip install skope
skope tui                 # terminal client; auto-spawns the daemon

uvx skope tui             # zero-install trial
```

Wheels are built for macOS (universal2) and Linux (x86_64, aarch64).

## Which Python runs your cells

skope runs Python cells with whatever `python3` is on PATH — **not** its own
install environment. Activate your project's environment first (or use
`uv run skope tui`) so cells see your packages. Override explicitly with
`--python /path/to/python`.

## License

Proprietary. © Probabl. All rights reserved.
