# Classification metrics: precision, recall, and F1

Accuracy is misleading on imbalanced data. A model predicting "no disease" for
every patient achieves 99.9% accuracy when only 1 in 1,000 has the disease —
but catches zero cases.

## Precision vs recall

- **Precision**: of all positive predictions, how many are correct?
  `TP / (TP + FP)`
- **Recall**: of all actual positives, how many did the model find?
  `TP / (TP + FN)`

These two metrics are in tension:
- Selective model -> high precision, low recall
- Aggressive model -> high recall, low precision

## F1 score

F1 = harmonic mean of precision and recall. It penalizes imbalance heavily:

```python
>>> import numpy as np
>>> P, R = 0.99, 0.01
>>> harmonic = 2 * P * R / (P + R)  # 0.0198 — dragged down by low recall
>>> arithmetic = (P + R) / 2         # 0.50 — hides the problem
```

Precision, recall, and F1 are all equal when `FP = FN` (balanced off-diagonal
errors in the confusion matrix).

## Accessing metrics in skore

```python
from skore import evaluate

report = evaluate(pipe, X, y, splitter=0.2, pos_label=1)

report.metrics.precision()              # single value
report.metrics.recall()                 # single value
report.metrics.precision_recall().plot() # precision-recall curve
report.metrics.confusion_matrix().plot() # visual confusion matrix
report.metrics.summarize().frame()       # all metrics as DataFrame
```

## Wrong: optimizing accuracy on imbalanced data

```python
from sklearn.model_selection import GridSearchCV

# Accuracy hides poor minority-class performance
search = GridSearchCV(pipe, param_grid, scoring="accuracy")
```

## Right: use business-aligned metrics

```python
from sklearn.metrics import make_scorer
import numpy as np

# Custom gain matrix: FP costs 1, FN costs 2 (asymmetric)
def business_score(y_true, y_pred):
    tn = np.sum((y_true == 0) & (y_pred == 0))
    fp = np.sum((y_true == 0) & (y_pred == 1))
    fn = np.sum((y_true == 1) & (y_pred == 0))
    tp = np.sum((y_true == 1) & (y_pred == 1))
    return tp * 1 + tn * 1 - fp * 1 - fn * 2  # penalize missed positives more

scorer = make_scorer(business_score)
search = GridSearchCV(pipe, param_grid, scoring=scorer)
```

## Recommended

- Use F1 or precision/recall when classes are imbalanced
- Access metrics via `report.metrics` in skore — no need to manually compute
- If you can assign monetary/business value to outcomes, build a custom gain
  matrix and use it as your scoring function
- The optimal hyperparameters for accuracy often differ from those optimizing
  a business metric
- See `classification-report.md` for interpreting per-class breakdowns
