# Makes the files of this folder with the installed version of XGBoost: `python make.py FOLDER`. For each model there is its file,
# and in VERSION.csv for each of some rows what XGBoost predicts, in 32 bits. Most rows lie at a threshold or right beside it.
import csv
import json
import os
import sys

import numpy as np
import xgboost as xgb

folder = sys.argv[1]
version = xgb.__version__
random = np.random.RandomState(0)
X = random.rand(400, 3) * 10 - 2
X[random.rand(400) < 0.1, 1] = np.nan
number = np.where(np.isnan(X[:, 1]), 3, X[:, 1]) + np.abs(X[:, 0]) ** 1.5 + 3
two = (number > np.quantile(number, 0.7)).astype(int)
three = np.digitize(number, np.quantile(number, [0.3, 0.7]))

cases = [
    ("squarederror", "reg:squarederror", number, {}),
    ("logistic", "binary:logistic", two, {}),
    ("softprob", "multi:softprob", three, {"num_class": 3}),
    ("softmax", "multi:softmax", three, {"num_class": 3}),
    ("poisson", "count:poisson", number, {}),
    ("gamma", "reg:gamma", number, {}),
    ("tweedie", "reg:tweedie", number, {}),
    ("logitraw", "binary:logitraw", two, {}),
    ("share", "reg:logistic", two * 0.5 + 0.2, {}),
    ("base", "binary:logistic", two, {"base_score": 0.2}),
    ("forest", "multi:softprob", three, {"num_class": 3, "num_parallel_tree": 2, "subsample": 0.8}),
    ("stopped", "reg:squarederror", number, {"eta": 1.0}),
]
rows = []
for name, objective, label, more in cases:
    parameters = {"objective": objective, "max_depth": 3, "nthread": 1, "seed": 1, **more}
    if name == "stopped":
        train, test = xgb.DMatrix(X[:200], label[:200]), xgb.DMatrix(X[200:], label[200:])
        model = xgb.train(parameters, train, 60, [(test, "test")], early_stopping_rounds=3, verbose_eval=False)
        assert model.best_iteration + 1 < model.num_boosted_rounds()
        rounds = {"iteration_range": (0, model.best_iteration + 1)}
    else:
        names = ["a", "b", "the c"] if name == "logistic" else None
        model = xgb.train(parameters, xgb.DMatrix(X, label, feature_names=names), 4)
        rounds = {}
    for ending in ["json", "ubj"]:
        model.save_model(os.path.join(folder, f"{version}_{name}.{ending}"))
    with open(os.path.join(folder, f"{version}_{name}.json")) as file:
        trees = json.load(file)["learner"]["gradient_booster"]["model"]["trees"]
    asked = [row for row in X[:40]] + [np.array([np.nan] * 3)]
    for tree in trees:
        for left, column, threshold in zip(tree["left_children"], tree["split_indices"], tree["split_conditions"]):
            for step in [-1e-7, 0, 1e-9] if left != -1 else []:
                row = X[random.randint(400)].copy()
                row[column] = threshold + step
                asked.append(row)
    asked = np.array(asked[:41] + [asked[at] for at in random.permutation(range(41, len(asked)))[:80]])
    answers = model.predict(xgb.DMatrix(asked, feature_names=model.feature_names), **rounds)
    for row, answer in zip(asked, answers.reshape(len(asked), -1)):
        x = ", ".join("NULL" if np.isnan(value) else repr(float(value)) for value in row)
        rows.append([name, f"[{x}]", "[" + ", ".join(repr(float(value)) for value in answer) + "]"])

with open(os.path.join(folder, f"{version}.csv"), "w", newline="") as file:
    csv.writer(file, lineterminator="\n").writerows([["model", "x", "answer"], *rows])

# what can't be imported
if version.startswith("3.4"):
    for name, parameters in {
        "linear": {"booster": "gblinear", "objective": "reg:squarederror"},
        "dart": {"booster": "dart", "rate_drop": 0.5, "one_drop": 1, "objective": "reg:squarederror"},
        "hinge": {"objective": "binary:hinge"},
        "vectors": {"objective": "multi:softprob", "num_class": 3, "multi_strategy": "multi_output_tree"},
    }.items():
        label = {"hinge": two, "vectors": three}.get(name, number)
        model = xgb.train({"nthread": 1, "max_depth": 2, **parameters}, xgb.DMatrix(X, label), 2)
        model.save_model(os.path.join(folder, f"refused_{name}.json"))
    codes = np.digitize(X[:, :1], [0, 2, 4, 6])
    data = xgb.DMatrix(codes, number, feature_types=["c"], enable_categorical=True)
    model = xgb.train({"nthread": 1, "max_depth": 2, "max_cat_to_onehot": 1}, data, 2)
    model.save_model(os.path.join(folder, "refused_categories.json"))
