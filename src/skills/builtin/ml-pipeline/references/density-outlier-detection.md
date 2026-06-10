# KernelDensity for outlier detection at inference

`KernelDensity` estimates the probability density of your training data. At
inference time, new points with low density scores are flagged as
out-of-distribution — preventing the model from making predictions on inputs
far from anything it was trained on.

## How it works

Each training point gets a kernel centered on it; overlapping kernels form a
smooth density estimate. Key parameters: `kernel` (shape — `"gaussian"` is the
default) and `bandwidth` (smoothness vs locality).

## Production pattern

```python
from sklearn.neighbors import KernelDensity
import numpy as np

# Train density estimator alongside your ML model
kde = KernelDensity(kernel="gaussian", bandwidth=0.5)
kde.fit(X_train)

# At inference time: score new inputs
log_density = kde.score_samples(X_new)

# Flag low-density inputs as outliers
threshold = np.percentile(kde.score_samples(X_train), 5)  # 5th percentile
is_outlier = log_density < threshold

# Route outliers to human review instead of ML prediction
predictions = np.where(is_outlier, HUMAN_REVIEW, model.predict(X_new))
```

## Recommended

- Use `KernelDensity` as a production inference gate to prevent predictions on
  out-of-distribution inputs
- For dirty categorical features, preprocess with skrub's `MinHashEncoder` or
  `GapEncoder` before fitting `KernelDensity` — it requires dense numerical input
- Set the outlier threshold based on training data density percentiles
- Gaussian kernel with bandwidth tuned via grid search on validation data is a
  safe starting point
- This pattern is especially valuable in safety-critical applications where
  wrong predictions are costly
