# Machine learning in SQL: design

Status, 2026-12-25: agreed. Each step of §8 is a pull request of its own. This covers the first functions: metrics, data preparation, linear
and ridge regression with prediction, naive Bayes, linear discriminant analysis, principal components, logistic
regression, k-means, decision trees, random forests, and gradient boosting. §10 says what comes after.

## 1. Goal

Fit a model, use it and judge it without the data leaving PintailDB:

```sql
-- fit: one row, one model
CREATE TABLE models AS
SELECT 'price' AS name, linear_regression(price, [area, rooms, age]) AS model
FROM houses WHERE ml_split(id, 0.8);

-- predict and judge, on the rows that were not fitted
SELECT rmse(price, p) AS rmse, r2_score(price, p) AS r2
FROM (SELECT price, linear_predict(model, [area, rooms, age]) AS p
      FROM houses, models WHERE name = 'price' AND NOT ml_split(id, 0.8));

-- a model per group
SELECT city, linear_regression(price, [area, rooms, age]) AS model FROM houses GROUP BY city;
```

What it has to keep to:

- **The same result every time**, whatever the number of threads and the order of the rows, as `sum` and `avg` of DOUBLE do.
- **`memory_limit` holds.** A fit that needs more ends with an out-of-memory error, not with the machine out of memory.
- **Typed kernels** on the rows, no `Value` per row, and no `unsafe`.

Not in this set: trees, `CREATE MODEL`, models trained elsewhere (ONNX), the GPU.

## 2. What exists

| Piece | Where | What it means here |
|---|---|---|
| `ExactSum` | `pintaildb-core/src/function/exact_sum.rs` | A sum of DOUBLEs that is the same in any order and however it is split. 32 bytes. `add_all` adds blocks fast. Its `value()` rounds to a DOUBLE; `to_steps` gives the whole sum. |
| `corr`, `regr_*` | `function/aggregates.rs` | One input only. |
| `list_dot_product` | `function/lists.rs` | Predicts already, but fails on a NULL in a list. |
| Functions from a crate | `AggregateUdf`, `ScalarUdf`, `UserFunctions` in `function/udf.rs` | How `pintaildb-fts` adds its functions, compiled in behind a feature. |
| Built-in macros | `catalog/defaults_table.rs` | A fixed table in the core. A crate can't add one. |

What stands in the way, from reading the code:

1. **An aggregate from a crate takes its rows on one thread.** `parallel_sink` in `execution/physical.rs` allows
   the kinds it knows, and `AggregateKind::User` is not one, though `AggregateUdf` has `combine`.
2. **Its states are not written to disk** (`can_spill_states`), and the engine can't ask how large they are.
3. **It can't run on workers**: a plan fragment has no form for a user-defined aggregate (`docs/DISTRIBUTED.md`).
4. **A macro can't have `FILTER`, and can have `OVER` only if it holds exactly one aggregate.** DuckDB 2.0.1 has the same two
   limits (tried), so this is not a gap in the port.

## 3. The functions

### 3.1 Regression

| Function | Kind | Result |
|---|---|---|
| `linear_regression(y, x)` | aggregate | model |
| `ridge_regression(y, x, alpha)` | aggregate | model |
| `linear_predict(model, x)` | scalar | `DOUBLE` |

`y` is `DOUBLE` and `x` is `DOUBLE[]`; other numbers and fixed-size arrays are cast. The model is an ordinary value:

```sql
STRUCT(intercept DOUBLE, weights DOUBLE[], n BIGINT, rank INTEGER, r2 DOUBLE)
```

So it is saved in a table, sent to Python, written to Parquet and compared like any other value, and transactions, backups and
access rights need nothing new. `n` is the number of rows used. `rank` below the length of `weights` says that some inputs
add nothing (§4.3).

Rules:

- A row where `y`, `x` or an element of `x` is NULL is left out of the fit, as `regr_slope` does. `linear_predict` gives NULL.
- NaN or infinity in a row is an error that names the position in `x`. A model of NaNs would be found much later.
- Lists of different lengths in one group, an empty list, or more than 1000 inputs are errors.
- No rows left gives NULL.
- `alpha` has to be the same in all rows and not negative.
- `ridge_regression` minimizes `sum((y - b - w·x)²) + alpha * sum(w²)`; the intercept is not penalized. That is scikit-learn's
  definition, so results can be compared. As there, inputs of different scales should be scaled first (§3.3).

The weights have no names, only positions. Taking a STRUCT for `x` and keeping its field names is left for later: a crate's
aggregate has a fixed result type today, and names would need a bind step.

### 3.2 Metrics

The label or true value comes first, the prediction second. Rows with a NULL in either are left out.

