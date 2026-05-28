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

**L2 — default.** Cells run automatically; file reads, creates, edits, and moves are auto-allowed inside the writable allow-list; deletes always prompt; out-of-allow-list writes are hard-denied. The user is asked only on dangerous actions. Every change is shown as a card in the activity log; revert via snapshots if something looks wrong. This is the everyday driving level — autonomous but observable.

**L3 — yolo.** Anything goes within the path allow-list, including deletes. Out-of-allow-list writes still hard-denied. Doom-loop detector only logs, doesn't pause. For experienced users on throwaway projects.

## Always-gated, even at L3

Two commitments are never auto-approved:

1. **Writes outside the path allow-list.** Anything outside the writable list is `deny` at both L2 and L3. The user can grow the list via "allow always" rules persisted to `state/permissions.json`.
2. **Tool calls with `require_approval: true`.** The model can mark any write call as needing approval; the gate honors it at every level.

## How the level surfaces in the protocol

Client sends:
```jsonc
{"op": "set_autonomy", "level": "L2"}
```

Daemon updates session state, appends an `autonomy_changed` notebook entry, and broadcasts it.

Any client can change the level. Last write wins.

## Revert is first-class

At L2 and L3 the user can't catch every change in real time. The daemon snapshots files before every mode-B step (under `snapshots/`). The UI exposes a per-step "revert" button in a future iteration. Snapshots include:

- Workspace files touched by the step
- The notebook entry that initiated the step

## Path allow-list

Default writable paths (used at both levels):

```
src/**
experiments/**
tests/**
data/README.md
pyproject.toml      # for `uv add` only, via package manager
.gitignore
```

Outside this list, even L3 hard-denies. `experiments/` is the agent's
scratch home; the old `notebooks/<session-id>/**` allow-list entry was
removed when skope state moved under `.skope/` (the agent has no
business writing inside its own state dir). Configurable via
`.skope/daemon/config.toml` in a follow-up; v0 is hardcoded.

## Fine-grained overrides

Levels are the coarse knob. The permission tuple model (see `06-permissions.md`) is the fine knob — users can override individual permissions between level transitions via "allow always" rules.

## Open questions

1. **Per-session vs per-workspace default level.** (Lean: per-workspace setting in `state/config.toml`, override per-session via WS.)
2. **Auto-promotion**: should the agent suggest moving from L2 to L3 once N runs pass cleanly? (Lean: no auto-promotion v0; explicit user action.)
