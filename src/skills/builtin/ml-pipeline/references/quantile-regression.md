# Quantile regression for prediction intervals

Quantile regression predicts specific quantiles (e.g., 10th and 90th
percentile) instead of the mean, giving prediction intervals that quantify
uncertainty.

## The pinball loss

The **pinball loss** penalizes under- and over-predictions asymmetrically.
The weighting factor directly corresponds to the target quantile — higher
penalty on under-predictions shifts the regression line upward.

## scikit-learn implementations

### Linear quantile regression

```python
from sklearn.linear_model import QuantileRegressor

# Predict 10th and 90th percentile bounds
model_low = QuantileRegressor(quantile=0.1, alpha=0.0)
model_high = QuantileRegressor(quantile=0.9, alpha=0.0)

model_low.fit(X_train, y_train)
model_high.fit(X_train, y_train)

# Prediction interval: [model_low.predict(X), model_high.predict(X)]
```

Produces parallel straight-line boundaries (constant-width intervals).

### Non-linear with HistGradientBoosting

```python
from sklearn.ensemble import HistGradientBoostingRegressor
from skrub import MinHashEncoder
from sklearn.pipeline import make_pipeline

# With dirty categorical features, use MinHashEncoder in a pipeline
pipe_low = make_pipeline(
    MinHashEncoder(n_components=100),
    HistGradientBoostingRegressor(loss="quantile", quantile=0.1),
)
pipe_high = make_pipeline(
    MinHashEncoder(n_components=100),
    HistGradientBoostingRegressor(loss="quantile", quantile=0.9),
)

pipe_low.fit(X_train, y_train)
pipe_high.fit(X_train, y_train)
```

Captures non-linear patterns: **intervals widen where data has more variance**
and narrow where it's more predictable.

## Recommended

- Use quantile regression when you need uncertainty bounds, not just point
  estimates
- `HistGradientBoostingRegressor` with `loss="quantile"` is the most flexible
  option — captures heteroscedastic (varying-width) intervals
- `QuantileRegressor` is simpler but limited to linear boundaries
- Any algorithm optimizing a customizable loss can be adapted for quantile
  prediction via the pinball loss