| Function | As a macro over |
|---|---|
| `mse`, `rmse`, `mae` | `avg` |
| `accuracy` | `avg` |
| `precision_score`, `recall_score` | `avg` of the rows predicted TRUE, and of those that are; labels are BOOLEAN, or numbers with 0 as FALSE |
| `f1_score` | `count_if` |
| `log_loss` | `avg` of logarithms, probabilities kept within 1e-15 of 0 and 1 |
| `r2_score`, `roc_auc` | aggregates of their own |

As macros they get what the built-in aggregates have (threads, spilling, exact sums) for no new kernels. They work with
`GROUP BY`. A metric that divides by zero gives NULL. The limits of macros (§2) remain:

- Instead of `rmse(y, p) FILTER (c)`, write `rmse(CASE WHEN c THEN y END, p)`, as rows with a NULL are left out.
- `OVER` works for those with one aggregate, which are all but `f1_score`.

If users miss these, a metric can become a real aggregate later under the same name.

`r2_score` takes the exact sums of the fit (§4), so it does not depend on the order of the rows. `roc_auc(label, score)` has to
sort all scores. Its state keeps those of each label, and the result is counted in whole numbers with ties as half, so the order
of the rows doesn't matter there either.

A confusion matrix is `SELECT label, prediction, count(*) ... GROUP BY ALL`, so it gets a line in the manual, not a function.

### 3.3 Preparation

| Function | Kind | What it does |
|---|---|---|
| `ml_split(key, fraction, seed := 0)` | macro | TRUE for about `fraction` of the keys, always the same ones: `hash(hash(key, seed)) / 2^64 < fraction` |
| `one_hot(value, categories)` | macro | a list of 0 and 1, a place per category; all 0 for others, NULL for NULL |
| `fit_scaler(x)` | aggregate | `STRUCT(mean DOUBLE[], std DOUBLE[])` |
| `scale(scaler, x)` | scalar | `(x - mean) / std` for each element; 0 where `std` is 0 |

The split goes by a key, not by `random()`, so that a row stays on its side when the query runs again or the table grows, and
all rows of one customer can stay together. It lasts as long as `hash` gives the same values; if `hash` ever changes, that is a
breaking change for the changelog, and a test fails. A fraction that isn't between 0 and 1 is an error. Binning exists already (`equi_width_bins`).

### 3.4 Classification: naive Bayes

| Function | Kind | Result |
|---|---|---|
| `naive_bayes(label, x)` | aggregate | model |
| `naive_bayes_predict(model, x)` | scalar | the most likely class, of the type of the label |
| `naive_bayes_proba(model, x)` | scalar | `MAP(label, DOUBLE)`: the probability of each class |

This is Gaussian naive Bayes: in each class, each input is taken to follow a normal distribution of its own, independent of the
others. The label is `VARCHAR`, `BIGINT` or `BOOLEAN`, an overload each; smaller integers and enums are cast, and the
other types need a cast in the query. The model:

```sql
STRUCT(classes T[], n BIGINT[], mean DOUBLE[][], var DOUBLE[][])
```

`classes` is sorted, and the other fields have a place per class: its rows, and the mean and the variance of each input in it.

- **One pass.** Per class, the sums of each input and of its square, which `fit_scaler` also keeps (`columns.rs`). They are exact, so the
  model has the same digits in any order of the rows and on any number of threads.
- **How likely a class is before its inputs are seen** is its share of the rows, as in scikit-learn.
- **An input that is constant in a class** would have the variance 0, and any other value would rule the class out. As in scikit-learn, a
  billionth of a variance over all classes is added. scikit-learn takes that of the input that varies most, so one input in large
  units (a timestamp) blurs those in small ones. Here each input gets its own, so its unit does not matter. Where the inputs have
  similar sizes, the two agree to about 9 digits.
- **An input that is constant in all rows** has the variance 0 in the model, as there is nothing to take a billionth of. It is left out of
  the score of every class, also for a new row with another value: the rows fitted say nothing about that. The same holds for a
  variance too small for its inverse to be a DOUBLE. So nothing is divided by 0, and a score is always a finite number: one that
  would be infinite, for a value extremely far from a class, is the lowest DOUBLE. This is decided for each class alone, so of an input
  that varies by about 1e-150, one class may leave it out while another still counts it. That is accepted, as no real unit is so small.
- **Rows** follow §3.1: a NULL in the label or in `x` leaves the row out of the fit, and `x` with a NULL gives NULL. NaN and infinity are
  errors, also when predicting, as a class has no way to say "not a number".
- **Memory:** 96 bytes per input and class, for each group and each thread that sees it. A state grows when its group gets a new class, and
  only rows of new groups can go to disk, so many groups need room for all their classes.
- **1000 classes at most**, as more is almost always an ID given as the label by mistake.
- Between classes that are equally likely, the first wins.

