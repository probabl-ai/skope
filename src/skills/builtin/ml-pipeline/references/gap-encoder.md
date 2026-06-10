# GapEncoder: interpretable topic-based encoding

`GapEncoder` from skrub produces **interpretable dense representations** by
discovering latent topics in dirty categories via sparse Bayesian matrix
factorization.

## How it works

1. Build a sparse count matrix X from text (via character n-grams internally)
2. Factorize X ≈ A × B where the inner dimension = `n_components`
3. Enforce sparsity via Gamma-Poisson priors ("Ga" + "P" = GaP)
4. Matrix B maps topics to character n-grams (learned during `fit`)
5. Matrix A maps each row to active topics (computed during `transform`)

The sparsity prior ensures most entries are zero, creating a natural clustering
effect: each column in the output corresponds to a discovered topic.

## Why it's interpretable

Unlike PCA (dense, uninterpretable) or MinHash (hash-based, opaque), GapEncoder
topics have meaningful labels:

```python
from skrub import GapEncoder

enc = GapEncoder(n_components=10)
enc.fit(titles)

# Each component corresponds to a coherent topic
# e.g., component 3 activates for "technology", "technician", "mechanic"
```

The output matrix is visibly sparse: most entries zero, only 1-2 topics activate
per profession.

## Tradeoff vs MinHashEncoder

| | GapEncoder | MinHashEncoder |
|---|---|---|
| Speed | Slower (matrix factorization) | Fast (hash computation) |
| Interpretability | High (topic labels) | Low (hash values) |
| Statefulness | Stateful (learns topics) | Stateless |
| Best for | Analysis, explanation | Production, tree models |

## Example

```python
from skrub import GapEncoder
from sklearn.linear_model import Ridge
from sklearn.pipeline import make_pipeline

pipe = make_pipeline(
    GapEncoder(n_components=10),
    Ridge(),
)
pipe.fit(X_train, y_train)
```

## With DataOps

Apply `GapEncoder` to specific columns using selectors, then feed into a
linear model:

```python
import skrub
import skrub.selectors as s
from sklearn.linear_model import Ridge

X = skrub.var("X", X_train)
y = skrub.var("y", y_train)

X_enc = X.skb.apply(GapEncoder(n_components=10), cols=s.string())
pred = X_enc.skb.apply(Ridge(), y=y)

learner = pred.skb.make_learner()
```

## Recommended

- Use when you need to understand **what** the encoder learned (topic analysis)
- Prefer `MinHashEncoder` when speed matters and interpretability doesn't
- Both produce dense output suitable for any downstream model
- `n_components` controls the number of discovered topics
- For the downstream linear model, prefer `Ridge` over `LinearRegression` —
  regularization improves generalization, especially with many topic components
