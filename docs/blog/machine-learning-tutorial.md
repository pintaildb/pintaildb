---
title: "Machine learning in SQL: a complete tutorial"
date: 2026-12-28
summary: "Predict which customers will leave, from the raw table to a list of whom to call, without leaving SQL."
---

<!-- doccheck: sql .mode list -->
<!-- doccheck: sql .headers on -->

A company sells a monthly subscription. Some customers leave, and a friendly call with a discount keeps some of them. Calling
everyone costs too much, so the question is: who is likely to leave?

This tutorial answers it from start to finish: look at the data, prepare it, fit several models, choose one, check it
honestly, and use it. Everything is SQL, and you can paste each block into the `pintaildb` shell. It needs PintailDB 0.3.0 or
newer. Start the shell with a file, so that the tables and models are still there tomorrow:

```bash
pintaildb churn.db
```

## 1. The data

The customers here are made up, so that you can run everything without downloading a file. `chance` turns a customer number
into a number between 0 and 1 that looks random but is the same on every machine, so you should see the results shown
here. The shell draws them as tables; they are shorter on this page, as `.mode list` prints them.

```sql
CREATE MACRO chance(id, what) AS
    ('0x' || md5(id || what)[1:8])::BIGINT / 4294967296;

CREATE TABLE customers AS
WITH people AS (
    SELECT id,
           1 + floor(48 * chance(id, 'months'))::INTEGER AS months,
           ['basic', 'plus', 'family'][
               1 + floor(3 * chance(id, 'plan'))::INTEGER
           ] AS plan,
           CASE WHEN chance(id, 'known') > 0.05
                THEN floor(30 * chance(id, 'logins'))::INTEGER
           END AS logins,
           floor(6 * chance(id, 'tickets') ** 2)::INTEGER AS tickets,
           chance(id, 'pay') < 0.6 AS auto_pay
    FROM range(1, 20001) t(id)
)
SELECT *,
       chance(id, 'leaves') < CASE
           WHEN months <= 6 AND coalesce(logins, 0) < 10 THEN 0.75
           WHEN tickets >= 3 AND NOT auto_pay THEN 0.65
           WHEN plan = 'basic' AND logins < 5 THEN 0.45
           ELSE 0.06
       END AS churned
FROM people;
```

The last `CASE` is the secret that the models have to find. With real data nobody knows it. You would start from a file
instead, with `CREATE TABLE customers AS FROM 'customers.csv'`.

## 2. Look before you model

```sql
FROM customers ORDER BY id LIMIT 5;

SELECT count(*) AS customers,
       count(*) - count(logins) AS logins_missing,
       round(avg(churned::INTEGER), 3) AS churn
FROM customers;
```

```text
id|months|plan|logins|tickets|auto_pay|churned
1|22|basic|1|3|true|true
2|7|family|8|3|false|true
3|8|basic|15|0|true|false
4|28|basic|10|2|true|false
5|1|family|22|1|false|false
customers|logins_missing|churn
20000|953|0.172
```

`months` is how long someone has been a customer, `logins` and `tickets` are the logins and support requests of the last
month, and `churned` says whether they left in the month after. That order matters: every input must be known *before*
the thing you predict. A column such as "reason for leaving" would give a perfect model that is of no use.

Two facts to remember. About 17% of the customers leave, so a "model" that always says "stays" is right 83% of the time. And
for some customers the logins are missing.

Does anything stand out?

```sql
SELECT months <= 6 AS new_customer, logins < 10 AS few_logins,
       count(*) AS customers, round(avg(churned::INTEGER), 3) AS churn
FROM customers
WHERE logins IS NOT NULL
GROUP BY ALL
ORDER BY ALL;
```

```text
new_customer|few_logins|customers|churn
false|false|11102|0.124
false|true|5597|0.189
true|false|1533|0.13
true|true|815|0.741
```

Being new hardly matters by itself, and few logins only a little. But of the new customers *with* few logins, three in four
leave. Keep that in mind when the models are compared.

## 3. Turn rows into inputs