### 3.4a Classification: linear discriminant analysis

| Function | Kind | Result |
|---|---|---|
| `lda(label, x)` | aggregate | model |
| `lda_predict(model, x)`, `lda_proba(model, x)` | scalar | as those of naive Bayes |
| `lda_transform(model, x)` | scalar | `DOUBLE[]`: where the row lies along each direction that tells the classes apart |

Each class has a mean of its own, and all share their covariances. The results are those of scikit-learn's
`LinearDiscriminantAnalysis` 1.10 with its default solver (`svd`): the covariances within classes are divided by the number of
rows (earlier releases took the classes away from it first), how likely a class is before its inputs are seen is its share of the rows, and there is one direction less than classes at
most. The model:

```sql
STRUCT(classes T[], n BIGINT[], mean DOUBLE[][], center DOUBLE[], weights DOUBLE[][], bias DOUBLE[],
       components DOUBLE[][], ratio DOUBLE[])
```

- **The score of a class** is `bias + weights · (x - center)`. scikit-learn's `intercept_` is that at 0 instead of at `center`,
  which loses digits where inputs are far from 0, such as timestamps.
- **From exact sums:** each class keeps those of §4 for its rows, so the model has the same digits in any order of the rows and on
  any number of threads. That is 64 bytes for each pair of inputs, class, group and thread.
- **The covariances** are scaled to correlations and taken apart by `eigen`. A direction with less than 1e-8 of them follows from
  the other inputs and is left out, as is an input that is constant in every class, also where it differs between classes.
  scikit-learn does the same.
- **The sign of a direction** is as in §3.5.
- One class is allowed, as in naive Bayes, and has no direction.

### 3.5 Principal components

| Function | Kind | Result |
|---|---|---|
| `pca(x)`, `pca(x, k)` | aggregate | model of all components, or of the first `k` |
| `pca_transform(model, x)` | scalar | `DOUBLE[]`: where the row lies along each component |

The model:

```sql
STRUCT(mean DOUBLE[], components DOUBLE[][], variance DOUBLE[], ratio DOUBLE[], n BIGINT)
```

A component is a direction of length 1, a weight for each input. They come in the order of how much the rows vary along them:
`variance`, as of a sample (divided by `n - 1`), and `ratio`, its share of the whole. `pca_transform` takes the mean away and multiplies by each
component. These are scikit-learn's `components_`, `explained_variance_` and `explained_variance_ratio_`.

- **From the sums of §4**, so the covariances are exact until they are rounded once, and the result does not depend on the threads.
- **A direction and its opposite** are equally right. As in scikit-learn, the largest weight is positive; of weights that are equal
  up to rounding, the first is.
- **Eigenvalues** come from Householder's reduction to three diagonals and the QL method (`eigen.rs`): plain Rust on one thread, for the
  reasons of §4.3. They take 0.5 ms for 100 inputs, 12 ms for 300 and 0.43 s for 1000 (x86_64).
- **Inputs are not scaled**, as the unit of an input is part of the question. For inputs of different units, `scale` comes first.
- `k` must be the same in all rows, from 1 to the number of inputs. The rules for NULLs, NaN and lists are those of §3.1.
- With one row, or rows that are all the same, every `variance` and `ratio` is 0. A `variance` too large for a `DOUBLE` is an error.

### 3.6 Classification: logistic regression

| Function | Kind | Result |
|---|---|---|
| `logistic_regression(label, x)`, `logistic_regression(label, x, alpha)` | aggregate | model |
| `logistic_predict(model, x)` | scalar | `BOOLEAN`: whether `TRUE` is at least as likely as `FALSE`; of texts, the most likely one |
| `logistic_proba(model, x)` | scalar | `DOUBLE`: how likely `TRUE` is; of texts, a `MAP` from each to its probability |

The model, and the one of labels that are texts:

```sql
STRUCT(intercept DOUBLE, weights DOUBLE[], n BIGINT, iterations INTEGER, converged BOOLEAN)
STRUCT(classes VARCHAR[], intercept DOUBLE[], weights DOUBLE[][], n BIGINT, iterations INTEGER, converged BOOLEAN)
```

- **Two classes** are a `BOOLEAN`, or the numbers 0 and 1. Another number is an error that names the cast to `VARCHAR`: it most often stands
  for a class, and all numbers but 0 would be `TRUE`.
- **Several classes** are texts. Each has a score, and the probabilities are their softmax. Adding the same to the scores of all classes
  changes nothing, so the numbers in the model add up to 0 over the classes, where the penalty is least. In each step the class whose
  probabilities are the least settled stands still, and the others move. Were it one that is told apart almost without an error, the others
  would look as if they depended on each other.
- **Two texts** are fitted as a `BOOLEAN`, so the probabilities are the same. As in scikit-learn, the penalty is then on the difference of the
  two classes, and with more classes on the weights of each.
