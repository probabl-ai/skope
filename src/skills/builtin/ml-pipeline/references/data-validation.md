# Input data validation

scikit-learn validates inputs via `check_X_y` (features + targets jointly) and
`check_array` (features only). Both reject NaN/infinity, wrong dtypes, shape
mismatches, and incompatible sparse formats by default.

## Wrong

Passing data with NaN values to an estimator that doesn't support them:

```python
>>> import numpy as np
>>> from sklearn.linear_model import LinearRegression

>>> X = np.array([[1, 2], [3, np.nan], [5, 6]])
>>> y = np.array([1, 2, 3])
>>> LinearRegression().fit(X, y)  # ValueError from check_X_y
```

## Right

Use estimators that natively handle NaN, or impute first:

```python
>>> from sklearn.ensemble import HistGradientBoostingClassifier

>>> # HistGradientBoosting natively handles NaN
>>> HistGradientBoostingClassifier().fit(X, y)  # works

>>> # Or impute NaN values first
>>> from sklearn.impute import SimpleImputer
>>> from sklearn.pipeline import make_pipeline
>>> pipe = make_pipeline(SimpleImputer(), LinearRegression())
>>> pipe.fit(X, y)  # works
```

## Estimator-specific behavior

| Estimator family | NaN support | Sparse support |
|---|---|---|
| `HistGradientBoosting*` | Native (via `_preprocess_X`) | No (rejects sparse) |
| `LinearRegression`, `Ridge` | No (must impute) | Yes |
| `RandomForest*` | No (must impute) | Yes |
| Most transformers | Varies | Check docs per transformer |

## Cleaning data with skrub

skrub's `Cleaner` and `DropUninformative` handle common data quality issues
before they reach estimator validation:

```python
>>> from skrub import Cleaner, ApplyToCols, DropUninformative

>>> # Cleaner: parse dtypes, cast numerics to float32, drop constant columns
>>> cleaner = Cleaner(drop_if_constant=True)
>>> df_clean = cleaner.fit_transform(df)

>>> # DropUninformative: remove columns with >50% missing values
>>> dropper = ApplyToCols(DropUninformative(drop_null_fraction=0.5))
>>> df_reduced = dropper.fit_transform(df_clean)
```

`Cleaner` runs automatically inside `TableVectorizer`, so if you use
`TableVectorizer` or `tabular_pipeline()`, you get this for free.

## Recommended

- Check estimator documentation for NaN/sparse support before building pipelines
- Use `SimpleImputer` in a `Pipeline` when your estimator doesn't handle NaN
- Use skrub's `Cleaner` to sanitize DataFrames (parse dtypes, drop constant
  columns) and `DropUninformative` to remove mostly-null columns
- `HistGradientBoosting*` is the safest default for data with missing values
- For custom estimators, use `check_X_y` / `check_array` in your `fit` method
  to provide clear error messages
