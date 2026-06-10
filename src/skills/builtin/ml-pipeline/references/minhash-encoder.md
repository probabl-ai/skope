# MinHashEncoder: dense encoding for tree models

`MinHashEncoder` from skrub produces **dense** representations of dirty
categories, making it ideal for tree-based models like
`HistGradientBoostingClassifier` which don't work well with high-dimensional
sparse input.

## How it works

1. Tokenize each text value (e.g., job title)
2. Apply multiple independent hash functions to each token
3. For each hash function, keep the **minimum** hash value across all tokens
4. The vector of minimum values (one per hash function) is the encoding

This produces a dense vector with `n_components` dimensions.

## Why it works for trees

The minimum-hash property creates **linearly separable features along
axis-aligned cuts** — exactly what tree algorithms exploit:

- Titles sharing tokens tend to produce the same minimum hash values
- Unique tokens produce different minimums → separable
- More hash functions (higher `n_components`) → better separability

## Example

```python
from skrub import MinHashEncoder
from sklearn.ensemble import HistGradientBoostingClassifier
from sklearn.pipeline import make_pipeline

pipe = make_pipeline(
    MinHashEncoder(n_components=100),
    HistGradientBoostingClassifier(),
)
pipe.fit(X_train, y_train)
```

## Key properties

- **Stateless**: no vocabulary to learn during fitting — works for online/
  streaming scenarios
- **Lightweight**: much faster than `GapEncoder` (no matrix factorization)
- **`n_components`**: important hyperparameter. Default may be too low — try
  tuning via cross-validation (scores improve increasing from default to ~100)

## Mathematical property

For composite titles like "Senior Supply Engineer", the minimum hash of the
full set is ≤ the minimum of any subset. This means composite titles land
inside the bounding region defined by their constituent tokens.

## With DataOps

Use selectors to apply `MinHashEncoder` only to string columns, leaving
numeric columns untouched:

```python
import skrub
import skrub.selectors as s

X = skrub.var("X", X_train)
y = skrub.var("y", y_train)

X_enc = X.skb.apply(MinHashEncoder(n_components=100), cols=s.string())
pred = X_enc.skb.apply(HistGradientBoostingClassifier(), y=y)

pred.skb.cross_validate()
```

Selectors like `s.string()`, `s.cardinality_below(40)`, and `s.glob("*_name")`
control which columns get encoded. Unselected columns pass through unchanged.

## Recommended

- Pair `MinHashEncoder` with tree-based models for best results
- Tune `n_components` via cross-validation (start with 100)
- Prefer over `GapEncoder` when interpretability is not needed and speed matters
- Prefer over `CountVectorizer` when you need dense output for tree models
