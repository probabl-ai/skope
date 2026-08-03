# Skore integration

Status: integration behavior retained. Session persistence is superseded by
[41](41-typed-session-log.md).

Skore is the substrate for evaluation. The skore Project is the agent's persistent evidential memory.

## What lives where

- **`journal.jsonl`** — narrative: what the user asked, what the agent did, what cells printed.
- **`plan/PLAN.md`** — methodology: experiments, sourcing strategies, history.
- **`skore_project/`** — evidence: every fit produces an `EstimatorReport` or `CrossValidationReport` persisted with a stable key.

The agent reads all three to bootstrap context. Skore is the answer to "what have I actually measured".

## Auto-capture in the kernel

The embedded `skope` Python module wraps skore so common patterns are zero-ceremony:

```python
import skope
report = skope.evaluate(pipeline, X, y, **split_kwargs)
# Equivalent to skore.evaluate(...) + auto-save to skope's skore Project
# with key derived from the calling experiment file
```

When an experiment file (`experiments/NN_short_name.py`) calls `skope.evaluate`, the report is keyed by the file stem. Re-runs overwrite the key (with a versioning history kept by skore).

If the user calls plain `skore.evaluate`, that's fine too — the wrapper just adds defaults.

## Tools the agent uses

The agent has skore tools (built into the in-kernel `skope.skore` module, no MCP):

```python
skope.skore.list()              # list all experiment keys + headline metric
skope.skore.summary(key)        # ~50 token summary of one report
skope.skore.diagnosis(key)      # structured findings from report.diagnosis()
skope.skore.compare(keys)       # ComparisonReport between keys
skope.skore.artifact(key, kind) # path to a rendered artifact (e.g. calibration plot)
```

These return small text blocks suited for the LLM context. The agent calls them via `cell.exec` (because CodeAct, no MCP):

```xml
<cell language="python">
  <code>print(skope.skore.diagnosis("01_baseline"))</code>
  <stdout>calibration: poor (ECE=0.12)
per_slice_drop: minority_class -0.15 AUC
...</stdout>
</cell>
```

## In the result envelope

When a cell calls `skope.evaluate(...)` (or `skore.evaluate(...)`), the resulting envelope's `return` includes a `skore_report` field:

```jsonc
"return": {
  "type": "skore.EstimatorReport",
  "key": "01_baseline",
  "headline": {"metric": "roc_auc", "value": 0.83, "cv_std": 0.012},
  "diagnosis_summary": "calibration poor; minority class drop"
}
```

The full report stays in `skore_project/`; the envelope carries a pointer.

## Mining for the loop

`iterate-from-diagnostic` calls `skope.skore.diagnosis(last_key)` first thing — no copy-paste, no LLM-mediated translation. The diagnosis is structured; the skill reads fields directly.

This is what makes diagnostic-sourced iteration nearly mechanical: the LLM's job shrinks to "translate this structured finding into a draft plan", not "decide what to do".

## Skore Hub (deferred)

v0: skore Project is a local directory. "Hub" sync to a remote service is opt-in v1+ via a CLI command:

```
skope skore sync [--remote skore-hub://...]
```

Until then, the Project is just files. Git-friendly.

## What we don't track here

- Live training metrics (loss curves over steps). Skore is post-fit. For deep learning, users can wire trackio/MLflow separately — out of scope for v0 tabular focus.
- Long-running training. Skore's model is "fit completes, report saved". Sweeps and overnight runs need different machinery.

## Open questions

1. **Stable key conventions.** Use the experiment filename stem as the key. What if the user runs the same file twice with different code? (Lean: overwrite; skore keeps version history. Caller-controlled via explicit `key=` arg.)
2. **DataAuditReport** as a new skore report type. Earlier discussion proposed this; needs skore-side work to land. (Defer to skore team; until then `data/README.md` holds the audit.)
3. **Diagnosis structured format.** Need to confirm what `report.diagnosis()` returns today and what it should return. Treat as a forcing function on skore's roadmap.
