# HashingVectorizer: memory-efficient text encoding

`HashingVectorizer` from scikit-learn applies hash functions to tokens and maps
them to a fixed-size feature space. Useful when the vocabulary is too large to
fit in memory or when you need stateless, online encoding.

## How it works

1. Tokenize text into words (or n-grams)
2. Hash each token to get an integer
3. Apply modulo against the specified feature count → fixed-size array slot
4. Count occurrences per slot

The output width is specified upfront — no vocabulary learning needed.

## Tradeoff: memory vs collisions

Different tokens can map to the same slot (hash collision). Fewer features →
more collisions → worse representation quality.

```python
from sklearn.feature_extraction.text import HashingVectorizer

# ~13K features: ~78% accuracy on 20 Newsgroups
vec = HashingVectorizer(n_features=2**14)

# vs CountVectorizer with ~130K features: ~88% accuracy
# Hashing achieves reasonable performance at ~1/10 memory cost
```

## Key properties

- **Stateless**: no `fit` needed — each row processed independently
- **Online learning compatible**: can process streaming data
- **Memory bounded**: output size fixed by `n_features` parameter
- **Sparse output**: works with models that accept sparse input

## When to use

- `CountVectorizer` is the default first choice for text featurization
- `HashingVectorizer` is the alternative when memory is constrained or
  stateless/online encoding is needed
- Performance improves rapidly from a few hundred to a few thousand features,
  then gains are marginal — find the practical sweet spot
