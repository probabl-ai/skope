# The evaluate() function

`evaluate()` is the single entry point for all skore report types. The
`splitter` parameter controls what you get back.

## Splitter semantics

```python
from skore import evaluate
from skrub import MinHashEncoder
from sklearn.ensemble import HistGradientBoostingClassifier
from sklearn.pipeline import make_pipeline

pipe = make_pipeline(MinHashEncoder(), HistGradientBoostingClassifier())

# Float → single train/test split → EstimatorReport
report = evaluate(pipe, X, y, splitter=0.2, pos_label=1)

# Integer → k-fold CV → CrossValidationReport
report = evaluate(pipe, X, y, splitter=3, pos_label=1)

# CV splitter object → CrossValidationReport
from sklearn.model_selection import StratifiedKFold
report = evaluate(pipe, X, y, splitter=StratifiedKFold(n_splits=5), pos_label=1)

# List of estimators → ComparisonReport
pipe_ridge = make_pipeline(GapEncoder(), Ridge())
report = evaluate([pipe, pipe_ridge], X, y, splitter=0.2, pos_label=1)
```

## Key parameters

### pos_label

Required for binary classification metrics when the positive class is not
obvious:

```python
report = evaluate(estimator, X, y, splitter=0.2, pos_label=1)
```

### Prefit mode

Skip fitting when the estimator is already trained:

```python
report = evaluate(fitted_estimator, X, y, splitter="prefit")
```

In prefit mode, `X` and `y` are used as test data only — no fitting occurs.

### data_source for new data

Evaluate on custom data after creating the report:

```python
report = evaluate(estimator, X, y, splitter=0.2)
report.metrics.accuracy(data_source="X_y", X=X_new, y=y_new)
```

`data_source` options: `"train"`, `"test"`, or `"X_y"` (pass custom X, y).

## train_test_split and TrainTestSplit

skore provides its own `train_test_split` and a `TrainTestSplit` splitter
compatible with the sklearn CV API:

```python
from skore import train_test_split, TrainTestSplit

# Functional API (like sklearn's)
X_train, X_test, y_train, y_test = train_test_split(X, y, test_size=0.2)

# As a splitter object (pass to evaluate or sklearn CV tools)
splitter = TrainTestSplit(test_size=0.2)
report = evaluate(pipe, X, y, splitter=splitter, pos_label=1)
```

`TrainTestSplit` is a single-split CV splitter — useful when you want a
train/test split object that works anywhere sklearn expects a CV splitter.
