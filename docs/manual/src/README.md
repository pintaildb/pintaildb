# PintailDB

PintailDB is an analytical SQL database that runs inside your program. There is no server to install or
run: a database is a single file, or lives in memory, and queries run on every core of the machine.

```sql,no-run
SELECT city, count(*) AS orders, sum(amount) AS revenue
FROM 'orders/*.parquet'
GROUP BY city
ORDER BY revenue DESC
LIMIT 5;
```

Use it from the `pintaildb` shell, a notebook in the browser, Python, Rust or C, or run it as a server that
Postgres clients and Arrow Flight SQL clients connect to.

## Where to start

- New to PintailDB? Read [What is PintailDB](introduction/what-is-pintaildb.md), then
  [Install](getting-started/install.md).
- Looking for a function or a statement? Use the search box (press <kbd>S</kbd>) or the sections on the left.
- Got an error, or a result you didn't expect? See [Troubleshooting](getting-started/troubleshooting.md).
- Something wrong or missing in these pages? Every page has an edit button at the top right, and issues go to
  [GitHub](https://github.com/pintaildb/pintaildb/issues).
