# Interpreting the classification report

Get a per-class metric overview using skore's `summarize()` or sklearn's
`classification_report`.

## The skore way: summarize()

```python
from skore import evaluate

report = evaluate(pipe, X, y, splitter=0.2, pos_label=1)
report.metrics.summarize().frame()
```

This returns a DataFrame with all metrics (accuracy, precision, recall, ROC AUC,
log loss, etc.) in a single view. For cross-validation:

```python
cv_report = evaluate(pipe, X, y, splitter=5, pos_label=1)
cv_report.metrics.summarize().frame()  # aggregated across folds
```

## Underlying sklearn report

For detailed per-class breakdown:

```python
from sklearn.metrics import classification_report
print(classification_report(y_test, y_pred))
```

```
              precision    recall  f1-score   support

     class 0       0.85      0.90      0.87       200
     class 1       0.72      0.63      0.67        80

    accuracy                           0.82       280
   macro avg       0.79      0.77      0.77       280
weighted avg       0.81      0.82      0.81       280
```

### Key columns

- **Support**: number of true instances per class. Reveals class imbalance.
- **Precision/Recall/F1**: per-class performance.
- **Macro avg**: arithmetic mean of per-class metrics (treats all classes
  equally regardless of size).
- **Weighted avg**: weighted by support (accounts for class imbalance).

## What to look for

1. **Macro avg << weighted avg** -> minority class has worse metrics
2. **High precision, low recall** -> model is conservative (many missed positives)
3. **Low support** -> that class's metrics are unreliable (small sample)
4. **Accuracy ≈ weighted avg but >> macro avg** -> majority class dominates

## Recommended

- Start with `report.metrics.summarize().frame()` for a quick overview
- Use sklearn's `classification_report` when you need per-class detail
- Pay attention to the support column — spot class imbalances first
- If macro avg is significantly lower than weighted avg, the model is
  underperforming on minority classes
- Complement with `report.metrics.confusion_matrix().plot()` for error analysis
