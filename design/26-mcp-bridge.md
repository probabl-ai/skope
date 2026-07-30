# MCP bridge (`skope mcp`)

Expose skope to **Claude Code** (and any MCP client) as a planning-aware
tool surface. The host LLM *drives* skope step by step: trigger a task,
read the proposed plan, decide each gate, and collect the results — while
skope's daemon stays up in the background and keeps the Python kernel
alive across every decision.

This is `design/12-sub-agent-mode.md` made concrete for one host. No new
daemon codepath: the bridge is a client that speaks skope's existing
`Op`/`Event` protocol (`design/03-transport.md`) on one side and MCP
(JSON-RPC) on the other.

> **Superseded in part.** The tool surface and outcome envelope below were
> replaced by `design/29-mcp-simple.md` (four tools, three states) with the
> wire reference in `design/30-mcp-schema.md`. What still holds here: the
> bridge-is-a-client model, gate semantics, terminal conditions, changeset
> assembly, and reconnect behavior. Read 29 and 30 before implementing.

## The mental model: skope *is* the subagent

The "subagent" the host drives is **skope itself** — a long-lived,
background, sandboxed Python agent with its own plan-first loop and a
persistent kernel. It is **not** a Claude Code `.claude/agents` persona,
so none of the one-shot-subagent / agent-teams constraints apply.

```
host LLM (driver + per-gate decider)
   │  MCP tools  (stdio JSON-RPC)
   ▼
skope mcp bridge   (long-lived; holds the WebSocket + a live Op::Subscribe)
   │  Op / Event   (WebSocket, UDS/TCP)
   ▼
skope daemon  ── BACKGROUND, persistent ──  Python kernel + journal + plan
```

The kernel lives in the **daemon**, which is per-workspace, auto-spawned,
and survives bridge reconnects (lock-file discovery re-attaches). When
the host approves a gate, the in-flight run resumes on the *same* kernel —
the namespace is never lost. The bridge holds an `Op::Subscribe` for the
whole session so it never misses an event between tool calls; the daemon
is the durable source of truth.

## Invocation

```bash
claude mcp add skope -- skope mcp --workspace /path/to/project
```

`skope mcp` is a new subcommand alongside `daemon` / `tui` / `login`. It:

1. Resolves or auto-spawns the daemon at **`--autonomy L2`** (so gates
   fire — see *Why L2* below), reusing `tui::resolve_or_spawn`.
2. Opens the WebSocket, sends `Op::Hello { client: "claude-code" }` and
   `Op::Subscribe { from: None }` (full replay → rebuilds state).
3. Serves MCP over stdio.

Like the TUI, MCP auto-spawn requests `127.0.0.1:0` unless an exact `--http`
address was supplied. Reattachment always uses the endpoint published in the
workspace lock; it never guesses the direct daemon's default port `8765`.
When MCP starts the daemon, it explicitly detaches the owned child so the
daemon and Python kernel survive bridge restarts. Detachment disables automatic
shutdown without leaking the Rust-side process handle.

## The one primitive: *advance to next checkpoint*

skope is event-driven and broadcast-based; MCP is request/response. Every
*advancing* tool is built on a single bridge operation:

> Send one `Op`, then read the `Event` stream — folding narration and the
> changeset as it goes — until a **terminal condition**, then return one
> **outcome envelope**.

Terminal conditions and their wire triggers:

| bridge sees | outcome `status` |
|---|---|
| `Event::PermissionPending` | `gate` — run **suspended** at a gate (still alive) |
| `JournalEntry(AgentTurn)` | `done` — run **finished** (loop exited) |
| `Event::AgentTurnBudgetExhausted` | `stopped`, reason `turn_budget_exhausted` |
| `Event::AgentRateLimited` | `stopped`, reason `rate_limited` |
| `JournalEntry(Error{source:"agent"})` / provider error | `stopped`, reason `agent_error` |

`AgentTurn` is the key fact: it is appended **exactly once per run**, after
the agent loop exits (`src/agent/run.rs` — the closing telemetry entry on
every termination path), *not* per provider turn. So it is the definitive
"run finished" marker. A **gate pause is distinct**: hitting a gate
suspends the run inside `dispatch_tool` awaiting the decision — it does
**not** emit `AgentTurn`. The two terminals never collide.

