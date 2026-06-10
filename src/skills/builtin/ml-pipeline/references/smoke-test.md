# Smoke test

The minimal pytest that catches the "load → featurize → split"
anti-pattern at iteration time, before it reaches production. It is
the executable proof of the X-marker placement rule.

## Two assertions, two severities

### Hard — the row-count check

```python
assert len(predictions) == n_predict_grid_rows
```

Structural correctness. Binary pass/fail; this is the whole point.
A correctly built pipeline (X marker upstream of any cross-row step)
satisfies this trivially. A pipeline that loads-then-features-then-
splits fails because predict-time featurization on the predict env
runs with no pre-history buffer and silently drops cold-start rows.

`n_predict_grid_rows` is the count of rows the predict env *claims*
to want predictions for — typically the number of target-time rows
in the predict-time grid. If the source binding is a directory of
raw files, it is the row count of the supervised frame derived from
the predict env (e.g. `len(build_supervised_frame(predict_dir))`).

### Soft — the metric-vs-CV gap

```python
smoke_mae = mean_absolute_error(y_true, predictions)
assert smoke_mae < 3 * CV_MAE_MEAN, (
    f"smoke MAE {smoke_mae:.0f} > 3 × CV mean ({CV_MAE_MEAN:.0f}) — "
    f"predictions may be NaN-poisoned even though the count matches."
)
```

The prediction count is right, but values are garbage because some
features are NaN at predict time (encoder hasn't seen a category, a
lag is null because the upstream history reference wasn't wired).
`3×` is a starting heuristic — adjust per task. The bound has to be
loose enough that a *legitimate* hard-season window doesn't trip it.

Skip the soft assertion only if there is no obvious metric
comparator (e.g. the smoke fixture has no ground truth). When you
skip, leave a comment explaining why.

`CV_MAE_MEAN` is hardcoded at the top of the test file from the
matching design note's headline. The test does **not** import skore
or read the project store at runtime — it must be runnable in any
environment that can `import skrub` and `import sklearn`.

## Stop conditions

- **Don't shrink the assertion.** Exact row-count equality. Not
  "approximately equal", not "at least 80%". A mismatch *is* the
  failure mode the smoke test exists to catch.
- **Don't synthesize the fixture.** Read the real `data/` source. The
  loaders the experiment uses are the loaders the smoke test must
  exercise; synthetic fixtures skip the exact code that breaks in
  production.
- **No wrappers, no NaN-handling, no `eval_mode` hacks.** If the
  smoke test only passes after wrapping the predictor or
  conditioning on `eval_mode`, the pipeline is wrong — fix the
  X-marker placement, don't paper over the failure.
- **No skore import in the test.** Smoke is portable; tracking is a
  side artifact. Hardcode the CV-mean baseline as a literal.

## Diagnostic by construction

The fixture is built specifically to **fail on the buggy shape and
pass on the correct one**. Concretely, the predict-time env-dict
carries only the rows we want predictions for, with no pre-history
buffer beyond what predict-time-known features absolutely require.

- **Late-`mark_as_X` pipeline**: features compute from the predict
  env alone; backward lags / rolling windows have NaN at cold-start
  rows; the pre-marker `drop_nulls` (or model NaN intolerance) drops
  them. `len(predictions) < n_predict_grid_rows`. Test fails.
- **Early-`mark_as_X` pipeline**: marker lands on the predict-grid
  node (Layer 2); history-dependent features take the upstream
  history DataOp as an additional `apply_func` arg. At predict time
  the history node resolves to the full available history, so the
  join produces real values for every row in the predict grid.
  `len(predictions) == n_predict_grid_rows`. Test passes.

**Smallest predict window is best.** A single horizon-length slice
(e.g. one day for t+24) is enough to expose the failure; larger
windows hide it behind volume.

## Source-binding shapes

| Binding | Predict-env construction | `n_predict_grid_rows` |
|---|---|---|
| **Directory of raw files** — `data_dir`-style var | Write a tiny temp dir with time-sliced raw files via pytest's `tmp_path`; bind as `data_dir`. | `len(build_supervised_frame(predict_dir))`. |
| **Predict-grid + raw-history sources** — early-mark shape with `predict_grid` + `history_source` separate vars | Build the in-memory `predict_grid` value (list of timestamps, panel-key grid) and source identifiers; no file write. | `len(predict_grid)`. |
| **Materialized `(X, y)` IID** | Hold out a small subset of rows from `X` (and matching `y`) before fit. | `len(predict_subset)`. |

For IID pipelines with no cross-row dependencies the diagnostic-by-
construction property does not apply (no cross-row reaches to break).
The smoke test still catches loader bugs that drop/duplicate rows on
smaller input, prediction-shape mismatches, and NaN-poisoning from
unseen categories — keep it as a sanity check.

## Standard pytest shape

One test function per smoke test file. The function name mirrors
the experiment stem so pytest output is self-explanatory.

```python
"""Smoke test for `experiments/NN_<short_name>.py`."""

import pytest

from <pkg> import PROJECT_ROOT
from <pkg>.pipeline import build_learner

DATA_DIR = PROJECT_ROOT / "data"
CV_MAE_MEAN = 12.3  # from journal/NN_<short_name>.md § Status.headline


@pytest.fixture
def train_predict_envs(tmp_path):
    """Build (train_env, predict_env, n_predict_grid_rows, y_true).

    Diagnostic by construction: predict_env carries only the rows we
    want predictions for, with no pre-history padding.
    """
    # ... per-experiment fixture construction ...
    return train_env, predict_env, n_predict_grid_rows, y_true


def test_NN_<short_name>(train_predict_envs):
    """Predict-time replay must produce one prediction per predict-grid row."""
    train_env, predict_env, n_predict_grid_rows, y_true = train_predict_envs

    learner = build_learner()
    learner.fit(train_env)
    predictions = learner.predict(predict_env)

    assert len(predictions) == n_predict_grid_rows, (
        f"got {len(predictions)} predictions for "
        f"{n_predict_grid_rows} predict-grid rows — pipeline is "
        f"dropping cold-start rows; check `mark_as_X` placement."
    )

    from sklearn.metrics import mean_absolute_error
    smoke_mae = mean_absolute_error(y_true, predictions)
    assert smoke_mae < 3 * CV_MAE_MEAN, (
        f"smoke MAE {smoke_mae:.0f} > 3 × CV mean ({CV_MAE_MEAN:.0f}) — "
        f"predictions may be NaN-poisoned."
    )
```

## Failure semantics

- **Hard-assertion failure** (row count) → the pipeline is broken.
  Re-enter pipeline design (this skill's other references); audit
  the X-marker placement. Don't tune the model, don't loosen the
  assertion, don't add a wrapper. Fix the shape.
- **Soft-assertion failure** (metric way off) → predictions exist but
  are garbage on the smoke window. Most common cause: an upstream
  history node isn't resolving correctly at predict time, so a lag
  column is silently NaN. Inspect `learner.skb.full_report()` and
  look for nodes whose value at predict time doesn't match fit time.