- **At most 2000 weights** are solved for: `(classes - 1) * (inputs + 1)`. A row costs about half the square of that in products. More would
  need a method that does without the curvature, such as L-BFGS, with more passes.
- **What it makes smallest** is `sum(log loss) + alpha / 2 * sum(weights²)`, without the intercept. This is scikit-learn's, with the same default,
  `alpha = 1`. The penalty is on the weights of the inputs as they come, so their unit matters, as in `ridge_regression`.
- **Newton's method**, about 6 passes over the rows. A step that goes past the lowest point is halved. It ends when a step changes no weight by
  more than a billionth, or after 100 passes with `converged` as `FALSE`.
- **The same digits every time.** Inside, inputs have the mean 0 and the standard deviation 1. The slope, which decides where the fit ends,
  is summed with `ExactSum`. The curvature, which only decides how far a step goes, has `p²/2` sums, so its terms are first rounded to a grid on
  which a block of 2048 adds up without rounding. `exp` is written out, as the one of the system differs between machines.
- **Labels that the inputs separate** have no best weights without a penalty: larger ones are always better. The fit then ends with `converged`
  as `FALSE`. It is not an error, as one such group should not end a query over many.
- With labels of one kind only, or no rows, the model is NULL. Rows follow §3.1.

### 3.7 Clusters: k-means

| Function | Kind | Result |
|---|---|---|
| `kmeans(x, k)`, `kmeans(x, k, seed)` | aggregate | model |
| `kmeans_predict(model, x)` | scalar | `BIGINT`: the place of the nearest center in `centers`, from 1 on |

The model:

```sql
STRUCT(centers DOUBLE[][], n BIGINT[], inertia DOUBLE, iterations INTEGER, converged BOOLEAN)
```

`centers` is sorted, `n` has the rows of each, and `inertia` is the sum of the squared distances of the rows to their centers.

- **Lloyd's algorithm:** each row goes to the nearest center, and each center to the mean of its rows, which comes from an `ExactSum`. As in
  scikit-learn, it ends when the squares of the centers' moves add up to less than 1e-4 of the average variance of an input, or after 300
  passes with `converged` as `FALSE`. A last pass counts `n` and `inertia` for the centers that are given.
- **The first centers** come from greedy k-means++, on a sample of 32,768 rows (fewer with more than 128 inputs): those with the lowest hashes
  of their values and the seed. So the start doesn't depend on the order of the rows either. A cluster with only a few of very many rows may
  be missing in the sample.
- **A center without rows** is replaced by the row farthest from its center. Where there are fewer different rows than `k`, there are fewer
  centers.
- **One start.** Another seed gives another one; the model with the smallest `inertia` is the best.
- `k` is from 1 to 10,000. Inputs are not scaled, as for `pca`.

### 3.8 Trees and forests

| Function | Kind | Result |
|---|---|---|
| `decision_tree(label, x [, max_depth, min_rows])` | aggregate | model of classes |
| `decision_tree_regression(y, x [, max_depth, min_rows])` | aggregate | model of a number |
| `random_forest(label, x [, trees, max_depth, min_rows, seed])` | aggregate | model of classes |
| `random_forest_regression(y, x [, trees, max_depth, min_rows, seed])` | aggregate | model of a number |
| `decision_tree_predict(model, x)`, `random_forest_predict(model, x)` | scalar | the class or the number |
| `decision_tree_proba(model, x)`, `random_forest_proba(model, x)` | scalar | `MAP` from class to probability |

If not given, `trees` is 100, `max_depth` 12, `min_rows` 1 and `seed` 0. The model, where `classes` is only in one of classes:

```sql
STRUCT(classes T[], trees STRUCT("input" INTEGER[], threshold DOUBLE[], above INTEGER[], "value" DOUBLE[])[],
       importance DOUBLE[], n BIGINT)
```

A tree is a list of nodes. `input` is the place in `x` of what a node looks at, from 1 on, and 0 for a leaf. Rows up to `threshold` go on to
the next node in the list, the others to the node `above`. `value` has the share of each class, or the mean, for every node, not only for the
leaves. A decision tree is a forest of one tree, so each `_predict` takes the models of both.

- **Splits** are those of CART: the ones that make the squared error, or for classes the Gini impurity, smallest. Where two are equally good,
  the first input and the lowest threshold win. The threshold is halfway between the two values next to it.
- **Bins:** each input is put into 256 bins at most, by a sample of 65,536 rows (fewer with more than 15 inputs, but at least 4096). An input with up to 256
  different values has a bin for each, and then the trees are those of scikit-learn, except where splits are equally good. Otherwise only the
  edges of the bins can be thresholds.