(`PlanFinished` is *not* a run-end signal — it fires only when the agent
explicitly calls `plan(op="finish")`, which many runs skip.)

## The outcome envelope (lean by design)

Advancing tools return a **compact index** — pointers and counts, no
bodies. Bodies (cell stdout, file diffs) are pulled on demand by the read
tools, so the host's context stays clean across a long run.

```jsonc
{
  "status": "gate" | "done" | "stopped",
  "since_id": "01J…",                 // journal cursor folded into this result
  "narration": "writing baseline script",   // short; full text only if asked

  // status=="gate" only:
  "gate": {
    "request_id": "r2",
    "kind": "plan" | "permission",                 // ← PermissionPending.plan
    "tool": "file_edit",                            // ← .tool
    "scope": "src/model.py",                        // ← .scope
    "rationale": "add holdout split",               // ← .rationale
    "allowed_decisions": ["allow_once","allow_session","allow_always","deny"],
    "plan_markdown": "# Plan\n…"                     // ← .plan_markdown (plan gates only; inline)
  },

  // status=="done" only:
  "summary": "catboost won, acc=0.84",   // final AgentText

  // status=="stopped" only:
  "reason": "turn_budget_exhausted" | "rate_limited" | "agent_error" | "cancelled",
  "detail": "…",

  // ALWAYS: compact index of work since the last checkpoint (delta, not history)
  "changed": {
    "files":  [ { "path":"experiments/01_baseline.py", "op":"create",
                  "lines_added":40, "lines_removed":0 } ],   // ← no diff body
    "cells":  [ { "id":"01J…", "ok":true, "exit_code":0 } ], // ← no stdout body
    "plan_progress": "2 done · 1 in_progress · 1 planned",
    "errors": 0
  }
}
```

Two deliberate choices:

- **`plan_markdown` is inline on plan gates.** The plan *is* the decision
  content and appears only at `plan.create` / `plan.finish` gates (not
  every step), so the host decides in one round-trip.
