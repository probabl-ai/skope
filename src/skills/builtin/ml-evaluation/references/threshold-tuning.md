# Threshold tuning with TunedThresholdClassifierCV

The default 0.5 decision threshold is arbitrary and often suboptimal, especially
with custom business metrics. Tuning the threshold often has **larger impact
than tuning hyperparameters**.

## How it works

`TunedThresholdClassifierCV` wraps a classifier and finds the threshold that
maximizes a given scoring function via cross-validation:

```python
from sklearn.model_selection import TunedThresholdClassifierCV
from sklearn.metrics import make_scorer

business_scorer = make_scorer(my_business_metric)

tuned = TunedThresholdClassifierCV(
    estimator=pipeline,
    scoring=business_scorer,
    n_thresholds=100,
    n_jobs=-1,
)
tuned.fit(X_train, y_train)

# Optimal threshold stored:
print(tuned.best_threshold_)  # e.g., 0.38 instead of default 0.5

# Predictions use the tuned threshold:
y_pred = tuned.predict(X_test)
```

## Evaluating the tuned model with skore

Wrap the tuned model in `evaluate()` for a full report:

```python
from skore import evaluate
from skrub import MinHashEncoder
from sklearn.ensemble import HistGradientBoostingClassifier
from sklearn.pipeline import make_pipeline

pipe = make_pipeline(MinHashEncoder(), HistGradientBoostingClassifier())
tuned = TunedThresholdClassifierCV(pipe, scoring="f1")

report = evaluate(tuned, X, y, splitter=0.2, pos_label=1)
report.metrics.summarize().frame()  # includes metrics at the tuned threshold
```

## Inspecting the threshold-score curve

```python
tuned = TunedThresholdClassifierCV(
    estimator=pipeline,
    scoring=business_scorer,
    store_cv_results=True,
)
tuned.fit(X_train, y_train)

# Plot threshold vs score
import matplotlib.pyplot as plt
plt.plot(tuned.cv_results_["thresholds"], tuned.cv_results_["scores"])
plt.axvline(tuned.best_threshold_, color="r", linestyle="--")
plt.xlabel("Threshold")
plt.ylabel("Business score")
```

## Speeding up with prefit

If you already have a fitted pipeline, skip retraining:

```python
tuned = TunedThresholdClassifierCV(
    estimator=fitted_pipeline,
    scoring=business_scorer,
    cv="prefit",     # skip cross-validation, use fitted model directly
    refit=False,     # don't refit the estimator
)
tuned.fit(X_holdout, y_holdout)  # only tunes the threshold
```

> **Warning:** When using `cv="prefit"`, always use a **separate holdout set**
> for threshold tuning to avoid overfitting the threshold to the training data.

## Recommended

- Try threshold tuning before spending time on hyperparameter grids — the
  impact is often larger
- Use `store_cv_results=True` to visualize the threshold-score relationship
- Evaluate the tuned model with `evaluate(tuned, X, y, ...)` for full metrics
- For speed, use `cv="prefit"` with a dedicated holdout set
- The optimal threshold differs depending on which metric you optimize (e.g.,
  0.5 for accuracy vs 0.38 for a custom business metric)
- See `variable-thresholds.md` for input-dependent thresholds
