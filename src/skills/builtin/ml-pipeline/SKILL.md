---
name: ml-pipeline
description: >
  Declare a scikit-learn / skrub ML pipeline correctly: pick the right
  estimator (Ridge over LinearRegression, HistGradientBoosting over
  GradientBoosting), the right encoder (MinHash/Gap over OneHot), place
  the X marker, avoid leakage, write the smoke test.
  TRIGGER when: editing `src/<pkg>/{pipeline,features,data}.py`; using
  Pipeline, ColumnTransformer, OneHot/Ordinal/LabelEncoder,
  LinearRegression, GradientBoostingClassifier/Regressor; adding or
  reordering steps; user asks which model/encoder to use, to build a
  baseline, to declare a pipeline; writing a smoke test.
  SKIP for fitting (no declarative change); `evaluate()` / CV /
  splitter / metric pick (→ ml-evaluation); workspace layout
  (→ ml-workspace); EDA; pure inference.
license: Apache-2.0
metadata:
  source: skills-poc + skills-poc2
  version: "0.1"
---

# ml-pipeline

Declare the pipeline as a **skrub DataOps graph** (not a bare
`sklearn.Pipeline`) rooted at one or more `skrub.var(...)` calls. Stops
at the declared object — no fit, split, tuning, persistence, or
evaluation here. `ml-evaluation` owns those.

## Stop conditions

Each rule → symptom → recovery. Scan top to bottom; any match means STOP.

- **S1. Don't guess library symbols.** Skrub / sklearn / skore names
  must come from introspection this turn (`dir(obj)`, `help(fn)`,
  `inspect.signature(fn)` via `cell_run`). Method names drift between
  releases (`tabular_learner` → `tabular_pipeline` in 0.7+;
  `mark_as_y` positional dropped in 0.9+). Recognition is not a
  lookup.
- **S2. `skrub.X(df)` / `skrub.y(s)` are not acceptable roots.** Root
  on `skrub.var("data_dir", value=preview)` → `.skb.apply_func(load_fn)`
  → `.skb.mark_as_X()` instead. The shortcuts bake the marker at the
  source (defeating Layer 1) and force a pre-loaded binding (breaking
  predict-time replay).
- **S3. Late `mark_as_X` is forbidden when any feature step is cross-row.**
  For any cross-row step (lag, rolling, group-agg, target shift,
  side-join, `drop_nulls` on a shifted column), the X marker goes
  **upstream** of that step. The step references the cross-row source
  as an additional `apply_func` argument. See
  `references/layer_examples.md`.
- **S4. Layer 1 doesn't know the question.** Loaders describe *what
  data exists* — never *which rows we want predictions for*. Anything
  task-specific (`target.shift(-HORIZON)`, `drop_nulls("y")`, etc) goes
  past the marker into Layer 2 or 3. Constructive test: *would an
  external consumer derive this same output without knowing your
  task?*
- **S5. Leakage rule.** Any computation using statistics learned from
  the data (means, medians, quantiles, vocabularies, target
  distribution) MUST be stateful — `.skb.apply(estimator)`, never
  `.skb.apply_func(lambda …)`. See `references/data-leakage.md`.

## Canonical IID code

The 90% case. Copy + adapt; replace `TARGET_COL` and the regressor.

```python
import skrub
from sklearn.ensemble import HistGradientBoostingRegressor

from <pkg>.data import TARGET_COL, load_raw


def build_learner(data_dir_preview=None):
    """Return the unfit learner (a skrub SkrubLearner)."""
    data_dir = (
        skrub.var("data_dir", value=str(data_dir_preview))
        if data_dir_preview is not None
        else skrub.var("data_dir")
    )

    data = data_dir.skb.apply_func(load_raw)
    X = data.drop(columns=[TARGET_COL]).skb.mark_as_X()
    y = data[TARGET_COL].skb.mark_as_y()

    predictions = X.skb.apply(
        HistGradientBoostingRegressor(random_state=0), y=y
    )
    return predictions.skb.make_learner()
```

For history-dependent / panel / cold-start cases, see
`references/layer_examples.md`.

## Decision table — load the reference you need

| You're about to… | → read |
|---|---|
| Pick an estimator (Ridge vs LinearReg, HistGB vs RF, …) | `ridge-over-linear.md`, `hist-gradient-boosting.md` |
| Encode dirty/high-cardinality categoricals | `dirty-categories.md`, `minhash-encoder.md`, `gap-encoder.md` |
| Build a quick baseline from a DataFrame | `tabular-pipeline.md`, `table-vectorizer.md` |
| Pick a transformer's column scope | `selectors.md` |
| Place the X marker on a panel / time-series / cold-start graph | `layer_examples.md` |
| Compose multi-table inputs, joins, choosers | `common_patterns.md`, `source-binding.md` |
| Add a step to an existing pipeline w/o breaking prior experiments | `reproducibility_mechanics.md` |
| Audit for leakage, random_state, optimizer's curse | `data-leakage.md`, `random-state.md`, `optimizers-curse.md`, `inconsistent-preprocessing.md`, `data-validation.md` |
| Add monotonic constraints, sample weights, quantile regression | `monotonic-constraints.md`, `sample-weights.md`, `quantile-regression.md` |
| Detect OOD inputs, propagate labels through k-NN | `density-outlier-detection.md`, `semi-supervised.md` |
| Stateless sparse hashing | `hashing-vectorizer.md` |
| Write the smoke test for this pipeline | `smoke-test.md` |

## References

All paths are relative to this skill's `location` (read them with `read`).

- **Estimator choice:** `ridge-over-linear.md`, `hist-gradient-boosting.md`, `monotonic-constraints.md`, `sample-weights.md`, `quantile-regression.md`, `semi-supervised.md`, `density-outlier-detection.md`.
- **Encoders & DataOps shape:** `tabular-pipeline.md`, `table-vectorizer.md`, `minhash-encoder.md`, `gap-encoder.md`, `dirty-categories.md`, `hashing-vectorizer.md`, `selectors.md`.
- **Pipeline shape (skrub DataOps):** `layer_examples.md`, `common_patterns.md`, `source-binding.md`, `reproducibility_mechanics.md`.
- **Pitfalls:** `data-leakage.md`, `inconsistent-preprocessing.md`, `random-state.md`, `optimizers-curse.md`, `data-validation.md`.
- **Smoke test:** `smoke-test.md`.

## Companion skills

- `ml-evaluation` — `evaluate()`, CV strategy, splitter choice,
  `diagnose()`, thresholds, calibration, audit pattern.
- `ml-workspace` — file layout, where pipeline.py / features.py /
  data.py live, four-way stem pairing, design-note discipline.
