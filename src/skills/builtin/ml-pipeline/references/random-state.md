# Controlling randomness

Estimators and CV splitters use the `random_state` parameter to control
randomness. How you pass it — integer vs `RandomState` instance — has subtle
but significant consequences.

> **Recommendation summary:**
>
> For optimal robustness of cross-validation (CV) results, pass `RandomState`
> instances when creating estimators, or leave `random_state` to `None`.
> Passing integers to CV splitters is usually the safest option and is
> preferable. For both estimators and splitters, passing an integer vs passing
> an instance (or `None`) leads to subtle but significant differences,
> especially for CV procedures.
>
> For reproducible results across executions, remove any use of
> `random_state=None`.

## Integer vs RandomState instance: the core rule

The `random_state` parameter determines whether multiple calls to `fit` (for
estimators) or to `split` (for CV splitters) will produce the same results:

- **Integer**: calling `fit` or `split` multiple times always yields the same
  results. The RNG is reset to its original state at the beginning of each
  call.
- **`None` or `RandomState` instance**: `fit` and `split` will yield different
  results each time they are called. The RNG is consumed (mutated) on each
  call.

## Common pitfalls

### Pitfall 1: Integer on estimators → same RNG across all CV folds

```python
>>> from sklearn.ensemble import RandomForestClassifier
>>> from sklearn.datasets import make_classification
>>> from sklearn.model_selection import cross_val_score
>>> import numpy as np

>>> X, y = make_classification(random_state=0)

>>> # Integer: every fold uses the same RNG (same feature subset)
>>> rf_123 = RandomForestClassifier(random_state=123)
>>> cross_val_score(rf_123, X, y)
array([0.85, 0.95, 0.95, 0.9 , 0.9 ])

>>> # Instance: each fold uses a different RNG (more robust)
>>> rf_inst = RandomForestClassifier(random_state=np.random.RandomState(0))
>>> cross_val_score(rf_inst, X, y)
array([0.9 , 0.95, 0.95, 0.9 , 0.9 ])
```

**Recommendation**: pass a `RandomState` instance (or `None`) to estimators
so the RNG varies per fold.

### Pitfall 2: RandomState instance on CV splitter → different splits per call

When comparing two estimators using the same `KFold` instance with a
`RandomState`, each call to `cross_val_score` produces **different splits**:

```python
>>> rng = np.random.RandomState(0)
>>> X, y = make_classification(random_state=rng)
>>> cv = KFold(shuffle=True, random_state=rng)

>>> for est in (LinearDiscriminantAnalysis(), GaussianNB()):
...     print(cross_val_score(est, X, y, cv=cv))
[0.8  0.75 0.75 0.7  0.85]
[0.85 0.95 0.95 0.85 0.95]
```

Fold-to-fold comparison is invalid here — the splits differ for each estimator.

**Fix**: pass an integer to the CV splitter: `KFold(shuffle=True, random_state=0)`.

### Pitfall 3: Cloning with RandomState instances

When `clone` is called on an estimator with a `RandomState` instance
(e.g. inside `GridSearchCV`, `StackingClassifier`), the clone shares the same
RNG object. Calling `fit` on one will consume the other's RNG.

> **Warning:** Most meta-estimators call `clone` internally —
> `GridSearchCV`, `StackingClassifier`, `CalibratedClassifierCV`, etc.

## Recommendations

### Reproducible results across executions

Declare a single `rng` variable and pass it to all objects:

```python
>>> rng = np.random.RandomState(0)
>>> X, y = make_classification(random_state=rng)
>>> rf = RandomForestClassifier(random_state=rng)
>>> X_train, X_test, y_train, y_test = train_test_split(X, y, random_state=rng)
>>> rf.fit(X_train, y_train).score(X_test, y_test)
0.84
```

### Robust cross-validation

- **Estimators**: pass `RandomState` instance or `None` → different RNG per fold
- **CV splitters**: pass integer → same splits every time → valid fold comparison
