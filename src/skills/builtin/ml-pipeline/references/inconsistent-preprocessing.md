# Inconsistent preprocessing

Transforms applied during training must be applied identically on test and
production data. Otherwise the model produces wrong predictions silently.

## Example setup

```python
>>> from sklearn.datasets import make_regression
>>> from sklearn.model_selection import train_test_split

>>> random_state = 42
>>> X, y = make_regression(random_state=random_state, n_features=1, noise=1)
>>> X_train, X_test, y_train, y_test = train_test_split(
...     X, y, test_size=0.4, random_state=random_state)
```

## Wrong

The train dataset is scaled, but not the test dataset:

```python
>>> from sklearn.metrics import mean_squared_error
>>> from sklearn.linear_model import LinearRegression
>>> from sklearn.preprocessing import StandardScaler

>>> scaler = StandardScaler()
>>> X_train_transformed = scaler.fit_transform(X_train)
>>> model = LinearRegression().fit(X_train_transformed, y_train)
>>> mean_squared_error(y_test, model.predict(X_test))
62.80...
```

## Fix: sklearn Pipeline

`Pipeline` chains transformers and estimators so `transform` is always called
on test data:

```python
>>> from sklearn.pipeline import make_pipeline

>>> model = make_pipeline(StandardScaler(), LinearRegression())
>>> model.fit(X_train, y_train)
>>> mean_squared_error(y_test, model.predict(X_test))
0.90...
```

This works for a linear sequence of transforms on a single table. For anything
more complex — multiple tables, joins, column-specific transforms, or
pandas/polars operations — use skrub DataOps.

## Recommended: skrub DataOps

DataOps record every operation as a DAG. When you export a learner via
`.skb.make_learner()`, all transformations replay automatically on new data —
you cannot forget a step. DataOps go further than Pipeline: DAG topology
(vs linear chain), column-specific transforms via selectors, pandas/polars
tracking, built-in cross-validation, and visual debugging.

See `selectors.md`, `dirty-categories.md`, and `table-vectorizer.md` (siblings
of this file) for DataOps examples, selector usage, and detailed Pipeline vs
DataOps comparison.

Note: skrub's `MinHashEncoder` is **stateless** — train/test inconsistency is
impossible regardless of approach. Stateful encoders like `GapEncoder` still
need Pipeline or DataOps.