A model takes a list of numbers. So the plan becomes three numbers of 0 or 1 with
[`one_hot`](../sql/machine-learning.md#preparation), and a missing `logins` becomes 0 together with a second number that says it was missing.
Without that, rows with a `NULL` would be left out.

Put this into a macro. The same recipe has to be used when fitting and when predicting, and a macro makes sure of that:

```sql
CREATE MACRO inputs(months, logins, tickets, auto_pay, plan) AS
    [months, coalesce(logins, 0), (logins IS NULL)::INTEGER,
     tickets, auto_pay::INTEGER]
    || one_hot(plan, ['basic', 'plus', 'family']);
```

## 4. Hold some rows back

A model can learn its rows by heart, so it has to be judged on rows it has not seen. This needs three parts:

- **train**: the models learn from these rows.
- **check**: used to compare models and settings.
- **test**: used once, at the very end. After trying many models on the check rows, the best one there was also a bit lucky, and
  only untouched rows show how good it really is.

```sql
CREATE TABLE prepared AS
SELECT id, churned,
       inputs(months, logins, tickets, auto_pay, plan) AS x,
       CASE WHEN NOT ml_split(id, 0.8) THEN 'test'
            WHEN NOT ml_split(id, 0.75, seed := 1) THEN 'check'
            ELSE 'train'
       END AS part
FROM customers;

SELECT part, count(*) AS customers,
       round(avg(churned::INTEGER), 3) AS churn
FROM prepared
GROUP BY part
ORDER BY part;
```

```text
part|customers|churn
check|4098|0.168
test|3974|0.175
train|11928|0.173
```

`ml_split` goes by the customer's number, so a customer stays in the same part when you run this again next month.

## 5. A first model

Start simple. [Logistic regression](../sql/machine-learning.md#yes-or-no) gives each input a weight and adds them up to a
probability. It works best when the inputs have similar sizes, so scale them first, with a scaler that has seen only the
training rows:

```sql
CREATE TABLE scaler AS
SELECT fit_scaler(x) AS s FROM prepared WHERE part = 'train';

CREATE TABLE simple AS
SELECT logistic_regression(churned, scale(s, x)) AS model
FROM prepared, scaler
WHERE part = 'train';

SELECT round(accuracy(churned, p >= 0.5), 3) AS accuracy,
       round(recall_score(churned, p >= 0.5), 3) AS recall,
       round(roc_auc(churned, p), 3) AS roc_auc
FROM (SELECT churned, logistic_proba(model, scale(s, x)) AS p
      FROM prepared, scaler, simple
      WHERE part = 'check');
```

```text
accuracy|recall|roc_auc
0.842|0.151|0.768
```

An accuracy of 84% sounds good until you compare it with the 83% of always saying "stays". The recall shows the problem: the
model finds only 15 of 100 customers who leave. `roc_auc` is how often a customer who left gets a higher score than one who
stayed: 0.5 is guessing and 1 is perfect. It doesn't depend on where you draw the line, which makes it handy for comparing
models.

## 6. Better models

Logistic regression adds up separate effects. It can't say "new *and* few logins". Trees can, as they ask one question after
another. Fit a [decision tree](../sql/machine-learning.md#trees-and-forests), a [random forest](../sql/machine-learning.md#trees-and-forests) and
[gradient boosting](../sql/machine-learning.md#gradient-boosting). They need no scaling:

```sql
CREATE TABLE tree AS
SELECT decision_tree(churned, x, 5, 20) AS model
FROM prepared WHERE part = 'train';

CREATE TABLE forest AS
SELECT random_forest(churned, x, 100, 8, 5) AS model
FROM prepared WHERE part = 'train';

CREATE TABLE boosting AS
SELECT gradient_boosting(churned, x) AS model
FROM prepared WHERE part = 'train';
```

The tree asks at most 5 questions, and each answer stands for at least 20 customers. The forest has 100 trees of up to 8
questions. Now compare all four on the check rows:

```sql
WITH guesses AS (
    SELECT 'logistic' AS name, churned,
           logistic_proba(model, scale(s, x)) AS p
    FROM prepared, scaler, simple WHERE part = 'check'
    UNION ALL
    SELECT 'tree', churned, decision_tree_proba(model, x)[true]
    FROM prepared, tree WHERE part = 'check'
    UNION ALL
    SELECT 'forest', churned, random_forest_proba(model, x)[true]
    FROM prepared, forest WHERE part = 'check'
    UNION ALL
    SELECT 'boosting', churned, gradient_boosting_proba(model, x)[true]
    FROM prepared, boosting WHERE part = 'check'
)
SELECT name, round(accuracy(churned, p >= 0.5), 3) AS accuracy,
       round(recall_score(churned, p >= 0.5), 3) AS recall,
       round(roc_auc(churned, p), 3) AS roc_auc,
       round(log_loss(churned, p), 3) AS log_loss
FROM guesses
GROUP BY name
ORDER BY log_loss;
```

```text
name|accuracy|recall|roc_auc|log_loss
boosting|0.885|0.612|0.83|0.304
forest|0.885|0.613|0.828|0.305
tree|0.887|0.628|0.828|0.324
logistic|0.842|0.151|0.768|0.381
```

The three models made of trees find about 6 of 10 customers who leave, four times as many as before. `log_loss` judges the probabilities
themselves, and lower is better. The three are close together here, so a single tree would be a fair choice too.
Gradient boosting has the lowest `log_loss`, so the tutorial goes on with it.

## 7. Try other settings

Fitting is an aggregate, so trying settings is a `GROUP BY`: one model for each pair of `rounds` and `depth`.

```sql
CREATE TABLE tries AS
SELECT rounds, depth,
       gradient_boosting(churned, x, rounds, 0.1, depth) AS model
FROM prepared,
     (VALUES (25), (50), (100), (300)) r(rounds),
     (VALUES (2), (3), (5)) d(depth)
WHERE part = 'train'
GROUP BY rounds, depth;

SELECT rounds, depth,
       round(log_loss(churned,
           gradient_boosting_proba(model, x)[true]), 4) AS log_loss
FROM prepared, tries
WHERE part = 'check'
GROUP BY rounds, depth
ORDER BY log_loss, rounds, depth;
```

```text
rounds|depth|log_loss
25|5|0.3012
50|5|0.3024
100|3|0.3039
50|3|0.3051
300|2|0.3056
100|2|0.3059
300|3|0.306
100|5|0.3084
25|3|0.3093
50|2|0.3106
25|2|0.322
300|5|0.3272
```

Few rounds of deep trees and many rounds of shallow ones do about equally well. The last row is the warning: 300 rounds of deep
trees learn the training rows by heart, and are the worst of all on rows they haven't seen. Keep the best one:

```sql
CREATE TABLE final AS
SELECT model FROM tries WHERE rounds = 25 AND depth = 5;
```

## 8. Whom to call

A probability is not yet a decision. For that you need to know what a mistake costs. Say a call with a discount costs 10, and
when it reaches someone who was about to leave, it brings in 40 on average. Then find the line that earns the most, on the
check rows:

```sql
SELECT line, count(*) AS calls,
       count(*) FILTER (WHERE churned) AS leavers_reached,
       40 * count(*) FILTER (WHERE churned) - 10 * count(*) AS profit
FROM (SELECT churned, gradient_boosting_proba(model, x)[true] AS p
      FROM prepared, final WHERE part = 'check'),
     (VALUES (0.0), (0.1), (0.2), (0.25), (0.3), (0.5), (0.7)) t(line)
WHERE p >= line
GROUP BY line
ORDER BY line;
```

```text
line|calls|leavers_reached|profit
0.00|4098|690|-13380
0.10|902|515|11580
0.20|816|510|12240
0.25|814|510|12260
0.30|805|507|12230
0.50|631|428|10810
0.70|137|101|2670
```

Calling everyone loses money. Calling those with a probability of at least 0.25 earns the most, and that is no accident: a call
costs 10 and brings in 40 if the customer was leaving, so it pays off from a probability of 10 / 40 on. The usual line of 0.5
would have missed 82 customers who were about to leave.

## 9. The honest check

Everything is decided now: the model, its settings and the line. Only now look at the test rows, and only once:

```sql
CREATE TABLE verdict AS
SELECT churned, gradient_boosting_proba(model, x)[true] AS p
FROM prepared, final
WHERE part = 'test';

SELECT round(roc_auc(churned, p), 3) AS roc_auc,
       round(log_loss(churned, p), 3) AS log_loss,
       round(precision_score(churned, p >= 0.25), 3) AS precision,
       round(recall_score(churned, p >= 0.25), 3) AS recall,
       40 * count(*) FILTER (WHERE churned AND p >= 0.25)
           - 10 * count(*) FILTER (WHERE p >= 0.25) AS profit
FROM verdict;

SELECT churned, p >= 0.25 AS call, count(*) AS customers
FROM verdict
GROUP BY ALL
ORDER BY ALL;
```

```text
roc_auc|log_loss|precision|recall|profit
0.824|0.317|0.617|0.723|11970
churned|call|customers
false|false|2966
false|true|312
true|false|193
true|true|503
```

The numbers are close to those of the check rows, so the choice was not just luck. Out of 3974 customers the company calls 815,
and 503 of these were about to leave. That is 72% of all who left, for a fifth of the calls.

Are the probabilities right as well? Group the customers by what the model said, and compare with what happened:

```sql
SELECT floor(p * 5) / 5 AS from_p, count(*) AS customers,
       round(avg(p), 2) AS predicted,
       round(avg(churned::INTEGER), 2) AS happened
FROM verdict
GROUP BY from_p
ORDER BY from_p;
```

```text
from_p|customers|predicted|happened
0.0|3155|0.07|0.06
0.2|103|0.37|0.46
0.4|278|0.53|0.55
0.6|433|0.66|0.69
0.8|5|0.82|1.0
```

They are: where the model says about 7 in 10, about 7 in 10 left. The highest group has only 5 customers, too few to say
anything. This table matters whenever you calculate with the probabilities, as in step 8.

## 10. What the model looks at

```sql
SELECT name, round(share, 2) AS share
FROM (SELECT unnest(['months', 'logins', 'logins missing', 'tickets',
                     'auto_pay', 'basic', 'plus', 'family']) AS name,
             unnest(model.importance) AS share
      FROM final)
ORDER BY share DESC, name;
```

```text
name|share
auto_pay|0.36
logins|0.25
tickets|0.18
months|0.11
basic|0.06
logins missing|0.02
family|0.0
plus|0.0
```

These are the columns of the secret rule, and `plus` and `family`, which don't matter in it, are at the bottom. Be careful with
the meaning, though: an input is important because it helps to *predict*. It doesn't follow that changing it changes anything.
Moving people to automatic payment may not keep a single one of them.

## 11. Use it

New customers arrive in a table of their own. The macro prepares them exactly as before, and the answer is an ordinary query:

```sql
CREATE TABLE this_month(
    id INTEGER, months INTEGER, plan VARCHAR, logins INTEGER,
    tickets INTEGER, auto_pay BOOLEAN);
INSERT INTO this_month VALUES
    (30001, 2, 'plus', 3, 0, true),
    (30002, 30, 'family', 22, 0, true),
    (30003, 18, 'plus', 15, 4, false),
    (30004, 25, 'basic', 2, 1, true),
    (30005, 3, 'basic', NULL, 0, false);

CREATE VIEW to_call AS
SELECT id, round(p, 2) AS risk
FROM (SELECT id, gradient_boosting_proba(model,
                 inputs(months, logins, tickets, auto_pay, plan))[true] AS p
      FROM this_month, final)
WHERE p >= 0.25;

FROM to_call ORDER BY risk DESC, id;
```

```text
id|risk
30001|0.71
30005|0.71
30003|0.57
30004|0.45
```

The view, the macro and the model are all in `churn.db`. Whoever opens the file, from the shell, Python or the notebook, can
ask for the list.

Customers change, so a model gets old. Once you know who left this month, run step 9 on those customers. When the numbers
drop, fit again on newer rows.

## Where to go from here

- **To predict a number** instead of yes or no, such as next month's sales, use
  [linear regression](../sql/machine-learning.md#models) or `gradient_boosting_regression`. The steps are the same, and
  `rmse` and `r2_score` judge the result.
- **To find groups of similar customers** when there is nothing to predict, use [k-means](../sql/machine-learning.md#groups-of-rows).
- **All metrics** are in the section [Metrics](../sql/machine-learning.md#metrics), and every algorithm has a section on the page
  [Machine learning](../sql/machine-learning.md).
