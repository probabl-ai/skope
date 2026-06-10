# Monotonic constraints in HistGradientBoosting

Monotonic constraints force features to have consistently increasing or
decreasing effect on predictions — injecting domain knowledge and preventing
nonsensical behavior (e.g., survival probability increasing with age).

## Wrong

Unconstrained model produces nonsensical feature-outcome relationships:

```python
from sklearn.ensemble import HistGradientBoostingClassifier
from sklearn.compose import ColumnTransformer
from sklearn.preprocessing import OneHotEncoder
from sklearn.pipeline import make_pipeline

preprocessor = ColumnTransformer([
    ("cat", OneHotEncoder(), ["smoker"]),
    ("num", "passthrough", ["age"]),
])

model = make_pipeline(
    preprocessor,
    HistGradientBoostingClassifier(),
)
model.fit(X_train, y_train)
# Predicted survival probability jumps up and down across ages
```

## Right

Set `monotonic_cst` with per-column constraints:

```python
model = make_pipeline(
    preprocessor,
    HistGradientBoostingClassifier(
        monotonic_cst=[0, 0, -1],  # 0=unconstrained (one-hot cols), -1=decreasing (age)
    ),
)
model.fit(X_train, y_train)
# Survival smoothly decreases with age — matches domain knowledge
```

## Constraint values

- `1`: feature must have monotonically **increasing** effect on prediction
- `-1`: feature must have monotonically **decreasing** effect
- `0`: no constraint (default)

The constraint list must match the number of input columns after preprocessing.

When using skrub's `MinHashEncoder` for dirty categorical features, the
`n_components` parameter determines how many columns it adds. Set those
positions to `0` (unconstrained) in the constraint list and apply constraints
only to the numerical features you understand.

## Recommended

- Use monotonic constraints when you have clear domain knowledge about
  feature-outcome direction (e.g., price increases with size, survival
  decreases with age)
- Prevents nonsensical predictions in production
- Straightforward to use: pass a list matching input column count
- Especially valuable for stakeholder trust — constrained predictions are
  explainable and consistent
