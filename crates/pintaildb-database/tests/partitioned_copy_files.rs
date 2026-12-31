//! Which files a partitioned COPY TO writes, and the rows of each, are the same on every run: with few files open at a time,
//! a partition gets another file each time others were written in between.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::Path;

#[test]
fn the_same_files_on_every_run() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("partitioned_copy_files");
    let folder = folder.to_str().unwrap().replace('\\', "/");
    let mut connection = ClientContext::new(DatabaseInstance::new());
    for setting in [
        "threads = 8",
        "partitioned_write_flush_threshold = 64",
        "partitioned_write_max_open_files = 1",
    ] {
        connection.query(&format!("SET {setting}")).unwrap();
    }
    let mut run = |sql: &str| {
        connection
            .query(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
            .value(0, 0)
            .try_to_string()
            .unwrap()
    };
    let mut first = None;
    for _ in 0..200 {
        run(&format!(
            "COPY (SELECT i % 5 AS p, i AS v FROM range(10000) t(i)) TO '{folder}' \
             (FORMAT parquet, PARTITION_BY (p), OVERWRITE)"
        ));
        let files = run(&format!(
            "SELECT string_agg(f, ' ' ORDER BY f) FROM (SELECT filename || ':' || count(*) || ':' || sum(v) AS f \
             FROM read_parquet('{folder}/*/*.parquet', filename = true) GROUP BY filename)"
        ));
        let partitions = run(&format!(
            "SELECT count(*) FROM (SELECT p FROM read_parquet('{folder}/*/*.parquet', filename = true) \
             GROUP BY p HAVING count(DISTINCT filename) > 1 AND count(*) = 2000)"
        ));
        assert_eq!(partitions, "5", "{files}");
        assert_eq!(&files, first.get_or_insert_with(|| files.clone()));
    }
}
