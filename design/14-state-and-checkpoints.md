# Python state and checkpoints

Status: kernel-state behavior retained. Session persistence and recovery are
superseded by [41](41-typed-session-log.md).

The kernel namespace is ephemeral. Durable state lives on disk (skore Project, files, the journal). Checkpointing expensive in-memory values is a v1 feature.

## v0 posture

**No automatic in-memory state serialization.** Kernel start = fresh `__main__`. To restore state, re-execute cells from the journal, or load artifacts from disk.

Two reasons:

1. **The methodology already encourages disk-first state.** Trained models go to `skore_project/`. DataFrames go to `data/`. The agent's natural workflow pushes durable evidence to disk.
2. **Pickle/dill are full of footguns** — version mismatches, security, unpicklable objects, lambdas. Starting without them forces good habits.

## What restart looks like

User closes laptop. Opens skope tomorrow. Daemon starts. Kernel is fresh. UI shows the journal with all previous cells and their cached outputs (envelopes were stored in `journal.jsonl`).

The user (or agent) can:
- Re-run specific cells to restore needed state.
- Load specific artifacts via new cells (`df = pd.read_parquet(...)`, `model = joblib.load(...)`).
- Continue from where they left off in `plan/PLAN.md`.

Cells whose previous envelope is still in the journal show as "stale" — output visible, but the in-memory value isn't there anymore. UI marks them clearly.

## What we design for now (v1 plan)

**Opt-in checkpointing.** Two helpers in the `skope` Python module:

```python
import skope

skope.save("df", df)
# → writes to values/<handle> (parquet for DataFrames, pickle for unknown types)

df = skope.load("df")
# → loads back; raises if missing
```

Smart serialization per type:
- DataFrames → parquet
- numpy arrays → npz
- sklearn estimators → joblib
- skore reports → already persisted via Project; just a key reference
- fallback → pickle (with a warning)

User-driven. Not automatic. The agent can suggest "skope.save this so we don't recompute" as a plan step.

## What we don't build (v2+ or never)

- **Whole-namespace serialization (dill).** Too fragile; one unpicklable global blocks everything.
- **Full process snapshots (CRIU).** Linux-only, big snapshots, GPU state issues.
- **Auto-checkpoint on cell completion.** Costly, untargeted, error-prone.

## Why this matches the rest of the design

- **Stateless agent.** Re-bootstraps from disk every invocation. Aligns with no-in-memory-state for the kernel.
- **Journal as recipe.** Cells in JSONL describe how to rebuild state. The journal is the source.
- **Skore as evidential memory.** Already persistent; checkpoints don't need to duplicate this.
- **Workspace as substrate.** Files in `data/`, `src/`, `experiments/` are the durable cross-session state.

## Restart UX

UI shows a clear banner on kernel restart:

```
Kernel restarted. In-memory state from previous session is gone.
Re-run cells you need, or use skope.load(...) to restore checkpoints.
[Re-run all cells]  [Continue]
```

No magic auto-resume. Explicit > implicit.

## Determinism by default

The sandbox sets `random_seed=0` and pins related env vars. This makes re-execution closer to deterministic, but not perfectly — network calls, time, and library-internal state still drift.

Document the constraint: "skope re-executes cells assuming they're roughly deterministic. Network calls, time-dependent code, and global mutable state may not reproduce."

## Open questions

1. **Cell envelope retention** — store full envelopes in JSONL (so reload shows past outputs) vs. reference-only (require re-execute to see anything). (Lean: store full envelopes with head previews; handles point to disk for big payloads.)
2. **Time-freezing as default.** Pin `datetime.now()` via freezegun? Surprising; defer to opt-in.
3. **GPU state.** Out of scope v0 (tabular focus). Will need thought when DL workloads land.
