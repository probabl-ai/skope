# Turn budget & repetition guard

Status: budget behavior retained. Session event names and lifecycle integration
are superseded by [41](41-typed-session-log.md).

The agent loop has two safety mechanisms that bound work per user prompt:
a **tool-iteration budget** that limits how many turns the model gets
before the loop forces a self-review, and a **repetition guard** that
catches loops the iteration counter alone wouldn't notice.

Both are advisory — they shape the model's behavior via injected user
messages — except for the final budget exhaustion, which terminates the
run cleanly (not as an error).

## Budget windows

Per `run_agent` invocation:

- **`MAX_ITERATIONS = 64`** tool calls per window.
- **`MAX_RESETS = 3`** soft resets allowed before the loop terminates.
- Total ceiling: `64 × 4 = 256` tool calls per user prompt.

Every tool call costs exactly one iteration — `plan`, `backlog`, `read`,
`glob`, file edits, everything. Older revisions exempted `plan` (and
briefly `backlog`); both exemptions hid bugs (an entry-less
`backlog(op="read")` could spin invisibly), so the rule is now uniform:
**one call, one iteration**.

### What a soft reset does

When `iterations >= MAX_ITERATIONS` and `resets_used < MAX_RESETS`:

1. Append `EntryKind::TurnBudgetReset { iterations_used, resets_remaining }`.
2. Append a `UserIntent` nudge telling the model the budget was spent and
   asking it to review the plan, summarize, and prefer finishing a step
   over new exploration.
3. Emit `LiveEvent::AgentTurnBudgetReset` so the frontend can show a
   non-error budget banner.
4. `iterations = 0`, `doom.reset()`, increment `resets_used`, `continue`
   the loop.

Traces (`ToolCallTrace`) are **not cleared** — a reset means "budget
spent for this window", not "forget what you learned". `dedupe_unchanged_reads`
keeps the trace list bounded.

### What full exhaustion does

When `iterations >= MAX_ITERATIONS` and `resets_used >= MAX_RESETS`:

1. Append `EntryKind::TurnBudgetExhausted { total_iterations, resets_used }`.
   This is explicitly **not** an `Error` entry — the run stopped because
   the configured budget was spent, not because anything failed.
2. Emit `LiveEvent::AgentTurnBudgetExhausted`.
3. Break the loop. The session stays alive; the user can send a new
   prompt to resume work. The journal (the agent's memory) carries
   forward unchanged.

## Repetition guard

The detector observes one outcome-class key per tool call, derived by
`doom_key_for_outcome`:

- `tool_name::error` when the tool returned `is_error = true`.
- `tool_name::empty` for `glob` / `grep` with zero matches.
- `tool_name::ok` otherwise.

Keying on the outcome class (not raw arguments) catches the failure
mode where the model jiggles arguments while making zero progress:
`glob data/*` → `glob data/**` → `glob data/**/*`, all empty, all the
same key.

Two strategies:

- **Streak detector.** `REPEAT_LIMIT = 5` consecutive identical keys
  trip. Reports `DoomCheck::Tripped { repeats }`.
- **Cycle detector.** A sliding window of the last 10 observations is
  scanned for tails of the form `[pattern; 2]` with `pattern_len ∈ [2,
  5]`. Constant patterns are rejected (the streak detector handles
  those). Reports `DoomCheck::Cycle { pattern_len }`.

On a trip:

1. Append `EntryKind::DoomLoop { tool, repeats }`.
2. Append a `UserIntent` `[repetition guard: …]` message naming either
   the streak (`N consecutive ... calls produced ...`) or the cycle
   (`detected a length-N cycle ...`).
3. `doom.reset()` so a fresh streak/cycle is required to trip again.
4. Loop continues.

No tool is exempt from the detector.

## Audit log

**Invariant: every dispatched tool produces exactly one primary
journal entry.** No exceptions, no fallbacks, no "entry-less" tools.

- Known tools each write their typed entry (`FileRead`, `Glob`,
  `Grep`, `PlanCreated` / `PlanUpdated` / `PlanFinished`,
  `BacklogAdded` / `BacklogDropped` / `BacklogRead`, `CellExec`, the
  `FileCreated` / `FileEdited` / `FileDeleted` / `FileMoved` family).
- The **unknown-tool catch-all** in `tools::dispatch` writes a generic
  `EntryKind::ToolCall { tool, args, result }` so even hallucinated
  tool names leave a trace.

`backlog(op="read")` used to be entry-less (the rationale was "the
backlog file is the durable record"); a model spinning on identical
reads after `plan(op="finish")` could burn iterations invisibly. It
now writes `EntryKind::BacklogRead { open, dropped }` — counts only,
no payload (the file is still the record).

The invariant is enforced at two layers:

1. **Construction.** Every typed dispatcher attaches an `entry_id` on
   the happy path. When a typed dispatcher short-circuits (bad input,
   filesystem error, permission denial, journal-append failure) it
   hands back an entry-less `ToolOutcome`; `tools::dispatch` then
   writes a generic `EntryKind::ToolCall { tool, args, result }` row
   and attaches its id. The same fallback covers the unknown-tool
   branch. Net effect: every code path through `dispatch` exits with
   `entry_id = Some(...)`.
2. **Assertion.** `run_agent_inner` calls
   `debug_assert!(outcome.entry_id.is_some())` after every dispatch.
   In debug/test builds a regression panics loudly; in release builds
   it is a no-op (the fallback guarantees the property structurally).

The previous version of this doc claimed the fallback only covered
the unknown-tool branch and that "tools were made non-entry-less
instead". That claim was wrong in practice — typed dispatchers have
short-circuit error returns that emit no typed row — and the debug
assertion would panic mid-turn whenever a `read` hit a missing path.
The fallback now covers all entry-less paths, typed or not.

## Comparison with ml-intern

ml-intern uses a hard cap (300, configurable) that exits silently on
hit, plus a doom-loop guard (threshold 3) that injects a `[SYSTEM:
REPETITION GUARD]` user message and continues. We chose lower iteration
limits (64 per window, 256 ceiling) with explicit soft-reset
journal+UI affordances, and a slightly higher doom threshold (5) to
give the model more rope before nudging. The cycle detector is
borrowed directly — same shape, different implementation.

## Open questions / future work

1. **Configurability.** All constants are hardcoded. Promote to CLI
   flag / config file only if real workloads demand it.
2. **Resume after exhaustion.** Today the user sends a new prompt; the
   journal carries forward. A "continue" button that re-invokes
   `run_agent` with a no-op prompt is a possible future affordance.
3. **Per-tool weights.** A `cell_run` that processes 1M rows arguably
   shouldn't cost the same iteration as a 1-byte `read`. v0 keeps the
   uniform cost; revisit if a real cost-asymmetry shows up.
