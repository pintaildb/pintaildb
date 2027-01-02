# Makes the files of this folder with the installed version of LightGBM: `python make.py FOLDER`. For each model there is its
# file, and in VERSION.csv for each of some rows what LightGBM predicts. Most rows lie at a threshold or right beside it.
import csv
import json
import os
import sys

import lightgbm as lgb
import numpy as np

folder = sys.argv[1]
version = lgb.__version__
random = np.random.RandomState(0)
X = random.rand(400, 3) * 10 - 2
# missing values in training only in the second column: in the others, LightGBM takes one for 0
X[random.rand(400) < 0.1, 1] = np.nan
number = np.where(np.isnan(X[:, 1]), 3, X[:, 1]) + np.abs(X[:, 0]) ** 1.5 + 3
two = (number > np.quantile(number, 0.7)).astype(int)
three = np.digitize(number, np.quantile(number, [0.3, 0.7]))
share = two * 0.5 + 0.2
forest = {"boosting": "rf", "bagging_fraction": 0.6, "bagging_freq": 1}

cases = [
    ("regression", "regression", number, {}),
    ("l1", "regression_l1", number, {}),
    ("huber", "huber", number, {}),
    ("quantile", "quantile", number, {"alpha": 0.8}),
    ("binary", "binary", two, {}),
    ("sigmoid", "binary", two, {"sigmoid": 1.7}),
    ("multiclass", "multiclass", three, {"num_class": 3}),
    ("poisson", "poisson", number, {}),
    ("gamma", "gamma", number, {}),
    ("tweedie", "tweedie", number, {}),
    ("share", "xentropy", share, {}),
    ("dart", "regression", number, {"boosting": "dart", "drop_rate": 0.5, "skip_drop": 0.0}),
    ("forest", "regression", number, forest),
    ("forest_classes", "multiclass", three, {"num_class": 3, **forest}),
    ("constant", "regression", number, {"min_data_in_leaf": 300}),
    ("stopped", "regression", number, {"learning_rate": 1.0}),
]
quiet = {"verbosity": -1, "num_threads": 1, "seed": 1, "deterministic": True}


def thresholds(path):
    """The input and the threshold of each split in a file."""
    found, inputs = [], []
    with open(path) as file:
        for line in file:
            key, _, values = line.rstrip("\n").partition("=")
            if key == "split_feature":
                inputs = [int(value) for value in values.split()]
            elif key == "threshold":
                found.extend(zip(inputs, map(float, values.split())))
    return found


rows = []
for name, objective, label, more in cases:
    parameters = {"objective": objective, "num_leaves": 6, "min_data_in_leaf": 5, **quiet, **more}
    names = ["a", "b", "the_c"] if name == "binary" else "auto"
    if name == "stopped":
        train = lgb.Dataset(X[:200], label[:200])
        stop = {"callbacks": [lgb.early_stopping(3, verbose=False)]} if hasattr(lgb, "early_stopping") else {}
        stop = stop if int(version.split(".")[0]) >= 4 else {"early_stopping_rounds": 3, "verbose_eval": False}
        model = lgb.train(parameters, train, 60, valid_sets=[lgb.Dataset(X[200:], label[200:], reference=train)], **stop)
        # (some versions drop the trees after the best one at once, others when the file is written)
        assert 0 < model.best_iteration < 60, model.best_iteration
    else:
        model = lgb.train(parameters, lgb.Dataset(X, label, feature_name=names), 4)
    path = os.path.join(folder, f"{version}_{name}.txt")
    model.save_model(path)
    asked = [row for row in X[:40]] + [np.array([np.nan] * 3)]
    for column in range(3):
        row = X[column].copy()
        row[column] = np.nan
        asked.append(row)
    beside = []
    for column, threshold in thresholds(path):
        for value in [np.nextafter(threshold, -np.inf), threshold, np.nextafter(threshold, np.inf)]:
            row = X[random.randint(400)].copy()
            row[column] = value
            beside.append(row)
    asked = np.array(asked + [beside[at] for at in random.permutation(len(beside))[:80]])
    # (from the file, as rounding when it is written would count as well)
    answers = lgb.Booster(model_file=path).predict(asked)
    for row, answer in zip(asked, answers.reshape(len(asked), -1)):
        x = ", ".join("NULL" if np.isnan(value) else repr(float(value)) for value in row)
        rows.append([name, f"[{x}]", "[" + ", ".join(repr(float(value)) for value in answer) + "]"])

with open(os.path.join(folder, f"{version}.csv"), "w", newline="") as file:
    csv.writer(file, lineterminator="\n").writerows([["model", "x", "answer"], *rows])

# what can't be imported
if version.startswith("4.7"):
    zeros = np.where(random.rand(*X.shape) < 0.3, 0, X)
    codes = np.digitize(X[:, :1], [0, 2, 4, 6])
    for name, data, label, parameters in [
        ("linear", X, number, {"objective": "regression", "linear_tree": True}),
        ("zeros", zeros, number, {"objective": "regression", "zero_as_missing": True}),
        ("sqrt", X, number, {"objective": "regression", "reg_sqrt": True}),
        ("ova", X, three, {"objective": "multiclassova", "num_class": 3}),
        ("lambda", X, share, {"objective": "cross_entropy_lambda"}),
        ("categories", codes, number, {"objective": "regression", "min_data_per_group": 1}),
    ]:
        data = lgb.Dataset(data, label, categorical_feature=[0] if name == "categories" else "auto")
        model = lgb.train({"num_leaves": 4, **quiet, **parameters}, data, 2)
        model.save_model(os.path.join(folder, f"refused_{name}.txt"))
        if name == "sqrt":
            with open(os.path.join(folder, "refused_dump.json"), "w") as file:
                json.dump(model.dump_model(), file)
