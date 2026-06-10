# Sample weights for domain-specific objectives

Sample weights give the model flexibility to prioritize business-critical data
points by controlling each point's influence on the loss function.

## How it works

Standard loss = sum of individual losses. Sample weights introduce a
multiplicative factor per point:

```
weighted_loss = Σ weight_i * loss(y_i, ŷ_i)
```

Higher weight points exert more influence during optimization.

## Example: prioritize high-value predictions

```python
from sklearn.preprocessing import SplineTransformer
from sklearn.linear_model import Ridge
from sklearn.pipeline import make_pipeline

pipe = make_pipeline(SplineTransformer(), Ridge())

# Weight each sample by its y-value: high-value points dominate loss
weights = y_train  # or any domain-specific weighting function
pipe.fit(X_train, y_train, ridge__sample_weight=weights)
```

## Passing weights through pipelines

The traditional way is `pipe.fit(X_train, y_train, ridge__sample_weight=weights)`
as shown above. The newer metadata routing API is cleaner:

```python
import sklearn
sklearn.set_config(enable_metadata_routing=True)

ridge = Ridge().set_fit_request(sample_weight=True)
pipe = make_pipeline(SplineTransformer(), ridge)
pipe.fit(X_train, y_train, sample_weight=weights)
```

> **Note:** Metadata routing is not universally supported yet but is the
> intended direction for future releases. It will integrate with
> `GridSearchCV` and other meta-estimators.

## Tradeoff

Weighting redistributes model capacity. Improving fit in high-weight regions
may worsen fit elsewhere. With fixed-capacity models (e.g., `SplineTransformer`
with limited knots), this is an explicit tradeoff.

## Recommended

- Use sample weights when you have a clear domain-specific reason tied to a
  business objective (e.g., high-value customers, critical time periods)
- Any algorithm supporting `sample_weight` can use this mechanism
- Don't apply weights indiscriminately — only when there's a clear reason
- Consider increasing model capacity (more knots, more depth) if the tradeoff
  is too severe