- **No pre-approval file diff.** At a `file_edit` gate the diff doesn't
  exist yet (it's computed post-approval). The host decides on
  `scope` + `rationale` + the plan step, and calls `skope_read_change`
  *after* approving if it wants to verify. Keeps context lean; no daemon
  change.

`changed` is the **delta since the last checkpoint**, so each step adds a
line or two, not the whole run. `skope_changes` gives the full picture on
demand.

## Tools

### Loop tools (advancing — return the envelope)

**`skope_task`** — start a run.
```jsonc
{ "type":"object", "properties": { "prompt": {"type":"string"} }, "required":["prompt"] }
```
Sends `Op::AgentRun { prompt }`, drains → envelope. Refuses (`isError`)
if a run is already in flight, or if the provider is `disabled`
(`Event::AgentProviderStatus`).

**`skope_resolve`** — decide the current gate and continue. *The heart of
the loop.*
```jsonc
{ "type":"object",
  "properties": {
    "request_id": {"type":"string"},
    "decision":   {"enum":["approve","deny","edit",
                           "allow_once","allow_session","allow_always"]},
    "content":    {"type":"string", "description":"edited plan.md markdown; required when decision==edit"}
  },
  "required":["request_id","decision"] }
```
Validates `request_id` against the pending gate and `decision ∈
gate.allowed_decisions`; otherwise `isError` with the allowed list. Maps
to the exact `Op` (below), drains → envelope. `edit` is **non-terminal**:
it returns a fresh `gate` outcome with the updated `plan_markdown`, still
pending.

**`skope_cancel`** — `Op::AgentCancel`; drains to the closing `AgentTurn`
→ `stopped` / `cancelled`.

### Read tools (non-advancing — pull bodies on demand)

| tool | input | returns | source |
|---|---|---|---|
| **`skope_read_cell`** | `cell_id` | code + stdout + stderr + exit_code + status | `CellExec.envelope` |
| **`skope_read_change`** | `path` | the diff / new-file head | `FileEdited` snapshot · `FileCreated` · `FileAuthored.diff` |
| **`skope_get_plan`** | — | full `plan.md` markdown + parsed steps + warnings | `Plan` / `Event::PlanUpdated` |
| **`skope_changes`** | `since?` | the compact index over a wider window | journal fold |
| **`skope_status`** | — | run state (`idle`/`running`/`gated`), pending gate, provider/autonomy/kernel, plan summary | `Op::Status` + cached events |

`skope_read_cell` is the "read cell" method: the loop result names *which*
cells ran and whether they passed; the host reads a cell's output only
when a result looks off or it needs the number. Cell bodies stay out of
context by default.

### Optional (off the plan loop)

- **`skope_run_cell`** `{code}` → `Op::CellRun`, returns the `cell_exec`
  envelope. Direct execution on the **live kernel** so the host can peek
  at state (`df.shape`, a variable) without a full agent run. Shares the
  single execution slot; refuses if a run/cell is in flight.
- **`skope_set_autonomy`** / **`skope_reset_kernel`** — admin escape
  hatches (`Op::SetAutonomy`, `Op::KernelReset`). Not part of the core
  loop.

## Decision → Op mapping (exact)

| `gate.kind` | `decision` | Op |
|---|---|---|
| `plan` | `approve` | `Op::ApprovePlan { request_id, action: Approve }` |
| `plan` | `deny` | `Op::ApprovePlan { request_id, action: Deny }` |
| `plan` | `edit` (+`content`) | `Op::EditPlan { request_id, content }` → re-returns gate |
| `permission` | `allow_once` | `Op::ApprovePermission { request_id, decision: AllowOnce }` |
| `permission` | `allow_session` | `… AllowSession` |
| `permission` | `allow_always` | `… AllowAlways` |
| `permission` | `deny` | `… Deny` |

Policy guidance (lives in the host's prompt, not the bridge):
`allow_session` for repeated in-allow-list writes (cuts round-trips — the
same tool+scope won't re-gate this session); `allow_once` for one-offs;
avoid `allow_always` in auto mode (it persists a rule to config across
sessions).

## Gates the host actually sees (at L2)

From the gate matrix (`design/16-planning.md`, `design/06-permissions.md`):

- **Plan gates** — `plan.create`, `plan.finish` (`gate.kind:"plan"`).
- **Permission gates** — `file_create` / `file_edit` / `file_delete` /
  `file_move` (`gate.kind:"permission"`).
- **Auto at L2 (never gate)** — `plan(op="update")` status flips,
  `cell_run`, `read` / `glob` / `grep`.

So the loop pauses only on *direction* and *file mutations*. Reads and
cell execution flow without interruption, keeping the decision count low.

## Changeset assembly (journal `EntryKind` → `changed` / read tools)

| field | source `EntryKind` |
|---|---|
| `files[]` op + line counts + rationale | `FileCreated` / `FileEdited` / `FileDeleted` / `FileMoved` |
| `files[]` commit (via `skope_changes`) | `GitCommit { outcome: Committed { sha } }`, keyed by step |
| `cells[]` ok / exit_code; bodies via `skope_read_cell` | `CellExec.envelope` (and `ScriptExec`) |
| `plan` steps / status / result / refs | `Plan` (from `PlanUpdated`) + `PlanCreated` / `PlanUpdated` / `PlanFinished` |
| `errors` count; detail via `skope_status` | `Error`, `GitCommitFailed`, `DoomLoop` |

All of it already exists in the journal — **no daemon change** for the
results surface. `FileEdited` even carries `lines_added` / `lines_removed`
and a `snapshot_step`, so `skope_read_change` reconstructs the diff from
the snapshot on demand.

## Modes: full auto vs supervised

The *mode* is host behavior, not a bridge feature. The daemon always runs
at L2; what differs is how the host answers a `gate`:

- **full auto** — the host applies its policy and resolves every gate
  itself via `skope_resolve`. No human is ever asked. (In a Claude Code
  subagent this is the only safe mode — see `design/12`; a subagent's
  `AskUserQuestion` reaches the human, not the parent.)
- **supervised** — the host escalates risky gates to the human (e.g.
  `AskUserQuestion`) and relays the answer back through `skope_resolve`.

The recommended policy rails mirror skope's own allow-list
(`design/06`): auto-approve reversible writes inside `src/**`,
`experiments/**`, `tests/**`; escalate (or deny) deletes, moves, writes
outside the allow-list, and `plan.create` / `plan.finish` (direction).

## Bridge state & reconnect

State held in-process: WS handle, `Op::Subscribe` cursor (`since_id`),
run state (`idle → running → gated(request_id) → …`), the pending gate,
and the folded `changed` index. On WS drop: reconnect →
`Op::Subscribe { from: since_id }` → replay rebuilds state (the daemon is
durable). On bridge restart (Claude Code respawns the stdio server):
re-attach via lock-file discovery, re-subscribe. **The kernel never dies**
through any of this — it belongs to the daemon.

Concurrency: the daemon runs one execution at a time. `skope_task` refuses
when a run is in flight; `skope_resolve` is valid only when a gate is
pending; `skope_run_cell` shares the single cell/script slot.

## End-to-end trace (full auto)

```
skope_task("compare 3 classifiers on data/train.csv")
  ← {status:"gate", gate:{kind:"plan",tool:"plan.create",
       allowed_decisions:["approve","deny","edit"], plan_markdown:"# Plan…"},
     changed:{plan_progress:"0 done · 4 planned"}}
host judges the plan in-policy →
skope_resolve("r1","approve")
  ← {status:"gate", gate:{kind:"permission",tool:"file_create",
       scope:"experiments/01_baseline.py",rationale:"baseline script"},
     narration:"writing baseline", changed:{}}
in allow-list, reversible →
skope_resolve("r2","allow_session")        # later experiments/* writes won't re-gate
  ← {status:"gate", gate:{kind:"permission",tool:"file_edit",scope:"src/model.py"}, …}
skope_resolve("r3","allow_session")
  … cells run auto; kernel accumulates df + fitted models …
  ← {status:"done", summary:"catboost won, acc=0.84",
     changed:{ files:[{path:"experiments/01_baseline.py",op:"create",lines_added:40}],
               cells:[{id:"01J…",ok:true,exit_code:0}],
               plan_progress:"3 done" }}
# host pulls detail only if needed:
skope_read_cell("01J…")  → full stdout
skope_changes()          → files[] with commit SHAs, full plan steps
```

## Packaging

Ship as a Claude Code **plugin** for one-line install: `.mcp.json`
pointing at `skope mcp`, plus an optional `/skope` slash command. **No
`.claude/agents` subagent is required** — skope is the subagent. A host
that wants context isolation can still spawn its own subagent scoped to
`mcp__plugin_skope_skope__*`, but that's the host's choice, not part of
this design.

## What this is not

- **It is not a second agent.** The bridge has no LLM and no policy. It
  translates `Op`/`Event` ↔ MCP and folds the journal. All judgment
  (which gate to approve, when to ask a human) lives in the host.
- **It is not skope consuming MCP.** skope's internal agent still has no
  MCP client and one tool — "run code" (`core-ideas.md`). This exposes
  skope *as* an MCP server; the philosophy is intact.
- **It is not a streaming surface.** Results batch at checkpoint
  boundaries (gate / done), matching `design/12`'s lean: token-level
  streaming is internal noise the host doesn't need.
- **It requires no daemon changes.** Run-end detection uses the existing
  `AgentTurn` entry; results come from existing journal entries; gates use
  the existing `PermissionPending` → `ApprovePlan` / `ApprovePermission` /
  `EditPlan` ops.

## Open questions (deferred)

1. **Diff-before-deciding.** v0 reviews file diffs *after* approval
   (`skope_read_change`). If rationale-level approval proves too coarse, a
   `preview: Option<String>` on `Event::PermissionPending` (the proposed
   diff at gate time) would let the host review before approving. Small
   daemon change; deferred until the lean path shows a gap.
2. **WebSocket MCP transport.** v0 is stdio. `"type":"ws"` would let a
   remote host attach to a shared daemon; defer until there's a remote
   use case (auth lands with `design/12`'s v1 bearer token).
3. **Multi-client decisions.** A human in the browser and the host can
   both answer gates (first-response-wins, per `design/03`). Useful for
   "host runs, human watches" — no bridge work needed, but worth a test.
