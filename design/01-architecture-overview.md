# Architecture overview

Status: architecture retained. Session persistence and lifecycle details are
superseded by [41](41-typed-session-log.md).

Three layers. One binary. One transport.

```
┌──────────────────────────────────────────────────┐
│  Clients (all WebSocket)                         │
│  • web UI       (embedded Svelte SPA)            │
│  • VS Code      (extension hosting the SPA)      │
│  • sub-agent    (another agent driving skope)    │
└──────────────────────────────────────────────────┘
                       │
                  WebSocket
                       │
┌──────────────────────────────────────────────────┐
│  Daemon (per workspace, Rust)                    │
│  • owns journal.jsonl (append-only)             │
│  • fans events out to all connected clients      │
│  • routes approvals from any client              │
│  • per-workspace; auto-spawned on first connect  │
└──────────────────────────────────────────────────┘
                       │
┌──────────────────────────────────────────────────┐
│  Agent core                                      │
│  • plan-first loop                               │
│  • two modes: cell exploration ⇄ file authoring  │
│  • autonomy levels L1–L3                         │
│  • skills loaded from disk on demand             │
│  • context built via middleware chain            │
└──────────────────────────────────────────────────┘
                       │
              fd 3/4 JSON-newline
                       │
┌──────────────────────────────────────────────────┐
│  Kernel (long-lived sandboxed Python)            │
│  • workspace's uv venv                           │
│  • Landlock + seccomp on Linux                   │
│  • dev-mode (no confinement) on macOS            │
└──────────────────────────────────────────────────┘
```

## Layer responsibilities

**Kernel.** One Python process per session, started inside the workspace's uv venv and confined by Landlock + seccomp. Reads exec commands on fd 3, writes envelopes on fd 4. Owns the Python namespace, nothing else.

**Agent core.** Drives the loop: builds context, calls the LLM, dispatches tool calls, processes envelopes. Owns the methodology — plan-first, two modes, autonomy levels, skill loading, doom-loop detection. Stateless across restarts (rebuilds from journal.jsonl + plan/PLAN.md + skore Project).

**Daemon.** Per-workspace process. Owns the journal file, the WebSocket server, and the kernel. Receives commands from clients, broadcasts events to clients, persists everything as JSONL.

**Clients.** Pure views over the WebSocket stream. Web UI, VS Code webview, and sub-agent hosts all speak the same protocol; none of them holds privileged state.

## Why this shape

- **One binary.** Rust daemon + embedded Svelte SPA + bundled skope-runtime Python module. Users `skope` and a browser opens.
- **One transport.** WebSocket for everything. No HTTP+SSE split, no stdio sub-agent variant. Same wire for web, VS Code, sub-agent.
- **One source of truth on disk.** `journal.jsonl` is the chat, the audit trail, and the session state. No database.
- **Stateless agent.** All durable state lives on disk. The agent core re-bootstraps from disk on every invocation, which means compaction is cheap, multi-session is trivial, and sub-agent mode requires no special context.

## What lives where

| Concern | Layer |
|---|---|
| Python execution + sandbox | kernel |
| LLM provider, prompts, skills | agent core |
| Approval routing, event fan-out | daemon |
| Journal persistence | daemon (writes `journal.jsonl`) |
| UI rendering | clients |
| Workspace venv detection | daemon (uv only in v0) |
| Skore Project | agent core writes; daemon doesn't care |
| File authoring | agent core proposes; daemon gates via permissions |

## What this is not

- Not a Jupyter compatibility layer.
- Not a database-backed multi-session service.
- Not a multi-tenant cloud product.
- Not a generic agent host. The methodology is DS-shaped.
