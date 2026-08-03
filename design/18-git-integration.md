# Git integration

Status: git behavior retained. Session event names and persistence are
superseded by [41](41-typed-session-log.md).

Skope treats the workspace's git history as the durable record of
*completed plan steps*. Every step that reaches `Done` becomes a
commit; anything the user (or earlier ad-hoc work) left uncommitted
is captured by a sync commit at the start of the next step. The agent
does **not** commit per file edit — that would produce noisy history
and bury the plan-level narrative.

## Repository bootstrap

On daemon startup, after the venv is resolved:

1. If `.git/` exists, use it.
2. Else `git init` in the workspace root. Daemon also writes a minimal
   `.gitignore` covering `.skope/`, `.venv/`, `.pixi/`, `__pycache__/`,
   and `*.pyc` if no `.gitignore` is present.
3. If the repo has no commits and no `user.name` / `user.email` is
   configured (globally or locally), skope sets a workspace-local
   placeholder (`skope agent <noreply@skope>`). The user can override
   later.

This is unconditional. Skope owns the relationship between plan steps
and git history; there is no opt-out in v0.

## When commits happen

Two triggers, both fired from `src/plans/` state transitions:

### Sync commit (pre-step)

Fired on `Planned | Approved → InProgress`. If `git status --porcelain`
is non-empty:

- Stage all (`git add -A`).
- Commit with message `chore: sync before <step-id>`.
- Record the SHA on `PlanStep.sync_commit_sha`.

If the tree is clean, no commit and no field set.

### Step commit (post-step)

Fired on `InProgress → Done`. Always:

- Stage all (`git add -A`).
- Run pre-commit hooks if `.pre-commit-config.yaml` is present (see
  below).
- Commit with a Conventional Commits message derived from the step.
- Record the SHA on `PlanStep.commit_sha`.

If the staged diff is empty (the step produced no file changes), no
commit is made and `commit_sha` stays `None`. The step still goes to
`Done`; some steps are exploratory (cell-only) by design.

### Abandoned and other transitions

`InProgress → Abandoned` does **not** commit. Whatever the agent wrote
remains in the working tree, and the next step's sync commit will
absorb it. The plan's `reason` field documents why the step was
abandoned.

### Outside a plan

When no step is `InProgress`, file-edit tools do not commit. The agent
can call the manual `commit` tool explicitly; otherwise changes wait
for the next plan step's sync commit.

## Commit message format (Conventional Commits)

A short rule is added to the system prompt. Format:

```
<type>(<scope>): <imperative summary>

<optional body referencing the plan step id and rationale>
```

Types skope uses:

| Type | When |
|---|---|
| `chore` | Sync commits, dependency lockfile updates without code change |
| `feat` | Step adds new behavior (new file, new feature) |
| `fix` | Step fixes a bug |
| `refactor` | Step restructures code without behavior change |
| `docs` | Step writes documentation |
| `test` | Step only changes tests |
| `data` | Step writes to `data/` |
| `exp` | Step writes to `experiments/` |

The scope is the step id (`01_eda`, `02_baseline`, …) when the commit
is plan-driven, or `manual` for the escape-hatch `commit` tool.

The agent picks the type from the step's `question`. The body is the
step's `result` (which was just filled in on `Done`).

## Pre-commit hooks

If `.pre-commit-config.yaml` exists in the workspace root, skope runs
`pre-commit run --hook-stage commit --files <staged-files>` before
issuing the commit.

- **Hooks pass cleanly** → proceed with commit.
- **Hooks pass after modifying files** (formatters etc.) → restage
  modified files (`git add -A`) and retry the commit once. If the
  retry hits the same case, log a warning and abandon (we don't want
  an infinite loop).
- **Hooks fail** → abandon the step transition. The step stays
  `InProgress`, and the hook stderr is surfaced to the agent both via
  the tool result (next-turn context) and via a `git_commit_failed`
  journal entry. The agent reads the journal on every turn, so no
  extra field on `PlanStep` is needed.

If `pre-commit` itself is not installed in the workspace's venv, hooks
are skipped silently — the workspace doesn't actually use them.

## Journal entries

New `EntryKind` variants written to `journal.jsonl`:

```jsonc
{
  "type": "git_commit",
  "sha": "abc1234",
  "kind": "step" | "sync" | "manual",
  "step_id": "01_eda",  // null for manual
  "message": "feat(01_eda): ...",
  "files": ["src/features.py", "notebooks/01.ipynb"]
}
```

These are linked from the plan's step entry the same way snapshot
step_ids are: the SHA is just a string, no special handling beyond
rendering.

## No manual commit tool

Commits are exclusively plan-step driven. There is no `commit` tool the
agent can call directly. If the agent wants a checkpoint, it advances
the plan (closes the current step, opens a new one) — the step
transition produces the commit.

## Future: snapshot → git revert bridge

Right now revert is snapshot-based (per-file). When the user wants to
revert an entire plan step, the natural operation is
`git revert <PlanStep.commit_sha>`. v1 will expose this in the UI; v0
keeps it manual.

## Library choice

We use the `git2` crate (libgit2 bindings). It avoids spawning a `git`
subprocess for every operation, integrates cleanly with `anyhow`, and
gives structured access to status / staging / commit metadata.

Pre-commit hooks remain shelled out — `pre-commit` is a Python tool we
don't want to embed.

## Open questions

1. **Conventional Commits type for steps that touch multiple
   categories** (e.g. new feature + new tests). Lean: pick from the
   step's primary intent (the `question`), not from the diff.
2. **Empty repo with no `main` / `master` branch.** `git init` defaults
   vary by git version. Skope explicitly creates `main` on first
   bootstrap if no branch exists.
3. **Co-author trailers** for agent commits. Defer; not interesting in
   v0.
