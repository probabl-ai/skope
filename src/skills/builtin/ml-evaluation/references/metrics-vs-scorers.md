# Metrics vs scorers

scikit-learn distinguishes between **metrics** and **scorers**. Confusing the
two causes `ValueError` when passing metrics to `GridSearchCV` or
`cross_val_score`. Skore's report API avoids this distinction for most
workflows, but you still need scorers for hyperparameter search.

## The difference

- **Metric function**: `metric(y_true, y_pred)` -> score value
- **Scorer object**: `scorer(estimator, X, y)` -> calls `estimator.predict(X)`
  internally, then computes the metric

`GridSearchCV`, `RandomizedSearchCV`, and `cross_val_score` expect **scorers**,
not metric functions.

## Wrong

Passing a metric function directly to `scoring`:

```python
from sklearn.metrics import mean_absolute_error
from sklearn.model_selection import RandomizedSearchCV

# This raises ValueError -- mean_absolute_error expects (y_true, y_pred),
# but GridSearchCV passes (estimator, X, y)
search = RandomizedSearchCV(pipe, param_distributions, scoring=mean_absolute_error)
```

## Right

Wrap with `make_scorer`:

```python
from sklearn.metrics import mean_absolute_error, make_scorer

mae_scorer = make_scorer(mean_absolute_error, greater_is_better=False)
search = RandomizedSearchCV(pipe, param_distributions, scoring=mae_scorer)
```

> **Note:** `greater_is_better=False` negates the score so that scikit-learn's
> internal maximization works correctly for error metrics.

## The skore way: report.metrics

For evaluation (not hyperparameter search), skore's report API handles metric
computation directly — no need for `make_scorer`:

```python
from skore import evaluate

report = evaluate(pipe, X, y, splitter=0.2)

# Access metrics directly — no scorer boilerplate
report.metrics.accuracy()
report.metrics.roc_auc()
report.metrics.summarize().frame()  # all metrics at once
```

Use `make_scorer` only when you need to pass a custom metric to `GridSearchCV`
or `TunedThresholdClassifierCV`.

## Custom business metrics

Real-world ML almost always requires bespoke metrics aligned with business
objectives:

```python
def overshoot_metric(y_true, y_pred, threshold=1000):
    """Count predictions that overshoot by more than threshold."""
    return (y_pred - y_true > threshold).sum()

# For GridSearchCV / TunedThresholdClassifierCV
overshoot_scorer = make_scorer(overshoot_metric, greater_is_better=False, threshold=1000)
```

## Multi-metric scoring

Track multiple metrics simultaneously during cross-validation:

```python
scoring = {
    "mae": make_scorer(mean_absolute_error, greater_is_better=False),
    "overshoot": overshoot_scorer,
}
search = RandomizedSearchCV(pipe, param_distributions, scoring=scoring, refit="mae")
```

With skore, multi-metric evaluation is built in:

```python
report.metrics.summarize().frame()  # returns all metrics as a DataFrame
```

## Recommended

- Use skore's `report.metrics` for evaluation — it handles metric computation
- Use `make_scorer` only for `GridSearchCV` / `TunedThresholdClassifierCV`
- Set `greater_is_better=False` for error metrics (MAE, MSE, etc.)
- Build custom scorers tied to your business objective
