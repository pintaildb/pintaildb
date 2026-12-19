//! A chain of joins whose build sides are each large enough to be compressed (`CompressComparisonJoin`): each join
//! puts its columns under a new binding, and an operator above the chain that reads a column from below the first
//! join has to find it under the binding of the last. Before phase 741 it found the first join's binding, which no
//! longer existed, and planning panicked ("a column of the child").

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect()
        })
        .collect()
}

#[test]
fn chained_compressed_joins_keep_their_columns() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    rows(
        &mut c,
        "CREATE TABLE p AS SELECT i AS id, i % 3000000 AS a, i % 2500000 AS b, i % 2000000 AS c FROM range(4000000) r(i)",
    );
    for t in ["x", "y", "z"] {
        rows(
            &mut c,
            &format!("CREATE TABLE {t} AS SELECT i * 2 AS k, i % 1000 AS v FROM range(1200000) r(i)"),
        );
    }
    let query = "SELECT count(*), count(x.k), count(y.k), count(z.k), sum(x.v), sum(y.v), sum(z.v), sum(p.id) \
                 FROM p LEFT JOIN x ON p.a = x.k LEFT JOIN y ON p.b = y.k LEFT JOIN z ON p.c = z.k";
    let inner = query.replace("LEFT JOIN", "JOIN");
    for threads in [1, 8] {
        rows(&mut c, &format!("SET threads = {threads}"));
        // the same rows without compressing
        rows(&mut c, "SET disabled_optimizers = 'compressed_materialization'");
        let expected = (rows(&mut c, query), rows(&mut c, &inner));
        rows(&mut c, "SET disabled_optimizers = ''");
        assert_eq!(rows(&mut c, query), expected.0, "threads {threads}");
        assert_eq!(rows(&mut c, &inner), expected.1, "inner, threads {threads}");
    }
}
