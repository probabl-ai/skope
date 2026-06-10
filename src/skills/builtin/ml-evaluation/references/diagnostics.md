# Automatic diagnostics with diagnose()

`EstimatorReport`, `CrossValidationReport`, and `ComparisonReport` all expose
a `diagnose()` method that runs automated checks and returns human-readable
findings with stable check codes.

## Usage

```python
from skore import evaluate

report = evaluate(estimator, X, y, splitter=0.2)
report.diagnose()
```

Each finding includes a short explanation and a check code (e.g. SKD001).

### Ignoring checks

```python
# Per-call
report.diagnose(ignore=["SKD001"])

# Globally
from skore import configuration
configuration.ignore_checks = ["SKD001"]
```

## SKD001 — Potential overfitting

Compares train and test scores across all default predictive metrics (excluding
timing metrics). A metric votes "overfitting" when the train-favored gap
exceeds an adaptive threshold.

### Threshold formula

```
threshold = max(0.03, 0.10 * |reference|)
```

Where `reference` is the train score for higher-is-better metrics or the test
score for lower-is-better metrics.

### Gap detection

- Higher-is-better (accuracy, ROC AUC, ...): `train - test >= threshold`
- Lower-is-better (log_loss, RMSE, ...): `test - train >= threshold`

The check triggers when a **strict majority** of metrics vote for overfitting.

### Mitigation

- Simplify the model or apply stronger regularization
- Improve feature engineering (fewer noisy features)
- Use better validation protocols (stratified CV, time-based splits)

## SKD002 — Potential underfitting

Checks two conditions simultaneously across predictive metrics:

### Condition 1: train and test scores are similar

```
|train - test| <= max(0.03, 0.05 * max(|train|, |test|))
```

### Condition 2: neither score significantly beats a dummy baseline

The baseline uses `DummyClassifier(strategy="prior")` for classification or
`DummyRegressor(strategy="mean")` for regression. A score must exceed:

```
max(0.01, 0.03 * |baseline|)
```

Both conditions must hold. The check triggers when a strict majority of
comparable metrics vote for underfitting.

### Mitigation

- Increase model capacity (more trees, deeper network)
- Improve data representation and features
- Tune hyperparameters
- Collect richer data

## Cross-validation behavior

For `CrossValidationReport`, checks run **per split** and aggregate at the
report level. An issue appears only when detected in a strict majority of
splits — a single bad fold won't trigger a warning.

## ComparisonReport behavior

Diagnostics run on each component report separately and are grouped by
component in the output. This lets you spot which specific model is
overfitting or underfitting in a multi-model comparison.

## Recommended

- Run `diagnose()` after every `evaluate()` call as a sanity check
- Don't ignore checks without understanding why they fired
- SKD001 + high test score = probably fine (complex model, plenty of data)
- SKD001 + low test score = real problem (model memorizing noise)
- SKD002 often means the model is too simple for the data, or the features
  don't carry enough signal
