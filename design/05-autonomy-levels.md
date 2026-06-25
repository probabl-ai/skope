# Autonomy levels

The agent runs at one of two levels. Levels change *what gets gated*, never the loop itself. Configurable per session, runtime-toggleable from any client.

## The two levels

| Level | Cell exec | File reads | File writes (`create`/`edit`/`move`) | File delete | Path outside allow-list |
|---|---|---|---|---|---|
| **L2 default** | auto | auto | auto | **ask** | **deny** (hard) |
| **L3 yolo**    | auto | auto | auto | auto | **deny** (hard) |

Default: **L2**. Move to **L3** once you trust your setup.

The model can also force a prompt at L2 by setting `require_approval: true` on any write tool call. At L3 this flag is still honored (defensive design: if the model asks, the user is asked).

## What each level means

**L2 — default.** Cells run automatically; file reads, creates, edits, and moves are auto-allowed inside the writable scope; deletes always prompt; writes outside the scope are hard-denied. The user is asked only on dangerous actions. Every change is shown as a card in the activity log; revert via snapshots if something looks wrong. This is the everyday driving level — autonomous but observable.

**L3 — yolo.** Anything goes within the writable scope, including deletes. Writes outside the scope still hard-denied. Doom-loop detector only logs, doesn't pause. For experienced users on throwaway projects.

## Always-gated, even at L3

Two commitments are never auto-approved:

1. **Writes outside the writable scope.** Anything outside the workspace (or, when a `writable` list is configured, outside it) is `deny` at both L2 and L3. The user can grow the reach via "allow always" rules persisted to `daemon/permissions.json`.
2. **Tool calls with `require_approval: true`.** The model can mark any write call as needing approval; the gate honors it at every level.

## How the level surfaces in the protocol

Client sends:
```jsonc
{"op": "set_autonomy", "level": "L2"}
```

Daemon updates session state, appends an `autonomy_changed` journal entry, and broadcasts it.

Any client can change the level. Last write wins.

## Revert is first-class

At L2 and L3 the user can't catch every change in real time. The daemon snapshots files before every mode-B step (under `snapshots/`). The UI exposes a per-step "revert" button in a future iteration. Snapshots include:

- Workspace files touched by the step
- The journal entry that initiated the step

## Writable scope

By default the **whole workspace is writable** at both levels, except the
block-list dirs shared with reads (`.skope/`, `.git/`, `.venv/`,
`target/`, `node_modules/`, `dist/`, `build/`, …) — so the agent can't
clobber skope's own state, VCS, or build output. Paths outside the
workspace root are always refused (canonicalization catches `..`
escapes). This matches the mental model of pointing skope at a project
and letting it work.

To clamp writes to specific subtrees, set `writable` in
`~/.skope/config.json` to a list of literal files or `dir/` prefixes:

```json
{ "writable": ["src/", "notebooks/", "pyproject.toml"] }
```

With a list set, a write must match an entry *and* clear the block-list;
anything else is a hard `deny` at both L2 and L3 (no prompt, no
override). `experiments/` is a conventional scratch home but no longer
special-cased.

## Fine-grained overrides

Levels are the coarse knob. The permission tuple model (see `06-permissions.md`) is the fine knob — users can override individual permissions between level transitions via "allow always" rules.

## Open questions

1. **Per-session vs per-workspace default level.** (Lean: per-workspace setting in `daemon/config.toml`, override per-session via WS.)
2. **Auto-promotion**: should the agent suggest moving from L2 to L3 once N runs pass cleanly? (Lean: no auto-promotion v0; explicit user action.)
