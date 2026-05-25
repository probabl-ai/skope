# Planning

Every non-trivial agent run is anchored to a **plan**: a markdown document
the agent drafts up front, the user approves at L2 (auto-approved at L3),
and the agent then works against. The plan is the *direction-level
contract* between the user and the agent. Individual file/cell actions
remain gated by the existing per-tool gate matrix on top.

## Artifact

One file per active plan:

```
notebooks/<session-id>/plan.md
```

It is **markdown, human-readable, source of truth**. The agent reads it
back on every turn (via a context middleware that injects it as
`<current_plan>...</current_plan>` into the prompt). The parser is
lenient: it accepts what it can and surfaces a `<plan_warnings>` block
when fields are missing.

On daemon restart, plan state is recovered by parsing `plan.md` — JSONL
records every plan op for audit but is not consulted for state.

## Format (one shape, always)

```markdown
# Plan

## Status
- Goal: <one sentence>
- Created: <RFC3339 ts>  Approved: <ts | "auto (L3)" | "pending">
- Active step: <NN_slug | "none">
- Progress: <N> done · <N> in_progress · <N> planned · <N> abandoned

## Steps

### NN_slug — <status>
**Question:** <one sentence: what are we trying to learn?>
**Method:** <prose: how we plan to do it; files / tools / cells implied>
**Risks:** <what would invalidate the result>
**Result:** <filled on `done` | "—">
**Refs:** <comma-separated ULIDs of notebook entries that produced the result | "—">

### NN_slug — <status>
...

## Backlog
- <item one-liner> — <source>

## History
<empty unless something was abandoned with a long reason — abandoned
steps usually stay in Steps with status flipped>
```

Step status enum:

```
planned → approved → in_progress → done
                                 ↘ abandoned
```

Invariant: **at most one step `in_progress` at any time.**

`refs` carries raw ULIDs (the IDs of the notebook entries that performed
the step). UI dereferences to clickable links; the file stays
round-trippable.

## When the plan is required (the trigger rule)

Calling a tool when no plan exists is an error if and only if the
intended task meets any of:

- More than one `cell_run` will be needed, OR
- Any write tool (`file_create` / `file_edit` / `file_delete` / `file_move`)
  will be used, OR
- An ML experiment loop is involved.

The system prompt teaches this rule. Enforcement is at dispatch time:
the first call to a gated tool without a plan returns
`ToolError::PlanRequired`. Single read-only operations (one `cell_run`,
`read`, `glob`, `grep`) are always allowed without a plan.

## Tool surface

One tool, one schema, five ops:

```
plan(op="set",             goal, steps[])
plan(op="update_status",   step_id, status, result?, refs?, reason?)
plan(op="add_backlog",     item, source?)
plan(op="promote_backlog", item_text)
plan(op="archive",         reason)
```

### Gate matrix

| op                 | L2                   | L3        |
| ------------------ | -------------------- | --------- |
| `set`              | user approval        | auto      |
| `update_status`    | auto                 | auto      |
| `add_backlog`      | auto                 | auto      |
| `promote_backlog`  | user approval        | auto      |
| `archive`          | user approval        | auto      |

Status flips and backlog additions are bookkeeping; the user does not
re-approve them. Direction-level changes (set, promote, archive) need a
human at L2.

Per-action gates for write tools fire independently of plan approval —
the plan is the *direction*; the file gate is the *detail*.

## Lifecycle

```
no plan
   │
   │ trigger rule fires
   ▼
plan(set)  →  active
   │
   ├── all steps `done | abandoned`  → complete (idle)
   ├── plan(set) again                → previous archived, new active
   └── plan(archive)                  → archived, no active
```

After complete/archive, the next non-trivial prompt re-enters via
`plan(set)`. `complete` is a distinct UI state from `active` so the user
knows the agent is idle-by-completion vs idle-by-stop.

## Switching autonomy mid-plan

- **L3 → L2** with active plan: plan stays. Future `set` /
  `promote_backlog` / `archive` will gate; status flips still auto. The
  plan's Status block records the autonomy change as a one-liner.
- **L2 → L3** with pending plan approval: the pending approval
  auto-resolves to approved on the level change.
- Switching mid-step (status `in_progress`) never interrupts work. The
  current step finishes; new autonomy applies to the next gated op.

## Concurrent edits and stale-read

`plan.md` is a real file on disk; the user can open it in an editor.
We mirror the `file_edit` model:

- On every plan tool dispatch we capture the file's mtime.
- Before writing, we re-stat: if mtime advanced since the last write
  the daemon performed, return `ToolError::PlanStale`.
- The next turn injects the freshly-read plan into the prompt; the
  agent reads what changed and retries.

This means hand-edits are real collaboration: agent writes, user edits,
agent reads the user's edits on the next turn.

## Lenient parser, surfaced warnings

The parser accepts ragged markdown:

- Missing field → empty string, warning emitted.
- Unknown status → coerced to `planned`, warning emitted.
- Extra sections preserved verbatim in a tail buffer (not rendered to the
  agent, written back on the next save).

Warnings flow back to the agent via the same context middleware as the
plan body:

```xml
<current_plan>
...
</current_plan>
<plan_warnings>
- step 02: missing **Method:** field
- step 03: unknown status "wip" coerced to "planned"
</plan_warnings>
```

The web UI surfaces the same warnings on the plan tab.

## Notebook entries

Each plan op writes one entry. Source-of-truth for plan *state* is the
markdown; source-of-truth for the *history of changes* is the JSONL:

```
PlanSet            { goal, step_count, version }
PlanStatusUpdate   { step_id, from, to, result?, refs?, reason? }
PlanBacklogAdded   { item, source? }
PlanBacklogPromoted{ step_id, item }
PlanArchived       { reason: "completed" | "replaced" | "user_requested" }
```

## What this is not

- **It is not a todo list.** Items have Question / Method / Risks fields
  for a reason. A finished plan is a readable record a month later.
- **It is not a project-level PLAN.md.** Per-session for v0. When skills
  arrive, project-level methodology can promote completed session plans
  into a workspace-level artifact. No back-compat between the two file
  shapes is required.
- **It is not a strict execution contract.** The agent can deviate
  mid-run (call `update_status` to `abandoned`, then `set` a new plan).
  Deviation is recorded, not blocked.

## Open questions (deferred)

1. Replan provenance — when `set` replaces an active plan, do we preserve
   the old plan's done/abandoned rows in `History`? (Lean: yes, name +
   ULID + final result, in the new plan's `History`.)
2. Pretty `Refs` rendering — file uses raw ULIDs; do we also surface a
   human-readable label inline? (Lean: UI-side dereference only; the
   file stays ULID-only.)
3. Cross-session backlog promotion — when v1's skill layer arrives, a
   completed session backlog can become the seed for a workspace-level
   PLAN.md.
