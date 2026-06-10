# Always prefer Ridge over LinearRegression

`Ridge` with a tuned `alpha` is strictly better than `LinearRegression` for
real-world generalization. Regularization prevents overfitting and improves
robustness to noise and outliers.

## Why Ridge wins

`LinearRegression` minimizes `||Xw - y||²` and can overfit via large weights.
`Ridge` adds `alpha * ||w||²`, trading small training error for better
generalization.

## Wrong

Using plain `LinearRegression`, especially with many features or noisy data:

```python
from sklearn.linear_model import LinearRegression

model = LinearRegression()
model.fit(X_train, y_train)
# Near-zero training error (overfitting smell on 100 samples)
# Degrades significantly with a single outlier
```

## Right

```python
from sklearn.linear_model import Ridge
from sklearn.model_selection import GridSearchCV
import numpy as np

# Always tune alpha via cross-validation in log-space
model = GridSearchCV(
    Ridge(),
    param_grid={"alpha": np.logspace(-3, 3, 20)},
    cv=5,
)
model.fit(X_train, y_train)
```

## The alpha parameter

- Very small alpha → Ridge behaves like `LinearRegression`
- Very large alpha → all coefficients shrink toward zero
- **Search in log-space** (e.g., `np.logspace(-3, 3, 20)`) — the effect is
  highly nonlinear

Visualization of alpha's effect: increasing alpha progressively compresses all
regression coefficients toward zero.

## Recommended

Ridge is also more robust to outliers — regularization limits any single
point's influence on weights.

- **Always use Ridge** instead of `LinearRegression` — there is no practical
  scenario where plain OLS is preferable
- **Tune alpha via GridSearchCV** with log-space values
- This applies broadly: whenever a model offers a regularization parameter,
  tune it via cross-validation
- For heterogeneous DataFrames with dirty categories, pair with `GapEncoder`
  (interpretable topics, ideal for linear models) or use `tabular_pipeline(Ridge())`
  which adds encoding, imputation, and `SquashingScaler` automatically.
  See `gap-encoder.md` and `tabular-pipeline.md` (siblings) for encoding details.
