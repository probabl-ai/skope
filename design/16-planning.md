# Planning

Status: behavior retained. Plan persistence and edit-file authority are
superseded by [41](41-typed-session-log.md).

Every non-trivial agent run is anchored to a **plan**: a markdown document
the agent drafts up front, the user approves at L2 (auto-approved at L3),
and the agent then works against. The plan is the *direction-level
contract* between the user and the agent. Individual file/cell actions
remain gated by the existing per-tool gate matrix on top.

A plan is the *current commitment*. Free-floating ideas — things worth
remembering but not committed to — live in a separate, workspace-scoped
**backlog** (see `design/17-backlog.md`). The plan tool no longer
mentions backlog.

## Artifact

One file per active plan:

```
.skope/sessions/<session-id>/plan.md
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
**Refs:** <comma-separated ULIDs of journal entries that produced the result | "—">
**Commit:** <short SHA of the step's commit | "—">

### NN_slug — <status>
...
```

Step status enum:

```
planned → approved → in_progress → done
                                 ↘ abandoned
```

Invariant: **at most one step `in_progress` at any time.**

`refs` carries raw ULIDs (the IDs of the journal entries that performed
the step). UI dereferences to clickable links; the file stays
round-trippable.

There is **no Backlog or History section** in `plan.md`. Backlog has
moved out (see `design/17-backlog.md`); History is implicit in
`journal.jsonl`.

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

One tool, one schema, three ops:

```
plan(op="create",  goal, steps[])
plan(op="update",  step_id, status, result?, refs?, reason?)
plan(op="finish",  summary)
```

Renamed from the original five (`set` → `create`, `update_status` →
`update`, `archive` → `finish`; `add_backlog` / `promote_backlog` moved
out entirely). `finish` is the explicit "we're done" closer: it asks
the user to confirm the plan's results (at L2) and records the summary
to the journal.

### Gate matrix

| op       | L2            | L3   |
| -------- | ------------- | ---- |
| `create` | user approval | auto |
| `update` | auto          | auto |
| `finish` | user approval | auto |

`update` is bookkeeping; the user does not re-approve status flips.
Direction-level changes (`create`, `finish`) require a human at L2.

### Approval UI — Approve / Deny / Edit

Plan approvals do **not** use the generic once/session/always permission
card; `Allow session` / `Allow always` are meaningless for a per-plan
decision. Instead the daemon flags the pending approval as a plan
approval and ships the proposed `plan.md` markdown to clients, which
render a focused modal (web) / full-plan overlay (TUI) with three
choices:

- **Approve** — accept the plan as drafted (or as last edited).
- **Deny** — reject it.
- **Edit** — open an editor on the raw `plan.md` markdown. Web shows a
  `<textarea>`; the TUI launches `$EDITOR` (falling back to `vi`).
  **Edit is non-terminal**: saving writes the edited markdown to
  `plan.md` and re-broadcasts `PlanUpdated`, but the approval **stays
  pending**. The window refreshes to show the edited plan; the user then
  explicitly Approves or Denies. (Edit does *not* auto-approve.)

The drawer (web) / compact cards (TUI) keep tracking live plan progress;
the modal (web) / centered window (TUI) is the approval + edit surface.
The TUI window is drawn over the whole interface (centered, bordered);
plan approvals do **not** render as inline transcript cards — only a
one-line breadcrumb is left in the transcript for history. `/plan` opens
the same window read-only.

Wire shapes (see `design/03-transport.md`):

- `Event::PermissionPending` gains `plan: bool` and
  `plan_markdown: Option<String>` (set only for plan approvals).
- Terminal decision: `Op::ApprovePlan { request_id, action }` where
  `action` is `approve` | `deny`.
- Non-terminal edit: `Op::EditPlan { request_id, content }` rewrites
  `plan.md` and re-broadcasts without resolving the approval.

An edit goes through `PlanStore::save_markdown`, which writes the raw
markdown directly and re-parses it — bypassing the stale-read guard
because the *user* is the writer. The daemon keeps the in-flight
editable markdown per pending approval so reconnecting clients re-seed
the editor.

Per-action gates for write tools fire independently of plan approval —
the plan is the *direction*; the file gate is the *detail*.

## Lifecycle

```
no plan
   │
   │ trigger rule fires
   ▼
plan(create)  →  active
   │
   ├── all steps `done | abandoned`     → idle (plan still on disk)
   ├── plan(create) again               → previous archived, new active
   └── plan(finish, summary)            → finished; user confirms results
```

After `finish` or auto-idle, the next non-trivial prompt re-enters via
`plan(create)`. `finished` is a distinct UI state from `active` so the
user knows the agent has wrapped up. After `finish`, the agent SHOULD
consult `backlog.md` (via `backlog.read`) and surface candidates for
the next plan in chat — but never automatically calls `plan(create)`.

## Switching autonomy mid-plan

- **L3 → L2** with active plan: plan stays. Future `create` / `finish`
  will gate; status flips still auto. The plan's Status block records
  the autonomy change as a one-liner.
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

## Journal entries

Each plan op writes one entry. Source-of-truth for plan *state* is the
markdown; source-of-truth for the *history of changes* is the JSONL:

```
PlanCreated  { goal, step_count, version, replaced_previous }
PlanUpdated  { step_id, from, to, result?, refs?, reason? }
PlanFinished { summary }
```

(`PlanCreated` replaces `PlanSet`; `PlanUpdated` replaces
`PlanStatusUpdate`; `PlanFinished` replaces `PlanArchived`. Backlog
entries move to `design/17-backlog.md`.)

## What this is not

- **It is not a todo list.** Items have Question / Method / Risks fields
  for a reason. A finished plan is a readable record a month later.
- **It is not a project-level PLAN.md.** Per-session for v0. When skills
  arrive, project-level methodology can promote completed session plans
  into a workspace-level artifact. No back-compat between the two file
  shapes is required.
- **It is not a strict execution contract.** The agent can deviate
  mid-run (call `update` to `abandoned`, then `create` a new plan).
  Deviation is recorded, not blocked.
- **It is not a parking lot for ideas.** That's the backlog; see
  `design/17-backlog.md`.
- **Plan calls are not free.** Every `plan(op=…)` invocation costs one
  iteration on the agent's turn budget (see `design/22-turn-budget.md`)
  and is observed by the doom-loop detector. Older revisions exempted
  `plan` from both; the exemption hid bugs and was removed. Plan
  bookkeeping outcomes are usually distinct enough that the detector
  won't trip on legitimate replanning.

## Open questions (deferred)

1. Replan provenance — when `create` replaces an active plan, do we
   preserve the old plan's done/abandoned rows somewhere? (Lean: yes,
   in the journal stream via `PlanFinished` on the supersede edge.)
2. Pretty `Refs` rendering — file uses raw ULIDs; do we also surface a
   human-readable label inline? (Lean: UI-side dereference only; the
   file stays ULID-only.)
