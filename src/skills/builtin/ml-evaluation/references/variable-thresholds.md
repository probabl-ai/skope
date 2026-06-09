# Variable thresholds: input-dependent decision boundaries

When error costs depend on input features, a fixed threshold is suboptimal.
For example, in fraud detection, a $1 fraudulent transaction is less
consequential than a $20M one — you should require higher confidence for
larger transactions.

## Mathematical foundation

The optimal threshold comes from equating the expected values of positive and
negative decisions:

```
E[positive decision] = E[negative decision]
```

When cost functions depend on a feature (e.g., transaction amount), the
threshold becomes a function of that feature:

```
threshold(amount) = cost_false_positive(amount) / (cost_false_positive(amount) + cost_false_negative(amount))
```

For fraud detection with `cost_FP = fixed_cost` and
`cost_FN = transaction_amount`:

```
threshold(amount) = fixed_cost / (fixed_cost + amount)
```

This produces a curve: low threshold for large transactions (catch more fraud),
high threshold for small ones (avoid unnecessary blocks).

## Implementation

```python
from sklearn.base import BaseEstimator, ClassifierMixin
import numpy as np

class VariableThresholdClassifier(BaseEstimator, ClassifierMixin):
    """Wraps a classifier with an input-dependent threshold function."""

    def __init__(self, estimator, threshold_fn, feature_idx=0):
        self.estimator = estimator
        self.threshold_fn = threshold_fn
        self.feature_idx = feature_idx

    def fit(self, X, y):
        self.estimator.fit(X, y)
        self.classes_ = self.estimator.classes_
        return self

    def predict(self, X):
        proba = self.estimator.predict_proba(X)[:, 1]
        thresholds = self.threshold_fn(X[:, self.feature_idx])
        return (proba >= thresholds).astype(int)

    def predict_proba(self, X):
        return self.estimator.predict_proba(X)

# Usage: fraud detection with amount-dependent threshold
def fraud_threshold(amount, fixed_cost=50):
    return fixed_cost / (fixed_cost + amount)

model = VariableThresholdClassifier(
    estimator=calibrated_pipeline,
    threshold_fn=fraud_threshold,
    feature_idx=amount_column_idx,
)
```

## Wrong

Using a fixed 0.5 threshold for all transactions:

```python
y_pred = (model.predict_proba(X_test)[:, 1] > 0.5).astype(int)
# Misses high-value fraud; blocks too many small transactions
```

## Right

Variable threshold based on transaction amount:

```python
y_pred = var_threshold_model.predict(X_test)
# More aggressive on large transactions; lenient on small ones
# Estimated >$1M/year improvement over fixed threshold
```

## Recommended

- Use variable thresholds when error costs clearly depend on input features
- Requires well-calibrated probabilities (see `probability-calibration.md`)
- Start with `TunedThresholdClassifierCV` for a fixed optimal threshold;
  graduate to variable thresholds when business logic demands it
- The threshold function should be derived from your business cost model,
  not tuned empirically
