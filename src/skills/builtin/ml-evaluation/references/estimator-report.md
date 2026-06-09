# EstimatorReport

The core report type for a single fitted estimator, created via
`evaluate(estimator, X, y, splitter=0.2)`.

## Three accessor namespaces

### report.data

```python
report.data.analyze()  # → TableReportDisplay
# Feature distributions, correlations, missing values, dtypes
```

### report.metrics

```python
report.metrics.accuracy()
report.metrics.roc_auc()
report.metrics.precision()
report.metrics.recall()
report.metrics.log_loss()
report.metrics.brier_score()
report.metrics.rmse()
report.metrics.r2()
report.metrics.confusion_matrix()     # → ConfusionMatrixDisplay
report.metrics.roc()                  # → RocCurveDisplay
report.metrics.precision_recall()     # → PrecisionRecallCurveDisplay
report.metrics.prediction_error()     # → PredictionErrorDisplay
report.metrics.fit_time()
report.metrics.predict_time()
report.metrics.timings()
report.metrics.summarize()            # → MetricsSummaryDisplay
report.metrics.add(custom_metric)     # register custom metrics
report.metrics.help()                 # show all available methods
```

### report.inspection

```python
report.inspection.coefficients()            # linear models
report.inspection.impurity_decrease()       # tree-based models
report.inspection.permutation_importance()  # any estimator
report.inspection.help()
```

## data_source parameter

Available on metrics and inspection methods:

```python
report.metrics.accuracy(data_source="train")   # training set score
report.metrics.accuracy(data_source="test")    # test set score (default)
report.metrics.accuracy(data_source="X_y", X=X_new, y=y_new)  # custom data
```

## Caching

```python
report.cache_predictions()   # pre-compute all predictions
report.clear_cache()         # free memory
report.get_predictions()     # returns cached or computes on demand
```

Cache is in-memory only — not persisted between sessions (except when loading
from a Project).

## Display objects

All display-returning methods produce objects with a uniform API:

```python
display = report.metrics.roc()
display.plot()                # → matplotlib Figure
display.frame()              # → pandas DataFrame
display.set_style(chance_level_kwargs=dict(linestyle="-", color="purple"))
display.help()               # show available attributes
```
