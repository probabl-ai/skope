# CrossValidationReport

Mirrors the `EstimatorReport` API but across cross-validation folds.

## Creating a CrossValidationReport

```python
from skore import evaluate
from sklearn.model_selection import StratifiedKFold

# Integer splitter
report = evaluate(estimator, X, y, splitter=3)

# CV splitter object
report = evaluate(estimator, X, y, splitter=StratifiedKFold(n_splits=5))
```

## Per-fold access

```python
# List of EstimatorReport objects, one per fold
fold_reports = report.estimator_reports_

# Access individual fold
fold_0 = fold_reports[0]
fold_0.metrics.accuracy()
```

## Aggregation

The `aggregate` parameter controls how fold-level metrics are combined:

```python
report.metrics.accuracy()                    # default aggregation
report.metrics.accuracy(aggregate="mean")    # mean across folds
report.metrics.accuracy(aggregate=None)      # per-fold values
```

## Same accessor structure

`CrossValidationReport` has the same three accessors:

- `report.data` — dataset-level analysis
- `report.metrics` — fold-aggregated metrics
- `report.inspection` — fold-aggregated inspection

Same caching mechanism as `EstimatorReport`.
