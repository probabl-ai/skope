> **Research preview.** skope is early and changing fast. There is no sandbox
> yet: Python cells and agent edits run as your user, so do not point it at a
> workspace or credentials you cannot afford to lose. Commands, protocol
> messages and the on-disk journal format may change without notice.

# skope

A Python session you share with an AI agent. One persistent kernel, an approval
gate on every write, and an append-only journal of everything that happened.
Use it from the built-in web UI, or let Claude Code or OpenCode drive the same
session over MCP.

Not a notebook. A journal.

## Install

```sh
uv tool install skope     # or: pipx install skope / pip install skope
skope daemon              # current directory is the workspace

uvx skope daemon          # zero-install trial
```

The daemon prints a Web UI URL and an MCP endpoint (`/mcp`). Run `skope login`
first to connect a model provider.

Wheels are published per platform; if none matches yours, `pip` fails with "no
matching distribution" (there is no source distribution).

## Which Python runs your cells

skope runs Python cells with whatever `python3` is on PATH, **not** its own
install environment. Activate your project's environment first (or use
`uv run skope daemon`) so cells can import your packages. Override explicitly
with `--python /path/to/python`.

## License

Proprietary. © Probabl. All rights reserved.
