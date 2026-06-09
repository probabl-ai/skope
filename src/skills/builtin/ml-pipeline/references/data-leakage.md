# Data leakage

Data leakage uses information unavailable at prediction time during training,
inflating CV scores and degrading production performance.

**The general rule: never call `fit` on test data.** This is easy to miss
during preprocessing — both subsets receive the same transforms, but transforms
must be **learnt** from training data only. If you normalize by the average,
use the training average — including test data leaks information.

> **Note:** This risk applies to nearly all scikit-learn transformers:
> `StandardScaler`, `SimpleImputer`, `PCA`, `SelectKBest`, etc.

### Example dataset

```python
>>> import numpy as np
>>> n_samples, n_features, n_classes = 200, 10000, 2
>>> rng = np.random.RandomState(42)
>>> X = rng.standard_normal((n_samples, n_features))
>>> y = rng.choice(n_classes, n_samples)
```

### Wrong

Using all the data to perform feature selection results in an accuracy score
much higher than chance, even though our targets are completely random:

```python
>>> from sklearn.model_selection import train_test_split
>>> from sklearn.feature_selection import SelectKBest
>>> from sklearn.ensemble import HistGradientBoostingClassifier
>>> from sklearn.metrics import accuracy_score

>>> # Incorrect: entire data is transformed before split
>>> X_selected = SelectKBest(k=25).fit_transform(X, y)

>>> X_train, X_test, y_train, y_test = train_test_split(
...     X_selected, y, random_state=42)
>>> gbc = HistGradientBoostingClassifier(random_state=1)
>>> gbc.fit(X_train, y_train)
HistGradientBoostingClassifier(random_state=1)

>>> y_pred = gbc.predict(X_test)
>>> accuracy_score(y_test, y_pred)
0.76  # should be ~0.5 for random data
```

### Right

Split first, then perform feature selection using only the train dataset:

```python
>>> X_train, X_test, y_train, y_test = train_test_split(
...     X, y, random_state=42)
>>> select = SelectKBest(k=25)
>>> X_train_selected = select.fit_transform(X_train, y_train)

>>> gbc = HistGradientBoostingClassifier(random_state=1)
>>> gbc.fit(X_train_selected, y_train)
HistGradientBoostingClassifier(random_state=1)

>>> X_test_selected = select.transform(X_test)
>>> y_pred = gbc.predict(X_test_selected)
>>> accuracy_score(y_test, y_pred)
0.5
```

## Recommended: use a Pipeline

The pipeline ensures that only the training data is used when performing `fit`
and the test data is used only for calculating the accuracy score:

```python
>>> from sklearn.pipeline import make_pipeline
>>> X_train, X_test, y_train, y_test = train_test_split(
...     X, y, random_state=42)
>>> pipeline = make_pipeline(SelectKBest(k=25),
...                          HistGradientBoostingClassifier(random_state=1))
>>> pipeline.fit(X_train, y_train)
Pipeline(steps=[('selectkbest', SelectKBest(k=25)),
                ('histgradientboostingclassifier',
                 HistGradientBoostingClassifier(random_state=1))])

>>> y_pred = pipeline.predict(X_test)
>>> accuracy_score(y_test, y_pred)
0.5
```

The pipeline can also be fed into a cross-validation function such as
`cross_val_score`:

```python
>>> from sklearn.model_selection import cross_val_score
>>> scores = cross_val_score(pipeline, X, y)
>>> print(f"Mean accuracy: {scores.mean():.2f}+/-{scores.std():.2f}")
Mean accuracy: 0.43+/-0.05
```

## Alternative: skrub DataOps

DataOps record every operation as a DAG. When you use `.skb.cross_validate()`
or `.skb.train_test_split()`, splitting happens at the right point
automatically — leakage is structurally impossible.

```python
>>> import skrub
>>> from sklearn.feature_selection import SelectKBest
>>> from sklearn.ensemble import HistGradientBoostingClassifier

>>> X = skrub.var("X", X)
>>> y = skrub.var("y", y)

>>> X_selected = X.skb.apply(SelectKBest(k=25), y=y)
>>> pred = X_selected.skb.apply(HistGradientBoostingClassifier(), y=y)

>>> pred.skb.cross_validate()  # splitting and fitting handled correctly
```

DataOps also work with skrub encoders for dirty categories:

```python
>>> X_encoded = X.skb.apply(skrub.MinHashEncoder(n_components=100))
>>> pred = X_encoded.skb.apply(HistGradientBoostingClassifier(), y=y)
```

For a quick baseline without manual setup, `tabular_pipeline()` wraps
`TableVectorizer` + estimator and prevents leakage in one call:

```python
>>> from skrub import tabular_pipeline
>>> pipeline = tabular_pipeline(HistGradientBoostingClassifier())
```