- **The same trees on every run:** the choice of a split only uses whole numbers. For classes these are counts. A number to predict is
  rounded to a multiple of its range by 2^-52 at most (fewer bits with more than 32 rows, so that sums stay below 2^62), and only for the
  choice of the split; the mean in a node comes from an `ExactSum`.
- **Two ways to grow, with the same result.** A node with many rows is split by a pass over all rows, by all threads, as many nodes in a pass
  as there is room for. The rows of smaller nodes are brought to memory, many nodes at once, and each is finished by one thread. In a forest
  whole trees are small enough for that.
- **Forests:** how often a tree has a row comes from the Poisson distribution, as for very many rows drawn with replacement. The random number
  is a hash of the row's values, the seed and the tree, so it doesn't depend on the order of the rows. Rows that are the same in all inputs and
  in the label are therefore drawn together. For classes, each split tries as many inputs as the square root of their number, and more only if
  none of them splits the node; for numbers it tries all. Both are the defaults of scikit-learn.
- **Memory:** a bin is a byte, so a row takes about an eighth of what it does as DOUBLEs. The kept rows can be in files (§4.6). The model must
  fit in memory.
- **A model per group** grows with one group after another on each thread.

### 3.9 Gradient boosting

| Function | Kind | Result |
|---|---|---|
| `gradient_boosting(label, x [, rounds, learning_rate, max_depth, min_rows])` | aggregate | model of classes |
| `gradient_boosting_regression(y, x [, rounds, learning_rate, max_depth, min_rows])` | aggregate | model of a number |
| `gradient_boosting_predict(model, x)` | scalar | the class or the number |
| `gradient_boosting_proba(model, x)` | scalar | `MAP` from class to probability |

If not given, `rounds` is 100, `learning_rate` 0.1, `max_depth` 3 and `min_rows` 1, as in scikit-learn. The model is that of §3.8 with one more field,
`start DOUBLE[]`, before `trees`.

- **How it learns:** a model starts with the mean, or with how frequent each class is (`start`). Each round grows a tree on what is left: a row's
  number less the prediction so far, or for a class 1 or 0 less its probability. The predictions then move by `learning_rate` times the tree's.
  `value` has this product already, so a score is `start` plus the values of the leaves.
- **Classes:** two classes have one score, the logarithm of the odds of the second. More have one each, a tree for each in every round, and
  the probabilities are their softmax. A leaf's value is one step of Newton's method, for `k` classes times `(k - 1) / k` as in
  scikit-learn's `GradientBoostingClassifier`. Its `HistGradientBoostingClassifier` leaves that out, so the same `learning_rate` learns faster
  there.
- **The same results as scikit-learn**, except for ties and inputs with more than 256 different values (§3.8). A fit ends early
  when no tree of a round has a split, as no later one would.
- **The same model on every run:** the splits use whole numbers as in §3.8, the leaves come from an `ExactSum`, and what is left of a row
  depends only on the row and the trees. `exp` is computed by the crate itself, so it is the same on every CPU.
- **Rows in memory:** if the rows and the counts of their bins take no more than a quarter of `memory_limit`, and trees are at most 10 deep,
  the rows are in memory while the trees grow, sorted by node. A node then reads only its own rows, and of the two sides of a split only the
  smaller one is counted: the other is the node less that, which is exact, as these are whole numbers. This memory counts against
  `memory_limit`.
- **Rows in files:** otherwise the rows are kept rows (§4.6), which each level of a tree reads all of, and which are written again after each
  round with what is left of them. For a moment there are two copies. Both ways give the same model to the last bit, which a test compares.
- **Left out:** growing each tree on a part of the rows or the inputs, and stopping when rows held back get no better. More rounds or a
  smaller `learning_rate` can be compared with `ml_split` and a metric.

## 4. How the fit works

### 4.1 One pass

The fit needs only sums: with `z = (x1, ..., xp, y)`, the sum of each `zi` and of each product `zi * zj`. That is
`(p+1)(p+2)/2` products. States of two threads are added up, then one small system of equations is solved per group. No row is
kept, so memory depends on the inputs and the groups, not on the rows.

### 4.2 Precision

Solving from sums loses digits when a column's values are large compared with how much they vary, such as a year, an ID or a
Unix timestamp: the useful part is the small difference of two large sums. I measured the relative error of the slope for one
input, 20,000 rows, values spread over a width of 1 (a Python experiment with exact fractions as the truth):

| Values start at | Plain DOUBLE sums | Rounded products, exact sums | Whole products, one sum | Whole products, two sums (proposed) |
|---:|---:|---:|---:|---:|
| 0 | 4e-14 | 1e-18 | 3e-21 | 1e-22 |
| 2,000 | 7e-8 | 2e-11 | 4e-15 | 0 |
| 1,000,000 | 0.11 | 2e-6 | 7e-10 | 0 |
| 1,700,000,000 | 1.0 | 1.2 | 0.013 | 0 |

