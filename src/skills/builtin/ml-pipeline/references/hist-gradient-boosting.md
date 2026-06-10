# HistGradientBoosting: the default for tabular data

`HistGradientBoostingClassifier` and `HistGradientBoostingRegressor` should be
your default choice for tabular datasets with >10k samples. They use
histogram-based splitting for dramatically faster training with negligible
accuracy loss.

## How it works

Standard gradient boosting evaluates every unique feature value as a candidate
split — O(n) per feature. Histogram-based boosting bins features into fixed
buckets (default 256), evaluating only bin boundaries — O(bins) per feature.

The result: virtually identical predictive performance with **orders of
magnitude faster training** on large datasets.

## Wrong

Using base `GradientBoostingRegressor` on a large dataset:

```python
from sklearn.ensemble import GradientBoostingRegressor

# Slow: evaluates every unique value as split candidate
model = GradientBoostingRegressor(n_estimators=200, max_depth=5)
model.fit(X_train, y_train)  # minutes on 100k+ rows
```

## Right

```python
from sklearn.ensemble import HistGradientBoostingRegressor

# Fast: 256 bins, native NaN support, early stopping by default
model = HistGradientBoostingRegressor(max_iter=200, max_depth=5)
model.fit(X_train, y_train)  # seconds on 100k+ rows
```

## Quick baseline with tabular_pipeline()

Use skrub's `tabular_pipeline()` to build a complete pipeline from a raw
DataFrame in one call — encoding, NaN handling, and dtypes are automatic:

```python
from skrub import tabular_pipeline

pipe = tabular_pipeline(HistGradientBoostingClassifier())
pipe.fit(X_train, y_train)
```

## With dirty categorical features

For messy text categories (job titles, product names), pair with skrub's
`MinHashEncoder` which produces dense output optimized for trees. See
`minhash-encoder.md`, `dirty-categories.md`, and `selectors.md` (siblings)
for encoder selection, DataOps integration, and column-specific encoding.

## Key advantages

- **Native NaN handling**: no imputation needed (NaN gets its own bin)
- **Early stopping**: enabled by default, prevents overfitting
- **Monotonic constraints**: inject domain knowledge (see `monotonic-constraints.md`)
- **Categorical support**: `categorical_features` parameter for native handling
- **Learning rate (shrinkage)**: controls overfitting; lower values = slower
  convergence but better generalization. Default hyperparameters are competitive.

## Recommended

- Prefer `HistGradientBoosting*` over `GradientBoosting*` for any non-trivial
  dataset size (>10k samples)
- Start with default hyperparameters — they are well-tuned
- Use early stopping (default) to avoid manual `n_estimators` tuning
- For learning rate: lower values need more iterations but reduce overfitting;
  with sufficient data, overfitting effect diminishes
