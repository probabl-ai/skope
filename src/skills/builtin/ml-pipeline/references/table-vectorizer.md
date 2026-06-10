# TableVectorizer: automatic encoding for any DataFrame

`TableVectorizer` detects column types and applies appropriate encoders
automatically — no manual `ColumnTransformer` setup needed.

## How it works

1. Runs `Cleaner` internally (parses dtypes, casts numerics to `float32`)
2. Classifies each column by type and cardinality
3. Applies a default encoder per category:

| Column type | Default encoder |
|---|---|
| High-cardinality string (>40 unique) | `StringEncoder` |
| Low-cardinality string (≤40 unique) | `OneHotEncoder` |
| Numeric | Passthrough |
| Datetime | `DatetimeEncoder` |

The cardinality threshold is configurable via `cardinality_threshold`.

## Example

```python
from skrub import TableVectorizer

vec = TableVectorizer()
X_transformed = vec.fit_transform(df)
```

All string columns are encoded, datetimes are featurized, numerics pass
through — ready for any estimator.

## Customizing encoders

Override defaults by passing encoder instances:

```python
from skrub import TableVectorizer, MinHashEncoder

vec = TableVectorizer(high_cardinality=MinHashEncoder(n_components=100))
```

For column-specific overrides, use `specific_transformers` — those columns
bypass the automatic type detection entirely.

## Handling numeric strings

Columns like `["1", "2", "3"]` (IDs, zip codes) parse as numeric by default.
To treat them as categorical, convert before vectorizing:

```python
from skrub import ApplyToCols, ToCategorical

pipeline = make_pipeline(
    ApplyToCols(ToCategorical(), cols="zip_code"),
    TableVectorizer(),
)
```

## With DataOps

```python
import skrub

X = skrub.var("X", df)
X_vec = X.skb.apply(TableVectorizer())
```

## Recommended

- Use `TableVectorizer` as the default first step for heterogeneous DataFrames
- Prefer `tabular_pipeline()` when you also want an estimator attached (it
  wraps `TableVectorizer` + imputer + scaler + estimator automatically)
- Override `high_cardinality` encoder when you need specific behavior
  (`MinHashEncoder` for trees, `GapEncoder` for interpretability)