(Plain DOUBLE sums were measured without noise in `y`, the others with a little. The last two columns model a sum that keeps 64
bits below its largest value, the least that `ExactSum` keeps. 0 means that no digit was lost.)

So exact sums alone are not enough: the product has to be whole too. The design:

1. Each product is split into its DOUBLE and what rounding left out: `p = a * b`, `e = a.mul_add(b, -p)`. Both are the same
   on every machine.
2. **Two `ExactSum`s for each product**, one of `p` and one of `e`. `e` is about 2^53 times smaller, so together they keep far
   more than 64 bits when the values are of similar size, which is the case that matters. One `ExactSum` of both would keep 64
   bits at worst.
3. The centred sums `n * Sij - Si * Sj` are computed from `to_steps` in wide integers, and rounded to DOUBLE only then.
4. For one column this always has the digits: values of about the same size leave nothing out of the sums, and where they
   differ in size, they differ as much as they are large, so little cancels out. The product with a column of values of all
   sizes can leave out up to 2^-64 of the largest product in each row. Where that could show, for values some 2^44 times as
   large as they vary (less with more rows), the fit is an error that says to subtract the column's minimum.

`e` comes from `mul_add` where the target has an instruction for it (ARM). On x86 the build has none, and `mul_add` would be a slow
call, so the factors are cut into halves whose products are exact (Dekker): the same digits, without `unsafe`.

### 4.3 Solving

- Scale the centred matrix by powers of two to a diagonal of about 1, which rounds nothing, then a Cholesky factorization, on one
  thread, in plain Rust. No
  linear algebra library: at most 1000 inputs, and a library's threads or CPU-specific code could change the last digits.
- An input that the ones before it in the list determine (a constant, or the last of a full one-hot list) gets the weight 0 and is not
  counted in `rank`. One bad group should not end a query over thousands. Predictions are not affected on data like that fitted.
- `alpha` is added to the diagonal before scaling.
- `r2` comes from the same sums. It is NULL when `y` is constant.

### 4.4 The kernel

`update` gets a chunk and the group of each row. It checks the lengths, turns the lists into columns of a block, multiplies pairs
of columns into a buffer, and calls `add_all`. With many small groups the runs are short, so there it adds a row at a time.

A row costs about `p²/2` products, each added twice. On x86_64 it takes 8 ns with 1
input, 154 ns with 10 and 11.5 µs with 100. Leaving `e` out would make it about three times as fast (§9, 4).

### 4.5 Memory

A product takes 64 bytes, for each group and each thread that sees the group:

| Inputs | Per state | 10,000 groups |
|---:|---:|---:|
| 10 | 4 KB | 42 MB |
| 100 | 330 KB | 3.3 GB |
| 1000 | 32 MB | 320 GB |

Without `GROUP BY` that is nothing to worry about. With many groups and inputs it goes past the limit quickly, so counting
states against `memory_limit` belongs in the first version.

### 4.6 Reading the rows many times

Logistic regression, k-means and trees read their rows again for each step. Their states keep the rows (`KeptRows` in
`pintaildb-core/src/execution/kept_rows.rs`):

- **A fit uses its rows up.** A window whose frame grows from row to row finishes the same state after each row, so there it is an error
  (`take_rows`). Models from sums (§4.1) work there.
- **Blocks** of up to 2048 rows, column by column, 1 MB at most. A block stays in memory while less than half of `memory_limit` is in use, and
  goes to a temporary file otherwise. So a fit works on more rows than there is room for, but each step then reads the file.
- **Threads:** when all rows are in, the query's threads take the blocks one after another. This is within one group; groups are fitted one
  after another on each thread that finishes some.
- **What stays in memory** is the newest block of each group and thread, up to 1 MB, and the sums of a step. Each thread also has a buffer of
  about 1 MB for reading blocks from files, which `memory_limit` does not count.
- **The files** are those of every operator (`SpillFile`): in `temp_directory`, within `max_temp_directory_size`, encrypted where the others
  are, and gone after an error, an interrupt or the end of the fit. Each step checks for an interrupt at every block.
- **Why not the rows of the sort or the window functions:** those are made to be read once, or in order, and hold columns of any type. Here
  the rows are only DOUBLEs, their order doesn't matter, and all threads read them many times. So only the blocks in memory are new,
  not the format of the files.
- **Two states** are joined by taking over blocks and files as they are; only the newest rows, less than a block, are copied.
- An aggregate, not an operator of its own, as the design first had it: `GROUP BY`, `FILTER` and the syntax of the other models come for free,
  and only the state knows where its rows are.

## 5. What the engine needs

