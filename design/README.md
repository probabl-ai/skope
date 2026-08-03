# skope — design docs

Working notes that capture the design as we iterate. Read in order if you're new; skim individually if you're hunting for one decision.

## Reading order

| # | Topic | What it covers |
|---|---|---|
| [00](core-ideas.md) | Core ideas (original) | The original founding doc; sandbox + kernel + CodeAct |
| [01](01-architecture-overview.md) | Architecture overview | Three layers (kernel / agent / daemon / clients) |
| [02](02-journal-format.md) | Journal format | JSONL on disk, XML for LLM |
| [03](03-transport.md) | Transport | WebSocket, per-workspace daemon, multi-client |
| [04](04-agent-loop.md) | Agent loop | Plan-first, two modes (cell ⇄ file) |
| [05](05-autonomy-levels.md) | Autonomy levels | L1–L3 + always-gated commitments |
| [06](06-permissions.md) | Permissions | Tuple model, always-allow, cascade-reject |
| [07](07-skills.md) | Skills | Summaries in prompt, content on demand |
| [08](08-context-pipeline.md) | Context pipeline | Middleware chain, doom-loop, compaction |
| [09](09-venv-and-installs.md) | Venv and installs | uv + pixi, abstracted, in-place site reload |
| [10](10-skore-integration.md) | Skore integration | Project as evidential memory |
| [11](11-vscode-integration.md) | VS Code integration | Thin extension, webview, shared venv |
| [12](12-sub-agent-mode.md) | Sub-agent mode | Another agent as a WS client |
| [13](13-frontend.md) | Frontend | Svelte 5 + vite, single binary |
| [14](14-state-and-checkpoints.md) | State and checkpoints | No state ser v0, opt-in save/load v1 |
| [15](15-file-editing.md) | File editing | Read-before-edit, atomic, conservative replacers |
| [18](18-git-integration.md) | Git integration | Auto `git init`, plan-step commits, pre-commit hooks |
| [19](19-provider-validation.md) | Provider validation | Startup probe of API key + model id, disable on bad |
| [20](20-providers.md) | Providers | One provider per daemon; Anthropic + OpenAI Responses, selection |
| [21](21-provider-auth.md) | Provider auth | API key + ChatGPT-subscription OAuth (PKCE), token store |
| [22](22-turn-budget.md) | Turn budget & repetition guard | 64-turn windows × 3 soft resets, doom-loop detector |
| [24](24-tui.md) | TUI client (abandoned) | Historical terminal-client design; not in implementation scope |
| [25](25-sessions-and-kernel-reset.md) | Sessions and kernel reset | Workspace-wide session switching and clean kernel replacement |
| [26](26-mcp-bridge.md) | MCP bridge | Historical stdio bridge design; superseded by [31](31-mcp-daemon-endpoint.md) |
| [27](27-first-run-and-provider-setup.md) | First run and provider setup | Zero-friction daemon startup, login, config paths, uv/pixi |
| [28](28-remote-async-mcp.md) | Remote async over MCP | Historical bridge analysis; superseded by [31](31-mcp-daemon-endpoint.md) |
| [29](29-mcp-simple.md) | The simple MCP surface | Historical bridge surface; superseded by [31](31-mcp-daemon-endpoint.md) |
| [30](30-mcp-schema.md) | MCP wire schema | Historical bridge schema; superseded by [31](31-mcp-daemon-endpoint.md) |
| [31](31-mcp-daemon-endpoint.md) | MCP daemon endpoint | Stateless MCP HTTP hosted by `skope daemon`; supersedes the bridge docs |
| [32](32-context-rollover.md) | Context rollover | Two-stage validated handoff at task boundaries; emergency compaction as a last resort |
| [33](33-agent-harness.md) | Agent harness | Durable tool turns, retries, cancellation, and Hub compatibility |
| [34](34-provider-context.md) | Provider context | Run/context identity and provider-native state boundaries |
| [35](35-context-engine.md) | Context engine | Proposed durable transcript, recovery, safe-point rollover, and projection contracts |
| [36](36-context-reduction.md) | Context reduction | Exact budgeting and mandatory two-pass portable compaction |
| [37](37-provider-contexts.md) | Provider contexts | Durable private reasoning, native compatibility, and idle switching |
| [38](38-context-verification.md) | Context verification | Crash matrices, goldens, privacy tests, and delivery gates |
| [39](39-context-design-review.md) | Context design review | Five plan-and-critique cycles recorded as ten stages |
| [40](40-context-implementation-plan.md) | Context implementation (historical) | Superseded implementation model |
| [41](41-typed-session-log.md) | Typed session lifecycle | V1 event log, renders, usage, compaction, provider context, and rollover |

## What we believe

- **One binary, one transport, one session source of truth.** Skope is the daemon + embedded SPA + bundled Python helper, talking WebSocket. Session state lives in typed `session.jsonl` events; renders are disposable.
- **Plan-first agent, two modes.** Cells for exploration, files for codification. Same loop, same approval machinery.
- **Methodology in skills, mechanics in code.** Skills are markdown files the agent loads on demand. The skope binary doesn't bake the methodology in; it ships skills that encode it.
- **Skore is the substrate.** Reports, diagnosis, comparisons live in skore Project. The agent reads them; the LLM never sees raw report bytes.
- **Sandboxed Python kernel, long-lived.** One Python process per session, confined by Landlock + seccomp on Linux. Restart loses in-memory state; durable state survives on disk.
- **Take ideas from opencode, not the architecture.** Tool-define shape, permission tuples, doom-loop guard, skill loading. Skip SQLite, Effect, MCP, multi-session.

## What's deferred

- Branching / forking the journal (core-ideas.md).
- Multi-session per workspace.
- In-memory state serialization (opt-in checkpoints v1).
- AST-aware Python edits.
- Skore Hub remote sync.
- Multi-language kernels.

## How to update these docs

Append. Don't rewrite history without saying why. Each file is small enough to read top-to-bottom; if a section grows past ~200 lines, split it.

The doc tree is a record of design *decisions* — when we change a decision, write a new note explaining the change rather than editing the old one in place.
