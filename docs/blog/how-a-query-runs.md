---
title: "How a query runs"
date: 2026-12-26
summary: "From the SQL text to the rows you get back: the parser, the planner and the pipelines that do the work."
---

When you run a query, PintailDB does not read the rows one by one and apply your SQL to each. It turns the text into a
plan, splits the plan into steps that work on whole columns, and runs those steps on every core. This article follows one
query through that path.

```
SQL ─► parser ─► AST ─► binder ─► logical plan ─► optimizer
    ─► physical plan ─► pipelines ─► task scheduler ─► result
```

## Parsing and binding

The parser reads the SQL and builds a syntax tree, then turns it into an AST, a description of the statement that is
free of the exact text. The binder then checks it against the catalog: which tables and columns exist, what types they
have, and which function each call refers to. An error in a name or a type stops the query here, before any data is read.

## Planning and optimizing

The binder's output is a logical plan: a tree that says what to compute, such as "scan `orders`, keep the rows where
`region` is `'EU'`, group by `customer` and sum `amount`", without saying how. The optimizer rewrites that tree to do less
work. It pushes filters down to the scans, so that rows which will be dropped are never read, and it chooses the order of
joins. The physical plan generator then decides how each step runs.

## Columns, in batches

Data is stored by column, and each step works on batches of up to 2048 rows, called vectors. A vector is a flat column,
or a constant that stands for one value in every row, or a dictionary that points at another vector. Because a filter or a
sum runs over a whole batch in one loop, the processor can do the same work on many values at once, and the code stays
short.

## Pipelines and cores

The physical plan is cut into pipelines. A pipeline starts at a source, such as a table scan, passes its batches through
filters and projections, and ends at a sink, such as a hash table for a join or a grouping. The scheduler gives the
pipeline's input to every core: a table is cut into morsels, pieces of the table, and each core takes the next piece when
it is free. A sink collects the results of all cores, and only then does the next pipeline start.

This is why the same query gets faster as you add threads, up to the point where the memory or the disk is the limit. You
can set the number with `threads` if you want to share the machine.

## Transactions

Every query sees the database as it was when it started, even if other connections write to it meanwhile. Writes are kept
apart until they commit, so a reader never sees half of a change. The database is stored in a single file.

## Where to look next

- [How it works](../introduction/how-it-works.md) in the manual follows a query with its plans, and explains memory and storage.
- The [SQL reference](../sql/README.md) lists the statements and their options.
- The [functions](../functions/README.md) are the built-in calls the binder checks.
- The full design, with the crates and the data structures behind each step, is in
  [ARCHITECTURE.md](https://github.com/pintaildb/pintaildb/blob/main/docs/ARCHITECTURE.md).