`AggregateUdf` gets two methods. Their defaults keep today's behaviour, so other crates and the extension ABI don't change:

```rust
/// Whether the result is the same in whatever order rows come and states are combined.
fn order_independent(&self) -> bool { false }
/// The bytes a state takes on the heap.
fn state_bytes(&self, state: &UdfState) -> usize { 0 }
```

- `parallel_sink` lets a user-defined aggregate use all threads when `order_independent` is true.
- The hash aggregate counts `state_bytes` against `memory_limit`. When there is no more room, the rows of new groups go to disk,
  as for other aggregates. A chunk whose groups may have large states is taken in parts, so that the limit is asked in time.

Step 1 showed that this is enough for many groups with large states: writing the states themselves to disk is not needed.

`UserFunctions` gets `register_macro`, so that the macros live in the crate and are absent when the feature is off. A macro or
function of the user's with the same name is found first.

## 6. The crate

`crates/pintaildb-ml`, built like `pintaildb-fts`: `register(&UserFunctions)`, called by `pintaildb-database` behind the feature `ml`.

```
src/lib.rs         registration
src/macros.rs      the functions that are macros
src/rows.rs        reading lists of inputs
src/moments.rs     the sums of products
src/wide.rs        exact arithmetic on the sums
src/solve.rs       centring, scaling, Cholesky
src/linear.rs      linear_regression, ridge_regression, linear_predict
src/columns.rs     the sums of each input alone
src/scaler.rs      fit_scaler, scale
src/eigen.rs       eigenvalues and eigenvectors of a symmetric matrix
src/pca.rs         pca, pca_transform
src/bayes.rs       naive_bayes, naive_bayes_predict, naive_bayes_proba
src/imported.rs    import_model, predict, predict_class, predict_proba
src/xgboost.rs     the models that XGBoost saves
src/lightgbm.rs    the models that LightGBM saves
src/document.rs    JSON and UBJSON
src/lda.rs         lda, lda_predict, lda_proba, lda_transform
src/logistic.rs    logistic_regression, logistic_predict, logistic_proba
src/kmeans.rs      kmeans, kmeans_predict
src/forest.rs      decision_tree, random_forest and the functions that use their models
src/boosting.rs    the rounds of gradient_boosting
src/tree.rs        growing trees
src/bins.rs        the bins of an input
src/label.rs       labels of classes
src/sample.rs      rows and numbers at random, the same on every run
src/metrics.rs     r2_score, roc_auc
```

It depends on `pintaildb-common` and `pintaildb-core`; `ExactSum` has to be public from the core. `moments.rs` is also what PCA
uses.

A database that has its own macro named `rmse` keeps it: a user's macro is found before a built-in function (tried with `stem`).
A saved model is a plain STRUCT, so a file with models opens without the feature.

## 7. Testing

- **Right**: the certified results of the Longley data of NIST for regression, values from scikit-learn for the others, all written into
  the tests, and small cases worked out by hand.
- **Precision**: the table of §4.2 as a test, with the timestamp case below 1e-9.
- **The same**: equal bits with 1, 2 and 8 threads, rows shuffled, and spilling forced; on x86_64 and ARM.
- **Edges**: no rows, one row, fewer rows than inputs, constant and repeated columns, NULLs, NaN, lists of different lengths.
- **Memory**: 10,000 groups of 100 inputs with a small `memory_limit` finishes or ends with an out-of-memory error.
- SQL test files for each function, and the manual's examples run.

## 8. Steps

Each is a pull request that is useful alone.

| # | Title | Done when |
|---|---|---|
| 1 | `feat(execution): aggregates from crates on all threads` | an order-independent test aggregate uses 8 threads, and its states count against `memory_limit` |
| 2 | `feat(sql): linear and ridge regression` | the crate, `linear_regression`, `ridge_regression`, `linear_predict`; §7 passes; speed measured for 10 and 100 inputs |
| 3 | `feat(sql): metrics and data preparation` | §3.2 and §3.3, with a page in the manual |
| 4 | `feat(sql): naive Bayes` | §3.4, checked against scikit-learn |
| 5 | `feat(sql): principal components` | §3.5, checked against scikit-learn; the time for 1000 inputs measured |
| 6 | `feat(sql): logistic regression` | §3.6 and §4.6, checked against scikit-learn; rows that don't fit in memory |
| 7 | `feat(sql): k-means` | §3.7, checked against scikit-learn |
| 8 | `feat(sql): decision trees and random forests` | §3.8, checked against scikit-learn |
| 9 | `feat(sql): gradient boosting` | §3.9, checked against scikit-learn |
| 10 | `feat(sql): logistic regression with several classes` | §3.6, checked against scikit-learn |
| 11 | `feat(sql): linear discriminant analysis` | §3.4a, checked against scikit-learn |
| 12 | `feat(sql): predict with XGBoost models` | §11, the same leaves as XGBoost, also at thresholds and for missing values |
| 13 | `feat(sql): predict with LightGBM models` | §11, the same for its text files |
| 14 | `feat(sql): categories in imported models` | §11, splits by category in both |
| 15 | `feat(sql): predict with ONNX trees and linear models` | §11, what scikit-learn's exporter writes for them |

