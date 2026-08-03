# Backlog

Status: superseded by the project `journal.md` design in
[41](41-typed-session-log.md).

Workspace-scoped parking lot for ideas that aren't worth committing to a
plan right now. The agent surfaces backlog items at natural moments —
notably right after `plan.finish` — but never auto-promotes them. The
user (or a future skill) decides whether to fold an idea into the next
plan.

## Artifact

One file per workspace:

```
<workspace>/backlog.md
```

Cross-session by design. A workspace accumulates ideas as plans come
and go. The file is plain markdown and lives at the workspace root so
it ships in git diffs alongside source.

## Format

```markdown
# Backlog

## Open

- B1: log-transform target
  - source: diagnostic from 02_baseline
  - added: 2026-05-25T13:00:00Z

- B3: grouped CV by passenger_id
  - source: methodology concern
  - added: 2026-05-26T09:00:00Z

## Dropped

- B2: try XGBoost
  - source: user suggestion
  - added: 2026-05-25T14:00:00Z
  - dropped: 2026-05-26T10:00:00Z
  - reason: superseded by HistGradientBoosting baseline
```

Two sections. The id `B<N>` is monotonic across the file (does *not*
reset across sessions) and stable: dropping an item moves it to the
`Dropped` section, it does not renumber siblings.

Each item is one bullet plus indented `- key: value` lines. The parser
is lenient (mirrors `plan.md`): unknown lines are kept verbatim,
missing required keys surface a warning, items never silently lose
data.

## Tool surface

Three ops, all auto-allowed at both L2 and L3:

```
backlog(op="add",   item, source?)
backlog(op="drop",  id, reason)
backlog(op="read",  open_only?: bool = true)
```

- `add` appends an item to `Open`. Returns the assigned `B<N>`.
- `drop` moves an existing item from `Open` to `Dropped`, stamping a
  `dropped:` timestamp and `reason:`. No-op if the id is already in
  `Dropped`. Errors if the id doesn't exist.
- `read` returns a structured envelope:
  ```json
  {"open": [{"id": "B1", "item": "...", "source": "...", "added": "..."}],
   "dropped": [{"id": "B2", "item": "...", "source": "...", "added": "...", "dropped": "...", "reason": "..."}]}
  ```
  Default filters to open items; `open_only=false` returns everything.

### Why no `promote_to_plan`

Promotion is implicit. The agent calls `backlog.read`, picks an item,
writes a fresh `plan(create, goal, steps[...])` that incorporates it,
and (optionally) `backlog.drop` once the matching plan step is
underway. There is no dedicated promote tool — that just multiplies
ceremony with no concrete benefit.

### Gate matrix

| op    | L2   | L3   |
| ----- | ---- | ---- |
| add   | auto | auto |
| drop  | auto | auto |
| read  | auto | auto |

Backlog is a working scratchpad; gating it adds friction with no
safety benefit. The plan tool stays the user's primary control surface
for direction-level decisions.

## When the agent uses backlog

Three triggers (taught via the system prompt; not auto-injected):

1. **After `plan.finish`** — the agent SHOULD call `backlog.read` and
   suggest candidates for the next direction in chat. Never auto-calls
   `plan.create`; that's a user decision.
2. **At session start** — if the user's first prompt is open-ended
   ("what should we try next?"), the agent reads the backlog before
   proposing a plan.
3. **Model judgment** — when the agent notices something worth parking
   (a diagnostic finding it can't act on now, a user remark that
   doesn't fit the current plan), it calls `backlog.add`.

The backlog is **not** injected into the prompt automatically. The
agent fetches it via `backlog.read` when it needs to.

## Concurrent edits and stale-read

Two daemons writing to the same workspace's `backlog.md` is rare but
real (parallel sessions on the same project). We mirror the plan
store: capture mtime on read, refuse to write if mtime advanced. The
caller re-reads and retries.

## Journal entries

Per session, the audit trail records every backlog op the agent
performed:

```
BacklogAdded   { id, item, source? }
BacklogDropped { id, reason }
```

`backlog.read` is a pure read; no journal entry, no audit cost.
Mirrors how `read` / `glob` / `grep` entries work today (they record
side effects, not lookups).

## What this is not

- **It is not a TODO list.** Backlog items are one-liners with no
  Question/Method/Risks contract. Once an item becomes worth doing,
  it becomes a *step* in a plan and inherits the plan's discipline.
- **It is not a project journal.** That role is reserved for
  workspace-level documentation (`README.md`, `notes/`, …). Backlog is
  a scratchpad the agent maintains, not a write-up.
- **It is not gated.** Direction-level decisions are gated through the
  plan tool. Backlog is free-form note-taking.

## Open questions (deferred)

1. **Tombstone retention.** Dropped items accumulate forever today.
   Worth pruning beyond some age threshold? (Lean: no for v0; storage
   is cheap and the strikethrough story matters for "why didn't we do
   X" provenance.)
2. **Backlog read budget.** A long-running project may have hundreds
   of items. Cap the response of `backlog.read` to the N most recent?
   (Lean: defer; the first time it bites we'll add it.)
3. **Cross-session BacklogAdded entries.** Today the entry lives in
   whichever session added it. If that session is gone, the audit
   trail is split. A workspace-level backlog.jsonl might be the right
   shape eventually.
