# Dirty categories: treating categories as text

Dirty categories are categorical columns with overlapping text vocabulary,
typos, and too many unique values for one-hot encoding. Examples: job titles
("Master Police Officer", "Medical Doctor III"), product names, addresses.

## The problem

One-hot encoding treats each unique value as completely independent. "Senior
Software Engineer" and "Junior Software Engineer" get orthogonal sparse vectors
with zero similarity — despite sharing two words.

## Solution: character n-grams

Treat dirty categories as text using `CountVectorizer` with character n-grams:

```python
from sklearn.feature_extraction.text import CountVectorizer

# Character n-grams (bigrams through 4-grams) with word boundaries
vec = CountVectorizer(analyzer="char_wb", ngram_range=(2, 4))
X_encoded = vec.fit_transform(titles)
```

This creates features from character subsequences instead of whole words:

- One feature per unique n-gram (not per unique title)
- Similar titles produce similar sparse vectors (shared n-grams)
- Robust to typos: "engineer" and "engineere" share nearly all trigrams,
  with only one extra token difference

## Preprocessing: deduplicate first

Before encoding, skrub's `deduplicate()` can merge typo variants into canonical
forms. It clusters similar strings using n-gram distances and picks the most
frequent spelling per cluster:

```python
from skrub import deduplicate

# "Python developer", "Pyhton developer", "python developper" → one canonical form
clean_titles = deduplicate(titles)
```

This reduces noise before any encoder sees the data.

## Limitation

Character n-grams cannot capture semantic meaning. "Senior Software Architect"
and "Senior Building Architect" are numerically close but refer to different
domains. Context and meaning are not encoded by raw character overlap.

This motivates more advanced encoders: `MinHashEncoder` (dense, stateless) and
`GapEncoder` (topic-based, interpretable). The downstream model matters:
`MinHashEncoder` pairs best with tree models like `HistGradientBoostingClassifier`,
while `GapEncoder` works well with linear models like `Ridge`.