2 needs 1, for its threads and memory. 3 needs the crate of 2, and 4 the sums of `fit_scaler` in 3. 5 needs the sums of 2. 7 and 8 need the kept rows of 6, and 8 the
samples of 7. 9 needs the trees of 8.

## 9. Decisions needed

1. **Is a model a value, or something with a name (`CREATE MODEL`)?** Proposed: a value. It needs no new syntax, catalog entry or file
   format, and gives a model per group. `CREATE MODEL` can come later on top, when models are too large for a STRUCT.
2. **Is `ml` on by default?** Proposed: yes, as `fts` is, since it adds little code and no dependency.
3. **A new crate on crates.io, `pintaildb-ml`.** It has to be published before `pintaildb-database`, and needs a yes before the release.
4. **Two sums for each product.** Yes, for the timestamp case. They make adding a row about three times as slow (154 ns against 48
   for 10 inputs, x86_64). Two ways around it did not pay off. One sum after taking away each state's first row gives other digits
   for each split of the rows, and is worse for nearly dependent inputs. FMA through a copy of the loops for x86-64-v3 made
   whole queries only 2 to 5% faster.

5. **Names of the metrics and of the preparation functions.** Short ones, as in scikit-learn, without a prefix (decided on 2026-12-25). A
   user's own macros, tables and columns with these names keep working.

## 10. After this

1. **Logistic regression with more than 2000 weights**, such as 10 classes of 784 inputs: L-BFGS (§3.6).
2. **Models from elsewhere:** §11.
3. **A vector index** (HNSW) for nearest neighbours.

## 11. Models from elsewhere

Agreed on 2026-12-27. `import_model(content)` turns a file of another library into a model, a value as all others here. XGBoost
is first, then LightGBM; splits by category, and the trees and linear models of ONNX follow (§8). Neural networks are not planned, as
they need a whole runtime. What can't be reproduced is an error when importing, never a prediction that is a little wrong.

- **Files** come from `read_blob`, which has the rules for access and reads S3 and HTTP. `import_model` opens nothing and finds
  the format from the content.
- **The model:**
  ```
  STRUCT(source VARCHAR, inputs VARCHAR[], classes VARCHAR[], link VARCHAR, start DOUBLE[],
         trees STRUCT("input" INTEGER[], threshold DOUBLE[], above INTEGER[], missing_above BOOLEAN[], "value" DOUBLE[],
                      sets INTEGER[][])[])
  ```
  The trees are those of §3.8 with `missing_above`, whether a missing input goes to `above`, and `sets`, for splits by category. `sets`
  is empty until those can be imported; it is there so that the type, which users save in tables, need not change. The trees of
  the outputs take turns. `link` turns scores into the answer: `identity`, `exp`, `sigmoid` or `softmax`.
- **Missing inputs:** a NULL or NaN in `x` goes the way the model learned, unlike in our own models, where it gives NULL.
- **Thresholds of XGBoost:** it rounds an input to 32 bits and goes to the left if that is less than the threshold. Comparing DOUBLEs with
  the threshold itself gave other leaves for rows next to it. The import stores the largest DOUBLE that goes left, so that `x <= t` is right
  for every DOUBLE without rounding per row.
- **The start of XGBoost** (`base_score`) is saved as an answer, not as a score, and goes through the inverse of the link.
- **Early stopping:** the rounds after the best one are left out, as XGBoost's scikit-learn classes do.
- **Fields that the reader doesn't know** are an error, as they may change the predictions: XGBoost 3.4 saves a `dart` booster under the
  name `gbtree`, with the weights of its trees in one more field.
- **LightGBM** compares DOUBLEs with `x <= t` and adds them up in the order of the trees, as `predict` does, so scores are the same to the
  last bit. Its formats `v2` to `v4` (versions 2.1 to 4.7) differ only in fields that no prediction needs. Each split says what counts as
  missing: NaN, or nothing if training had no missing value there, and then NaN is 0. The third kind, zeros (`zero_as_missing`), sends
  values around 0 another way than the threshold says and is refused. A random forest gives the mean of its rounds, and `binary`
  multiplies the score with its `sigmoid` before the link: the import puts both into the leaves. `multiclassova` has probabilities
  that don't add up to 1, for which there is no link.
- **Untrusted files:** every index is checked, each node must be reached once, nesting and lengths have limits, and `predict` checks
  again, as a STRUCT can be made by hand.
