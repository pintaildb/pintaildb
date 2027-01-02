# Models from XGBoost and LightGBM

`import_model(content)` turns a file that XGBoost or LightGBM saved into a model, and `predict(model, x)` uses it. The model is a value
like those of the other pages: it can be kept in a table, and needs neither Python nor the library.

In Python, save a model of XGBoost as JSON or UBJSON, and one of LightGBM as text:

```python
model.save_model("churn.ubj")  # XGBoost
model.save_model("churn.txt")  # LightGBM
```

`LGBMClassifier` and `LGBMRegressor` save with `model.booster_.save_model("churn.txt")`.

In SQL, read the file with `read_blob`, which also reads from S3 and over HTTP:

```sql,no-run
CREATE TABLE models AS
SELECT 'churn' AS name, import_model(content, ['stays', 'leaves']) AS model
FROM read_blob('churn.ubj');

SELECT id, predict(model, [age, income, visits]) AS risk
FROM customers, models
WHERE name = 'churn';
```

| Function | Result |
|---|---|
| `import_model(content)`, `import_model(content, classes)` | the model; `classes` names the classes, in the order of their numbers 0, 1, ... in training |
| `predict(model, x)` | the number; with two classes, the probability of the second |
| `predict_class(model, x)` | the most likely class, a text |
| `predict_proba(model, x)` | a map from each class to its probability |

- **Give the inputs in the order of training.** Another order gives wrong numbers and no error. `model.inputs` has the names
  of the inputs, if the file has them, or `f0`, `f1` (XGBoost) and `Column_0`, `Column_1` (LightGBM).
- `NULL` and NaN in `x` are missing values, and go the way that the library learned for them. LightGBM takes a missing value for
  0 in an input that had none in training. A list that is `NULL` gives `NULL`.
- The predictions are those of the library. XGBoost adds up numbers of 32 bits and PintailDB of 64, so the last of about seven
  digits can differ.
- Models for numbers, counts, ranking, and two or more classes can be imported. What can't be is an error that names the
  reason: splits by category, several numbers to predict, and objectives other than the usual ones.
- A model has at most 1000 inputs and 1000 classes.

## XGBoost

- If training stopped early, only the rounds up to the best one are used, as `XGBClassifier` and `XGBRegressor` do.
  `model.source` says how many.
- The booster has to be `gbtree`, not `dart` or `gblinear`.

## LightGBM

- Files of version 2.1 and later can be read. The boosters `gbdt`, `dart` and `rf` (random forest) all work.
- If training stopped early, `save_model` writes only the rounds up to the best one.
- Linear trees (`linear_tree`), `zero_as_missing`, `reg_sqrt`, and the objectives `multiclassova` and `cross_entropy_lambda`
  are not supported.

Version 0.4.4 reads only files of XGBoost; those of LightGBM come with a later version.
