# The optimizer's curse

The more hyperparameter combinations you try, the more likely one got lucky
with the random seed. Any uncontrolled randomness — `random_state`, shuffling,
fold assignment — combined with a large search grid produces spuriously high
"best" scores.

## Wrong

Running 1,000 `RandomForestClassifier` configurations varying only
`random_state` on a credit card fraud dataset shows 10%+ F1 spread purely
from noise — no hyperparameter was actually tuned:

```python
from sklearn.ensemble import RandomForestClassifier
from sklearn.model_selection import cross_val_score
import numpy as np

scores = []
for seed in range(1000):
    rf = RandomForestClassifier(random_state=seed)
    score = cross_val_score(rf, X, y, scoring="f1", cv=5).mean()
    scores.append(score)

print(f"Best F1: {max(scores):.3f}")   # misleadingly high
print(f"Worst F1: {min(scores):.3f}")  # misleadingly low
print(f"Spread: {max(scores) - min(scores):.3f}")  # 10%+ from noise alone
```

The "best" random_state is not a better model — it just got lucky with the
random feature subset selection across folds.

## Right

Fix `random_state` during experiments and visualize per-parameter score
distributions instead of trusting a single "best" result:

```python
from sklearn.ensemble import RandomForestClassifier
from sklearn.model_selection import cross_val_score
import numpy as np

# Fix random_state to isolate the effect of actual hyperparameters
results = []
for n_estimators in [50, 100, 200, 500]:
    for max_depth in [3, 5, 10, None]:
        rf = RandomForestClassifier(
            n_estimators=n_estimators,
            max_depth=max_depth,
            random_state=42,  # fixed — isolates hyperparameter effect
        )
        score = cross_val_score(rf, X, y, scoring="f1", cv=5).mean()
        results.append({"n_estimators": n_estimators, "max_depth": max_depth, "f1": score})

# Visualize: plot score vs each hyperparameter to see real trends
```

## Recommended

1. **Always fix `random_state`** during hyperparameter searches to isolate
   the effect of the parameters you are actually tuning.
2. **Visualize per-parameter effects** — plot score against each
   hyperparameter individually to see whether trends are real or noise.
3. **Be skeptical of large grid searches** — the larger the search space,
   the more noise inflates the reported best score.
4. **Use nested cross-validation** when reporting final model performance
   to avoid optimistic bias from the search itself.
