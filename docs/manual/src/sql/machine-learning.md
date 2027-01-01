# Machine learning

PintailDB fits models, predicts with them and judges the predictions, all in SQL.

A model is fitted by an aggregate function, which takes the value to learn and a list of inputs: `linear_regression(y, x)`. The model is an
ordinary value that a table can keep, and a second function predicts with it: `linear_predict(model, x)`. With `GROUP BY` there is a model
for each group. [Linear regression](ml/linear-regression.md) walks through fitting, predicting and judging a model,
and the [complete tutorial](../blog/machine-learning-tutorial.md) goes from a raw table to a list of customers to call.

| To | Use |
|---|---|
| predict a number | [Linear regression](ml/linear-regression.md) (with ridge), or the `_regression` forms of the tree models |
| tell classes apart | [Logistic regression](ml/logistic-regression.md), [Naive Bayes](ml/naive-bayes.md), [Linear discriminant analysis](ml/lda.md) |
| find effects that a straight line can't | [Decision trees](ml/decision-tree.md), [Random forests](ml/random-forest.md), [Gradient boosting](ml/gradient-boosting.md) |
| use a model trained in Python | [Models from XGBoost and LightGBM](ml/import-model.md) |
| find groups of rows, without a label | [k-means clustering](ml/kmeans.md) |
| turn many inputs into a few | [Principal component analysis](ml/pca.md) |

[Preparing inputs](ml/preparation.md) has splitting rows into a part to fit on and a part to judge on, one-hot coding and scaling.
[Metrics](ml/metrics.md) judge how good the predictions are.
