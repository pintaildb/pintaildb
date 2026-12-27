# Models from XGBoost

`import_model(content)` turns a file that XGBoost saved into a model, and `predict(model, x)` uses it. The model is a value
like those of the other pages: it can be kept in a table, and needs neither Python nor XGBoost.

In Python, save the model as JSON or UBJSON:

```python
model.save_model("churn.ubj")
```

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
  of the inputs, if the file has them, or `f0`, `f1` and so on.
- `NULL` and NaN in `x` are missing values, and go the way that XGBoost learned for them. A list that is `NULL` gives `NULL`.
- The predictions are those of XGBoost. XGBoost adds up numbers of 32 bits and PintailDB of 64, so the last of about seven
  digits can differ.
- If training stopped early, only the rounds up to the best one are used, as `XGBClassifier` and `XGBRegressor` do.
  `model.source` says how many.
- Trees (`gbtree`) for numbers, counts, ranking, and two or more classes can be imported. Other models give an error that
  names the reason: the boosters `dart` and `gblinear`, splits by category, several numbers to predict, and other objectives.
- A model has at most 1000 inputs and 1000 classes.
