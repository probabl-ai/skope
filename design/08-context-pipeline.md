# Context pipeline

The agent builds its LLM prompt by running notebook entries through a **middleware chain**. Each middleware is a small pure function. v0 ships a few simple ones; later additions are just new entries in the chain.

## The shape

```
notebook entries
        │
        ▼
┌──────────────────────────────────┐
│ render: entries → XML            │  always-on, dumb
└──────────────────────────────────┘
        │
        ▼
┌──────────────────────────────────┐
│ middleware chain (ordered)        │
│ • inject_skill_summaries          │  v0
│ • truncate_large_outputs          │  v0
│ • drop_old_envelopes              │  v0
│ • mark_doom_loop                  │  v0
│ • (compact_summarize)             │  v1
│ • (global_budget)                 │  v1
└──────────────────────────────────┘
        │
        ▼
final XML context → LLM
```

Each middleware: `(entries, state) → entries`. No infrastructure, no lifecycle, no plugin registry. A middleware is a function in a list.

## v0 middleware

### `inject_skill_summaries`
Reads discovered skills, prepends `<available_skills>` block at the top of context. Cheap.

### `truncate_large_outputs`
For any envelope whose `stdout` or `return.preview` exceeds a threshold (~8KB), replace with a head preview plus `<output_path>handle</output_path>` reference. Full bytes still on disk under `.skope/values/`.

### `drop_old_envelopes`
Keep the last K (default 20) cell envelopes verbatim. Older ones collapse to:
```xml
<cell id="c12" language="python" status="ok" duration_ms="73"/>
```
The full envelope stays in `notebook.jsonl`; only the LLM view drops it.

### `mark_doom_loop`
In-memory ring buffer of the last N tool calls (`tool_name`, `args_json`). If 3 consecutive identical entries appear, append a `<doom_loop_warning>` block to the next context. The agent core also emits an approval request (`doom_loop` permission, default `ask`).

## Why a chain, not a flag

- Adding "global budget" later is one new middleware. Not a refactor.
- Adding semantic doom-loop detectors (sourcing-strategy monoculture, headline stagnation) is one new middleware each. Loop untouched.
- Each middleware is testable in isolation.
- Ordering is explicit and visible.

## v1 additions (planned, not architecture-changing)

- `compact_summarize` — when total context > threshold, LLM-summarize older entries into a single `<compacted>` block. Keep last K verbatim.
- `mark_sourcing_monoculture` — read `plan/PLAN.md`; if last 2 entries share the same sourcing strategy, append `<sourcing_warning>`.
- `mark_headline_stagnation` — read skore Project; if last N experiments show no metric movement, append `<stagnation_warning>`.
- `global_budget` — final pass that drops oldest entries until total token estimate fits.

Each addition is ~50–100 lines and ships independently.

## Doom-loop, extensible

The detector is a trait-shaped function:

```rust
fn check(entries: &[Entry], state: &mut DetectorState) -> Option<DoomLoopFinding>;
```

Findings carry:
- `kind` (string, used as permission name)
- `message` (string, shown to model and user)
- `trigger_entries` (ids of entries that fired it)

The loop's reaction is uniform: append a `doom_loop` entry to the notebook with the finding, and issue a permission request with `permission = "doom_loop"` or a more specific name. User can `allow` (continue), `deny` (stop), or `always` (silence this detector for the session).

v0 ships one detector. v1 adds more by registering more functions.

## What the renderer does

The renderer is the dumb part. It walks notebook entries and emits XML per entry type. It does not know about budgets, truncation, or doom loops — those are middleware concerns.

Tag rules:
- Lowercase snake_case.
- IDs and small metadata in attributes.
- Content in element body (CDATA-safe via XML escaping).
- No self-attribution by the renderer (the LLM never sees "rendered by skope").

## What's not in the pipeline

- **Snapshot management** — the agent core takes snapshots before file-author steps; not a context concern.
- **Approval state** — daemon owns. The context shows approval entries (decisions) but doesn't gate on them.
- **Kernel state** — opaque to the pipeline. The renderer only knows about envelopes that already arrived.

## Open questions

1. **Token budgets** — v0 has no global cap; we trust the middleware list to keep context bounded. (Lean: ship without strict cap, observe, add `global_budget` in v1 when needed.)
2. **Per-entry budget vs global** — v0 is per-entry via `drop_old_envelopes`. Global is `compact_summarize` in v1.
3. **Reordering middlewares** — should be a config knob? (Lean: no v0; hardcoded order. Reordering is a code change.)
