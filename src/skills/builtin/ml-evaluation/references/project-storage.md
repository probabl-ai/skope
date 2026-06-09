# Project: storing and retrieving experiments

`Project` persists `EstimatorReport` objects for later retrieval, comparison,
and filtering. Storage is local by default or remote via skore hub.

## Creating a Project

```python
from skore import Project

# Local storage (default)
project = Project("my-experiment")

# Remote storage via skore hub
project = Project("my-experiment", mode="hub")
```

## Storing reports

```python
from skore import evaluate

report = evaluate(estimator, X, y, splitter=0.2, pos_label=1)
project.put("baseline-lr", report)
```

Store as many reports as needed under unique string keys.

## Retrieving reports

### Single report

```python
report = project.get("baseline-lr")
report.metrics.summarize().frame()
```

### Batch retrieval with summarize()

```python
summary = project.summarize()
# → interactive table with parallel coordinates plot (in Jupyter)
```

Filter and extract reports:

```python
# Get reports matching a condition
filtered = summary.query("log_loss < 0.2")
comparison = filtered.reports(return_as="comparison")
comparison.metrics.summarize().frame()
```

## Experiment loop pattern

```python
from skore import evaluate, Project
from sklearn.linear_model import LogisticRegression

project = Project("lr-sweep")

for C in [1e-3, 1e-2, 1e-1, 1.0]:
    est = LogisticRegression(C=C)
    report = evaluate(est, X, y, splitter=0.2, pos_label=1)
    report.diagnose()  # check for overfitting/underfitting
    project.put(f"lr-C-{C:.0e}", report)

# Compare all runs
summary = project.summarize()
best = summary.query("roc_auc > 0.9").reports(return_as="comparison")
best.metrics.roc().plot(subplot_by=None)
```

## Cache persistence

`EstimatorReport` caches predictions in-memory by default — lost between
sessions. When a report is loaded from a `Project`, the cache is restored:

```python
report = project.get("baseline-lr")
# predictions are already cached — no recomputation needed
report.metrics.accuracy()  # fast
```

## Recommended

- Use `Project` when running multiple experiments you want to compare later
- Name reports descriptively — the key is your only identifier
- Combine with `diagnose()` to flag issues before storing
- Use `summarize()` + `query()` for post-hoc filtering instead of manual
  bookkeeping
