# ComparisonReport

Side-by-side comparison of multiple models.

## Creating a ComparisonReport

```python
from skore import evaluate

# From evaluate() with multiple estimators
report = evaluate([lr, rf, hgbt], X, y, splitter=0.2)

# From existing reports
from skore import compare
report = compare([report_lr, report_rf, report_hgbt])

# From dicts (named)
report = compare({"LR": report_lr, "RF": report_rf})
```

## Requirement: shared test targets

All reports must share identical test targets (validated via array hashing).
Different `X_test` and training data are OK — only `y_test` must match.

## Key difference: no data accessor

`ComparisonReport` has no `data` accessor because models may use different
datasets.

## Comparison workflow

```python
# Summary table of all models
report.metrics.summarize().frame()

# Overlay ROC curves
report.metrics.roc().plot(subplot_by=None)

# Per-model ROC in subplots
report.metrics.roc().plot()
```

## Typical use case

```python
from skore import evaluate, Project

project = Project("my-project")

for C in [1e-3, 1e-2, 1e-1, 1.0]:
    est = LogisticRegression(C=C)
    report = evaluate(est, X, y, splitter=0.2, pos_label=1)
    project.put(f"lr-C-{C:.0e}", report)

# Later: load and compare best
summary = project.summarize()
best = summary.query("log_loss < 0.2").reports(return_as="comparison")
best.metrics.summarize().frame()
```
