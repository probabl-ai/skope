# Semi-supervised learning with LabelPropagation

When labeled data is scarce but unlabeled data has strong geometric structure,
`LabelPropagation` propagates labels through a k-NN graph.

## How it works

1. Build a k-NN graph over **all** data (labeled + unlabeled)
2. Construct a transition matrix for random walks on the graph
3. Starting from labeled points, "propagate" labels by multiplying one-hot
   indicators by the transition matrix repeatedly
4. Labels spread along graph-connected components

This is a Markov chain: the long-run distribution from a labeled node converges
to uniform over its connected component.

## Wrong

Standard supervised learning with very few labels:

```python
from sklearn.ensemble import HistGradientBoostingClassifier

# With only ~20 labeled samples out of 1000, HGBT predicts all one class
model = HistGradientBoostingClassifier()
model.fit(X_labeled, y_labeled)  # default min_samples_leaf=20 too large
```

Even reducing `min_samples_leaf` or using `KNeighborsClassifier` overfits to
sparse labels without leveraging the unlabeled data's structure.

## Right

```python
from sklearn.semi_supervised import LabelPropagation
import numpy as np

# Mark unlabeled samples with -1
y_all = np.full(len(X_all), -1)  # all unlabeled
y_all[labeled_indices] = y_labeled  # set known labels

model = LabelPropagation()
model.fit(X_all, y_all)  # uses both labeled and unlabeled data
```

## When it works / fails

Works when clusters are **geometrically separated** (few labels, strong
boundaries, disconnected k-NN components). Fails when clusters touch or
overlap — the graph connects across boundaries and propagation degrades.
With sufficient labels, supervised methods regain advantage.

## Recommended

- Try `LabelPropagation` when you have few labels (<50) but thousands of
  unlabeled points with clear geometric structure
- For dirty categorical features, encode with skrub's `MinHashEncoder` first —
  `LabelPropagation` needs dense numerical input for k-NN distance computation
- Not a silver bullet — test whether your data has well-separated clusters
  before committing
- Compare against `KNeighborsClassifier` and `HistGradientBoostingClassifier`
  with reduced `min_samples_leaf` as baselines
