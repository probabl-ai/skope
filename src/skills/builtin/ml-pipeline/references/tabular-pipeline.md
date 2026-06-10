# tabular_pipeline(): one-call ML baseline

`tabular_pipeline()` builds a complete sklearn Pipeline from a raw DataFrame —
`TableVectorizer` + appropriate preprocessing + estimator. It produces a strong
baseline with zero manual setup.

## Usage

```python
from skrub import tabular_pipeline
from sklearn.ensemble import HistGradientBoostingClassifier

pipe = tabular_pipeline(HistGradientBoostingClassifier())
pipe.fit(X_train, y_train)
```

Or specify by task name:

```python
pipe = tabular_pipeline("classification")  # uses HistGradientBoostingClassifier
pipe = tabular_pipeline("regression")      # uses HistGradientBoostingRegressor
```

## What it builds per estimator type

| Component | Tree models | Linear models |
|---|---|---|
| Low-cardinality encoder | `OrdinalEncoder` | `OneHotEncoder` |
| High-cardinality encoder | `StringEncoder` | `StringEncoder` |
| Numeric preprocessing | None | `SquashingScaler` |
| Datetime encoding | `DatetimeEncoder` | `DatetimeEncoder` (spline) |
| Missing values | Native support | `SimpleImputer` |

For tree models (HistGradientBoosting, RandomForest), the pipeline is minimal —
these estimators handle NaN and ordinal input natively.

For linear models (Ridge, LogisticRegression), it adds `SimpleImputer` and
`SquashingScaler` to handle missing values and compress outliers.

## SquashingScaler

skrub's `SquashingScaler` is a robust alternative to `StandardScaler`. It
compresses extreme values without being distorted by outliers — important for
linear models where large feature values dominate the loss.

## Recommended

- Use `tabular_pipeline()` as your first experiment on any tabular dataset
- It won't beat a tuned custom pipeline, but it's a strong baseline to
  measure against
- Pass a custom estimator for control, or a task string for convenience
- For more control over encoding, use `TableVectorizer` directly with
  custom encoder arguments
