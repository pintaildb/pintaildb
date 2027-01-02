# Summary

[PintailDB](README.md)

# Introduction

- [What is PintailDB](introduction/what-is-pintaildb.md)
- [Features at a glance](introduction/features.md)
- [How it works](introduction/how-it-works.md)
- [Status and compatibility](introduction/status.md)

# Getting started

- [Install](getting-started/install.md)
- [Quick start](getting-started/quick-start.md)
- [Tutorial: analyse a dataset](getting-started/tutorial.md)
- [Troubleshooting](getting-started/troubleshooting.md)

# Interfaces

- [The pintaildb shell](interfaces/shell.md)
- [Notebook](interfaces/notebook.md)
- [Python](interfaces/python.md)
- [Rust](interfaces/rust.md)
- [Frames (DataFrame API)](interfaces/frames.md)
- [C API](interfaces/c-api.md)
- [Browser (WebAssembly)](interfaces/browser.md)
- [Server](interfaces/server.md)
  - [Connect dashboards and SQL tools](interfaces/connect-tools.md)
  - [Set up a cluster](interfaces/cluster.md)
  - [Set up a cluster with Docker](interfaces/cluster-docker.md)

# Data import and export

- [CSV](data/csv.md)
- [JSON](data/json.md)
- [Parquet](data/parquet.md)
- [Excel and Avro](data/excel-avro.md)
- [SQLite databases](data/sqlite.md)
- [Iceberg tables](data/iceberg.md)
- [Remote files and secrets](data/remote.md)
- [COPY, EXPORT and IMPORT DATABASE](data/copy.md)

# SQL reference

- [The SQL dialect](sql/README.md)
- [Data types](sql/types/README.md)
  - [Numbers](sql/types/numeric.md)
  - [Text and binary](sql/types/text.md)
  - [Dates and times](sql/types/datetime.md)
  - [Nested types](sql/types/nested.md)
  - [Other types](sql/types/other.md)
  - [Casting](sql/types/casting.md)
- [Expressions and NULL](sql/expressions.md)
- [SELECT](sql/select.md)
- [Joins](sql/joins.md)
- [Window functions](sql/window.md)
- [Patterns across rows (MATCH_RECOGNIZE)](sql/match-recognize.md)
- [PIVOT and UNPIVOT](sql/pivot.md)
- [Machine learning](sql/machine-learning.md)
  - [Linear regression](sql/ml/linear-regression.md)
  - [Logistic regression](sql/ml/logistic-regression.md)
  - [Naive Bayes](sql/ml/naive-bayes.md)
  - [Linear discriminant analysis](sql/ml/lda.md)
  - [Decision trees](sql/ml/decision-tree.md)
  - [Random forests](sql/ml/random-forest.md)
  - [Gradient boosting](sql/ml/gradient-boosting.md)
  - [Models from XGBoost and LightGBM](sql/ml/import-model.md)
  - [k-means clustering](sql/ml/kmeans.md)
  - [Principal component analysis](sql/ml/pca.md)
  - [Preparing inputs](sql/ml/preparation.md)
  - [Metrics](sql/ml/metrics.md)
- [INSERT, UPDATE, DELETE and MERGE](sql/dml.md)
- [CREATE, ALTER and DROP](sql/ddl.md)
- [Triggers](sql/triggers.md)
- [Databases and transactions](sql/databases.md)
- [Other statements](sql/other.md)

# Function reference

- [Functions](functions/README.md)
  - [Text](functions/text.md)
  - [Numeric](functions/numeric.md)
  - [Date and time](functions/date.md)
  - [List and array](functions/list.md)
  - [Struct](functions/struct.md)
  - [Map](functions/map.md)
  - [Union](functions/union.md)
  - [Variant](functions/variant.md)
  - [JSON](functions/json.md)
  - [Blob](functions/blob.md)
  - [Bit string](functions/bit.md)
  - [Enum](functions/enum.md)
  - [Geometry](functions/geometry.md)
  - [Aggregate](functions/aggregate.md)
  - [Window](functions/window.md)
  - [PostgreSQL compatibility](functions/postgres.md)
  - [Utility](functions/utility.md)
  - [Not yet described](functions/undescribed.md)

# Configuration

- [Settings](config/settings.md)
- [PRAGMA statements](config/pragmas.md)
- [Memory, threads and temporary files](config/resources.md)

# Storage and performance

- [The database file](storage/file.md)
- [A database file that doesn't open](storage/damaged.md)
- [Compression](storage/compression.md)
- [Performance tips](storage/performance.md)

# Extensions

- [Built-in extensions](extensions/built-in.md)
- [Writing an extension](extensions/writing.md)
- [Tutorial: a file format extension](extensions/file-format.md)

# More

- [Benchmarks](more/benchmarks.md)
- [Release notes](more/release-notes.md)
- [Internals for contributors](more/internals.md)
