# Autonomy levels

The agent runs at one of three levels. Levels change *what gets gated*, never the loop itself. Configurable per session, runtime-toggleable from any client.

## The three levels

| Level | Cell exec | File author/edit | Commit | Network | Doom-loop |
|---|---|---|---|---|---|
| **L1 review** | ask each | ask each (diff) | ask each | ask per host | ask at 3× |
| **L2 default** | plan-approve, auto-run | auto with diff in log | auto on plan-end | plan-time approve | ask at 3× |
| **L3 yolo** | auto | auto with diff in log | auto | session-trust | log only |

Default: **L2**. Drop to L1 when starting in an unfamiliar project; move to L3 once you trust your setup.

## What each level means

**L1 — review.** Every action is a click. For first-time users, unfamiliar prompts, or sensitive workspaces. Slow but everything is seen before it happens.

**L2 — default.** Coarse-grained approval. User approves the plan; cells run automatically; the agent writes files and commits without per-action prompts, but every change is shown as a diff in the activity log. Revert via snapshots if something looks wrong. This is the everyday driving level — autonomous but observable.

**L3 — yolo.** Anything goes within the path allow-list. Network is session-trusted after first touch. Doom-loop detector only logs, doesn't pause. For experienced users on throwaway projects.

## Always-gated, even at L3

Three commitments are never auto-approved:

1. **First network access to an unapproved host.** Network is request-blocked until a host is added to the session's allow-list. The agent can include hosts in its plan for plan-time approval.
2. **Writes outside the path allow-list.** Anything outside `src/`, `experiments/`, `plan/`, `data/README.md`, `pyproject.toml`, `tests/` is always `ask`. Configurable, but default-deny.
3. **Appending a history row to `plan/PLAN.md`** that marks an experiment as `complete`. This is the methodology commitment from the skills loop — cheap to review, expensive to undo.

## How the level surfaces in the protocol

Client sends:
```jsonc
{"op": "autonomy", "level": "L2"}
```

Daemon updates session state and broadcasts:
```jsonc
{"event": "autonomy_changed", "level": "L2"}
```

Any client can change the level. Last write wins.

## Revert is first-class

At L2 and L3 the user can't catch every change in real time. The daemon snapshots files before every mode-B step (under `.skope/snapshots/`). The UI exposes a per-step "revert" button. Snapshots include:

- Workspace files touched by the step
- The notebook entry that initiated the step
- A pointer to the previous snapshot (chain)

Reverting rolls back files and appends a `revert` entry to the notebook. It does not modify history.

## Path allow-list

Default writeable paths (used at all levels, including L3):

```
src/**
experiments/**
plan/**
tests/**
data/README.md
pyproject.toml      # for `uv add` only, via package manager
.gitignore
```

Outside this list, even L3 requires approval. Configurable via `.skope/config.toml`.

## Fine-grained overrides

Levels are the coarse knob. The permission tuple model (see `06-permissions.md`) is the fine knob — users can override individual permissions between level transitions (e.g. "L2 but always ask before commit").

## Open questions

1. **Per-session vs per-workspace default level.** (Lean: per-workspace setting in `.skope/config.toml`, override per-session via WS.)
2. **Auto-promotion**: should the agent suggest moving from L1 to L2 once N runs pass cleanly? (Lean: no auto-promotion v0; explicit user action.)
3. **L2 commit message**: who writes it — agent (auto-summarize) or user prompt? (Lean: agent auto-summarizes from the plan; user can edit before commit.)
