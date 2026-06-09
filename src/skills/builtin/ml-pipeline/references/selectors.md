# Skrub selectors: column selection rules

Selectors define which columns a transformer applies to. They compose with
set operators and evaluate lazily — useful in DataOps where the DataFrame
isn't available yet.

## Basic selectors

```python
import skrub.selectors as s

s.all()                    # every column
s.numeric()                # numeric dtype
s.string()                 # string/object dtype
s.categorical()            # pandas Categorical
s.cols("price", "qty")     # specific columns by name
s.glob("*_mm")             # pattern matching on names
s.cardinality_below(10)    # ≤10 unique values
s.has_nulls()              # columns with any missing values
```

## Combining selectors

Selectors support set operators:

```python
s.all() - s.cols("id")             # everything except "id"
s.string() - s.cardinality_below(5)  # high-cardinality strings only
s.numeric() | s.cols("target")     # numeric columns plus "target"
s.glob("*_mm") & s.numeric()      # numeric columns matching pattern
~s.string()                        # everything that's not a string
```

## Using selectors

**With `ApplyToCols`** (sklearn Pipeline context):

```python
from skrub import ApplyToCols, MinHashEncoder
from sklearn.preprocessing import StandardScaler

# Different transforms for different columns
encode = ApplyToCols(MinHashEncoder(), cols=s.string())
scale = ApplyToCols(StandardScaler(), cols=s.numeric())
pipe = make_pipeline(encode, scale, estimator)
```

**With DataOps** (`.skb.apply` context):

```python
import skrub

X = skrub.var("X", df)
X_enc = X.skb.apply(MinHashEncoder(), cols=s.string())
X_scaled = X_enc.skb.apply(StandardScaler(), cols=s.numeric())
```

Unselected columns pass through unchanged in both cases.

## Inspecting selections

```python
selector = s.string() - s.cardinality_below(5)
selector.expand(df)        # → list of matching column names
selector.expand_index(df)  # → list of matching column indices
```

## Recommended

- Use selectors instead of hardcoding column names — they adapt when columns
  change
- Combine with `ApplyToCols` in Pipelines or `.skb.apply(..., cols=)` in
  DataOps for column-specific encoding
- `s.string() - s.cardinality_below(N)` is the standard pattern for
  identifying dirty categories that need `MinHashEncoder` or `GapEncoder`
