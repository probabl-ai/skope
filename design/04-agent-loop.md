# Agent loop

Status: behavior retained. Session event and context lifecycle details are
superseded by [41](41-typed-session-log.md).

Plan-first. Two modes: cell exploration (Mode A) and file authoring (Mode B). The agent decides which to use; the loop dispatches both through the same machinery.

## The loop

```
1. User intent → append `user_intent` entry
2. Bootstrap context:
     - read recent journal entries
     - read plan/PLAN.md
     - read data/README.md if it exists
     - list skore Project keys
3. Build context (XML) via the middleware chain
4. LLM call → assistant turn
5. If tool calls in turn:
     for each tool call:
       - check permission (auto-allow, ask, deny)
       - if approval needed → wait
       - dispatch tool, append result to journal
     loop to step 3
   Else:
     turn complete; idle until next user intent
```

Same loop runs at every autonomy level. Levels change *what gets gated*, not loop structure.

## Two modes

### Mode A — cell exploration

For discovery, EDA, debugging, "is this idea alive". Code lives in cells; state lives in the kernel; outputs are envelopes.

Tools used:
- `cell.exec(code)` — run Python in the kernel
- `read(path)`, `glob(pattern)`, `grep(pattern, ...)` — filesystem
- `skill(name)` — load a SKILL.md
- `skore.*` helpers (in-kernel module)

Cheap, fast, ephemeral. Permission gate is light (allow by default at most levels).

### Mode B — file authoring

For things that are *settled*: feature transforms, model factories, metric helpers. Code goes into `.py` files in the workspace.

Tools used:
- `file.author(path, content, rationale)` — create or replace
- `file.edit(path, old_string, new_string, rationale)` — surgical edit
- `commit(message)` — git commit (autonomy L2+)

Stronger gates:
- Diff computed and shown
- Ruff syntax-check before write
- Read-before-edit enforced
- Atomic write (temp + rename)
- Pre-step filesystem snapshot

## How the agent decides which mode

Two signals:

1. **User says "save this" / "codify"** → agent proposes a Mode B step.
2. **Agent notices repetition** (same code pattern across cells) → proposes codification as a follow-up plan step at end-of-iteration.

The decision-to-codify is always a visible plan step. At L1 it requires approval; at L2+ it auto-approves but appears in the activity log.

## Plan-first contract

Every meaningful intent starts with a plan:

1. User intent arrives.
2. Agent emits `plan_proposed` with steps (each a `cell` or `file_author` or `skill` invocation).
3. Approval (per autonomy level).
4. Execute steps; envelopes append to journal.
5. End-of-plan: agent emits a summary turn; may propose follow-up plan.

A plan is not a contract on *what code to write* — it's a contract on *what kinds of actions happen*. The agent can change individual cells/files within the plan based on outputs, but cannot escalate from Mode A to Mode B without a new plan.

## Bootstrap on every invocation

The agent has no in-process memory between sub-agent invocations or daemon restarts. It re-bootstraps each turn:

- `journal.jsonl` → recent entries (subject to context budget)
- `plan/PLAN.md` → narrative methodology state
- `skore Project` → list of experiments, last diagnosis
- `data/README.md` → data audit summary

All durable state lives on disk. The agent loop reads what it needs and builds context fresh.

## What the loop does *not* own

- **Persistence** — daemon owns `journal.jsonl` writes.
- **Kernel** — daemon spawns and supervises it.
- **UI** — clients render journal entries.
- **Approval routing** — daemon broadcasts requests, collects first response.

The loop is pure logic: `(journal state, user intent) → tool calls → journal entries`.

## Open questions

1. **Reasoning streaming**: do we expose provider reasoning chunks (`agent_reasoning`) or only final text? (Lean: expose, model providers stream them and they're useful for debugging.)
2. **Tool call ordering within a turn**: parallel or sequential? (Lean: sequential v0; parallel is opencode-style and adds complexity.)
3. **Mid-plan replanning**: if a cell fails, does the agent revise the plan in-place or emit a new `plan_proposed`? (Lean: new plan_proposed; keeps history honest.)
