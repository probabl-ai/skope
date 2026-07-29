# First run and provider setup

The normal setup is two commands:

```text
skope login
skope daemon
```

`login` connects or reconnects one provider. `daemon` uses the current
directory as its workspace, prepares its Python environment, and prints the
Web UI URL. The browser is not opened automatically. The TUI is not part of
this flow and is scheduled for removal.

## Login

With an interactive terminal, `skope login` presents:

```text
1. Probabl
2. Anthropic
3. OpenAI Subscription
4. OpenAI
5. Custom
```

An explicit provider skips the menu (`skope login probabl`). API keys are read
from a hidden prompt, stdin (`--api-key-stdin`), or a named environment
variable (`--api-key-env NAME`). Secrets are never accepted in argv.

There are no status or logout commands. Repeating login replaces that
provider's stored credential and makes it the default.

### Machine mode

Login detects non-interactive and agent callers. Machine mode never prompts
and writes one JSON result to stdout. It is selected when stdin/stderr is not
a terminal, a CI marker is present, or an agent marker is present. Generic
markers are `AI_AGENT` and `AGENT`; supported vendor markers cover OpenCode,
Claude Code, Codex, Gemini CLI, Cursor, Cline, Augment, Antigravity, TRAE,
Qoder, OpenClaw, and Junie. `SKOPE_INTERACTIVE=1` forces the wizard when a
terminal exists; `SKOPE_NONINTERACTIVE=1` forces machine mode.

OpenAI Subscription uses the existing browser PKCE flow and therefore reports
`interaction_required` in machine mode.

## Providers

| ID | User label | Wire protocol | Credential |
|---|---|---|---|
| `probabl` | Probabl | OpenAI Chat Completions | bearer API key |
| `anthropic` | Anthropic | Anthropic Messages | `x-api-key` |
| `chatgpt` | OpenAI Subscription | Codex Responses | OAuth |
| `openai` | OpenAI | OpenAI Chat Completions | bearer API key |
| `custom` | Custom | OpenAI or Anthropic | protocol API key |

Probabl is a named profile over the existing OpenAI implementation. Its
default base URL is `https://inference.eks.probabl.dev/v1` and its default
model is `openrouter/openai/gpt-5.6-luna`; it honors `PROBABL_API_KEY` and
`PROBABL_BASE_URL`.

Custom supports one profile in v0. It requires `protocol` (`openai` or
`anthropic`), `base_url`, and `model`. Arbitrary headers and auth schemes are
out of scope.

Provider selection is explicit CLI flag, then configured default, then the
only available credential. With no credential the daemon still starts with
the agent disabled. Successful login stores the credential and updates only
the relevant config fields.

## Global files

Defaults:

| Platform | Root |
|---|---|
| macOS and Linux | `${XDG_CONFIG_HOME:-$HOME/.config}/skope` |
| Windows | `%APPDATA%\skope` |

`SKOPE_HOME` overrides the root. A missing config file means built-in defaults;
no empty file is created. Login creates `auth/<provider>.json` and a minimal
`config.json` containing the selected default (and custom profile when used).

There is no migration from the pre-release `~/.skope` root. A user with the old
layout runs `skope login` again.

Config and auth updates use sibling temporary files and atomic replacement. The
temporary file is created mode 0600 on Unix, so a credential is never readable
by anyone else, not even between write and rename. Auth directories are mode
0700. Windows uses the inherited user ACL under `%APPDATA%`.

## Python environment

`--python` remains an explicit escape hatch. Otherwise:

1. Reject a workspace containing both `uv.lock` and `pixi.lock`.
2. Select pixi for `pixi.toml`, `pixi.lock`, or `[tool.pixi]`.
3. Select uv otherwise.
4. For uv without `pyproject.toml`, run `uv init`, then `uv sync`.
5. For an existing uv project, run `uv sync`.
6. For pixi, run `pixi install`.
7. Spawn the concrete environment interpreter directly.

Skope does not install uv, pixi, or Python. It leaves Python download policy to
the selected manager. A missing manager produces only a concise not-found
error.

## Daemon output

`skope daemon` uses the exact current directory unless `--workspace` is set.
After startup it reports the workspace, environment interpreter, provider,
and actual Web UI URL. It does not open a browser.

## TUI removal

No new setup behavior is added to the TUI. Before deleting it, daemon
discovery/spawn code used by MCP moves from `tui` to a neutral client module.
The Web UI, WebSocket transport, daemon, and MCP remain.
