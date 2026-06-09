---
name: ml-evaluation
description: >
  Evaluate scikit-learn / skrub models with skore: pick the right CV
  splitter, call `evaluate()` instead of manual metric loops, run
  `report.diagnose()`, tune the threshold, check calibration. Also
  owns the read-only `audit/` pattern (markdown digest of a report)
  and the audit-digest → backlog-candidates sourcing flow.
  TRIGGER when: code uses accuracy/f1/precision/recall/roc_auc/
  confusion_matrix/classification_report/cross_val_score/
  cross_validate/GridSearchCV/RandomizedSearchCV; user asks to
  evaluate, compare, or diagnose models, or asks about calibration /
  thresholds / business metrics; declaring a splitter (KFold,
  GroupKFold, TimeSeriesSplit, …); writing `src/<pkg>/evaluate.py`;
  writing/running `audit/NN_*.py`; reading an audit digest.
  SKIP for pipeline-shape decisions / estimator / encoder pick
  (→ ml-pipeline); production inference; workspace layout / iteration
  discipline (→ ml-workspace).
license: Apache-2.0
metadata:
  source: skills-poc + skills-poc2
  version: "0.1"
---

# ml-evaluation

`skore.evaluate(...)` is the single entry point. The `splitter`
parameter controls which report type you get back. Always call
`report.diagnose()` after `evaluate()` — it catches SKD001
(overfit) and SKD002 (underfit) automatically.

## Stop conditions

- **No manual metric loops.** If you find yourself calling
  `accuracy_score`, `f1_score`, `cross_val_score`, `cross_validate`,
  or `classification_report` — stop. Use `evaluate()`. It gives all
  metrics + diagnostics + caching in one call.
- **No `accuracy` on imbalanced data.** Misleading by default. Use
  precision/recall/F1 or a business-aligned `make_scorer`.
- **`evaluate(learner, data=...)` for a SkrubLearner; not
  `evaluate(learner, X, y, ...)`.** SkrubLearner takes an env-dict;
  the (X, y) signature raises.
- **`predict_proba` without calibration check.** Always probe
  calibration first with `report.metrics.brier_score()` or
  `CalibrationDisplay` before relying on probabilities for decisions.
- **`project.get(...)` is by id, not key.** A `KeyError` means the
  lookup shape is wrong, not that the report is missing (see
  `audit-pattern.md`).
- **Don't guess library symbols.** Introspect (`help`,
  `inspect.signature` via `cell_run`) any skore symbol you haven't
  confirmed this turn.

## Canonical code

```python
from skore import evaluate

# Single train/test split → EstimatorReport
report = evaluate(pipe, X, y, splitter=0.2, pos_label=1)

# Cross-validation → CrossValidationReport
report = evaluate(pipe, X, y, splitter=5, pos_label=1)

# Multiple models → ComparisonReport
report = evaluate([pipe_a, pipe_b], X, y, splitter=0.2, pos_label=1)

# Always run diagnostics next:
report.diagnose()

# Headline metrics as a DataFrame:
report.metrics.summarize().frame()
```

For a SkrubLearner from `ml-pipeline`:

```python
report = evaluate(learner, data={"data_dir": "data/"}, splitter=splitter)
```

The `splitter` is whatever cross-validator the data shape demands;
see `cross-validation.md` for the choice and `metadata-routing.md`
for how `split_kwargs` at the X marker reaches it.

## Decision table — load the reference you need

| You're about to… | → read |
|---|---|
| Pick which `evaluate()` form to call | `reports.md`, `evaluate-api.md` |
| Pick a CV splitter | `cross-validation.md`, `custom-splitter.md` |
| Wire `split_kwargs` from `mark_as_X` to the splitter | `metadata-routing.md` |
| Read the EstimatorReport / CrossValidationReport / ComparisonReport | `estimator-report.md`, `cross-validation-report.md`, `comparison-report.md` |
| Pick a classification metric or summarize per-class | `classification-metrics.md`, `classification-report.md` |
| Bridge metric ↔ scorer (`make_scorer` for GridSearchCV) | `metrics-vs-scorers.md` |
| Check calibration before using `predict_proba` | `probability-calibration.md` |
| Tune the decision threshold | `threshold-tuning.md`, `variable-thresholds.md` |
| Run `diagnose()` and interpret SKD001 / SKD002 | `diagnostics.md` |
| Persist experiments with `skore.Project` | `project-storage.md` |
| Write the per-experiment audit file | `audit-pattern.md` (+ `templates/audit.py`, `templates/run_audit.py`) |
| Mine an audit digest into backlog candidates | `iterate-from-audit.md` |

## References

- **`evaluate()` API & reports:** `evaluate-api.md`, `reports.md`,
  `estimator-report.md`, `cross-validation-report.md`,
  `comparison-report.md`.
- **CV strategy:** `cross-validation.md`, `custom-splitter.md`,
  `metadata-routing.md`.
- **Metrics:** `classification-metrics.md`,
  `classification-report.md`, `metrics-vs-scorers.md`.
- **Calibration & thresholds:** `probability-calibration.md`,
  `threshold-tuning.md`, `variable-thresholds.md`.
- **Diagnose & persist:** `diagnostics.md`, `project-storage.md`.
- **Audit & sourcing:** `audit-pattern.md`, `iterate-from-audit.md`.

## Templates

- `templates/audit.py` — drop into `audit/NN_<short_name>.py`;
  substitute `<pkg>` and the literal Project init block copied from
  `experiments/<stem>.py`.
- `templates/run_audit.py` — the in-process IPython runner;
  invoke via `script_run`.

## Companion skills

- `ml-pipeline` — pipeline shape, X-marker placement, smoke test,
  estimator/encoder choices.
- `ml-workspace` — workspace layout, file-creation discipline,
  iteration loop (`journal/`, design notes, backlog).
