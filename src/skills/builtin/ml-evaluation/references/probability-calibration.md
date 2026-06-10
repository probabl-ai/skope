# Probability calibration

Two models with identical precision/recall/accuracy can differ dramatically in
calibration. If a model outputs 0.9 confidence, ~90% of those should be
positive. Poor calibration makes `predict_proba` unreliable for threshold
and cost-based decisions.

## Checking calibration

```python
from sklearn.calibration import CalibrationDisplay

CalibrationDisplay.from_estimator(model, X_test, y_test, strategy="quantile")
```

The calibration chart bins predicted probabilities (x-axis) vs observed positive
fraction (y-axis). A perfectly calibrated model follows the diagonal.

In a skore workflow, evaluate the model first, then check calibration:

```python
from skore import evaluate

report = evaluate(pipe, X, y, splitter=0.2, pos_label=1)
report.metrics.brier_score()  # lower is better; measures calibration quality
```

## Calibration by model type

- **Logistic regression**: naturally well-calibrated (hugs the diagonal)
- **Naive Bayes**: often poorly calibrated (extreme probabilities near 0/1)
- **Tree-based models**: can be poorly calibrated; outputs are empirical
  frequencies from leaf nodes

## Binning strategies

- **`strategy="uniform"`**: equal-width bins. Can leave some bins empty.
- **`strategy="quantile"`**: equal-frequency bins. Recommended — ensures
  each bin has enough data points for a reliable estimate.

## Sample size matters

Calibration estimates require sufficient data per bin. With too few test
samples, calibration dots scatter erratically.

**Rule of thumb**: at least 30 data points per bin for reliable calibration
estimates. With 10 bins, you need ~300+ test samples.

## Wrong

Trusting `predict_proba` values without checking calibration:

```python
# Naive Bayes may output 0.99 confidence but only be correct 70% of the time
proba = nb_model.predict_proba(X_test)[:, 1]
high_confidence = proba > 0.9  # not actually 90% reliable
```

## Right

Check calibration first, then use probabilities for decisions:

```python
from sklearn.calibration import CalibrationDisplay

# Compare calibration of two models
fig, ax = plt.subplots()
CalibrationDisplay.from_estimator(lr_model, X_test, y_test, ax=ax, name="LR")
CalibrationDisplay.from_estimator(nb_model, X_test, y_test, ax=ax, name="NB")
```

## Recommended

- Always check calibration before relying on `predict_proba` for threshold
  or cost-based decisions
- Use `strategy="quantile"` for more reliable estimates
- Use `report.metrics.brier_score()` in skore for a quick calibration check
- Logistic regression is a good default when calibrated probabilities matter
- Calibration is a critical property that `classification_report` completely
  misses — check it separately
- See `threshold-tuning.md` for using calibrated probabilities with
  `TunedThresholdClassifierCV`
