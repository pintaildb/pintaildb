//! Windows with PARTITION BY whose rows are more than the memory limit has room for write them to files, and give what
//! they give without a limit, to the last digit.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| format!("{:?}", result.value(column, row)))
                .collect()
        })
        .collect()
}

/// What windows hold in memory, and in files.
fn held(connection: &mut Connection) -> (usize, usize) {
    let sql = "SELECT memory_usage_bytes, temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'WINDOW'";
    let result = connection.query(sql).unwrap();
    let bytes = |column| result.value(column, 0).try_to_string().unwrap().parse().unwrap();
    (bytes(0), bytes(1))
}

struct Spilling {
    database: Database,
    directory: std::path::PathBuf,
}

impl Spilling {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("pintail-window-spill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        Self {
            database: Database::open_in_memory().unwrap(),
            directory,
        }
    }

    fn connect(&self) -> Connection {
        let mut connection = self.database.connect().unwrap();
        let directory = format!("SET temp_directory = '{}'", self.directory.display());
        connection.query(&directory).unwrap();
        connection
    }

    fn files(&self) -> usize {
        std::fs::read_dir(&self.directory).map_or(0, |files| files.count())
    }
}

impl Drop for Spilling {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

const TABLE: &str = "CREATE TABLE t AS SELECT i, i * 7919 % 5003 AS k,
    CASE WHEN i % 11 = 0 THEN NULL ELSE 'a text that is not short, ' || i % 701 END AS s,
    CASE i % 5 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN 0.0::DOUBLE WHEN 2 THEN -0.0::DOUBLE ELSE i % 3 END AS z,
    (i * 0.1)::DOUBLE / 3 AS d, i % 97 AS o, [i % 13, NULL] AS l, INTERVAL (i % 40) DAY AS v FROM range(60000) r(i)";

/// Each is of all rows, whose windows are to be compared: with keys that repeat, in the orders the input has or not.
const WINDOWS: [&str; 16] = [
    "row_number() OVER (PARTITION BY k ORDER BY o)",
    "row_number() OVER (PARTITION BY k)",
    "rank() OVER (PARTITION BY s ORDER BY o DESC), dense_rank() OVER (PARTITION BY s ORDER BY o DESC, k)",
    "sum(d) OVER (PARTITION BY s ORDER BY o)",
    "sum(d) OVER (PARTITION BY z), avg(d) OVER (PARTITION BY z ORDER BY i)",
    "avg(d) OVER (PARTITION BY k ORDER BY i ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING)",
    "count(*) OVER (PARTITION BY k ORDER BY o RANGE BETWEEN 10 PRECEDING AND 5 FOLLOWING)",
    "lag(s, 2, 'none') OVER (PARTITION BY k ORDER BY i DESC), lead(i) OVER (PARTITION BY k ORDER BY i DESC)",
    "string_agg(s, '-') OVER (PARTITION BY k ORDER BY i ROWS 2 PRECEDING)",
    "count(DISTINCT o) OVER (PARTITION BY s), median(d) OVER (PARTITION BY k)",
    "sum(i) FILTER (WHERE o > 50) OVER (PARTITION BY l ORDER BY i)",
    "first_value(d) OVER (PARTITION BY v, z ORDER BY o, i), ntile(7) OVER (PARTITION BY v, z ORDER BY o, i)",
    "percent_rank() OVER (PARTITION BY i % 2 ORDER BY d), cume_dist() OVER (PARTITION BY i % 2 ORDER BY d)",
    "sum(d) OVER (PARTITION BY 1 ORDER BY i)",
    "max(s) OVER (PARTITION BY k ORDER BY i), row_number() OVER (PARTITION BY o ORDER BY i), sum(k) OVER (ORDER BY i)",
    "sum(k) OVER (PARTITION BY i // 100 ORDER BY i)",
];

#[test]
fn windows_past_the_limit_give_the_same() {
    let spilling = Spilling::new("same");
    let mut connection = spilling.connect();
    connection.query(TABLE).unwrap();
    // the rows of a join, of a union and of one thread come to the window in other ways than those of a table
    let sources = [
        "t",
        "(SELECT * FROM t WHERE i < 30000 UNION ALL SELECT * FROM t WHERE i >= 30000)",
        "(SELECT * FROM t ORDER BY i LIMIT 59000)",
    ];
    for (at, window) in WINDOWS.iter().enumerate() {
        let source = sources[at % sources.len()];
        let sql = format!("SELECT i, {window} FROM {source} ORDER BY i");
        let mut answers = Vec::new();
        for (threads, limit, forced) in [
            (4, "4GB", false),
            (4, "4GB", true),
            (1, "8MB", false),
            (8, "8MB", false),
        ] {
            for set in [
                format!("threads = {threads}"),
                format!("memory_limit = '{limit}'"),
                format!("debug_force_external = {forced}"),
            ] {
                connection.query(&format!("SET {set}")).unwrap();
            }
            answers.push((rows(&mut connection, &sql), threads, limit, forced));
        }
        let expected = answers[0].0.clone();
        assert!(expected.len() >= 59000);
        for (answer, threads, limit, forced) in answers {
            if let Some(row) = (0..expected.len()).find(|&row| answer.get(row) != Some(&expected[row])) {
                let (is, not) = (answer.get(row), &expected[row]);
                panic!("{threads} threads, {limit}, forced {forced}: {sql}: {is:?}, not {not:?}");
            }
        }
        assert_eq!(spilling.files(), 0, "{sql}");
    }
}

/// The rows are in files while they leave, no more of them in memory than the limit has room for, and nothing is left
/// of them after the query, nor after an error or an interrupt.
#[test]
fn files_go_away_with_the_query() {
    let spilling = Spilling::new("files");
    let mut connection = spilling.connect();
    let mut other = spilling.connect();
    connection.query("SET memory_limit = '30MB'").unwrap();
    let window = |value: &str, count: usize| {
        format!("SELECT i, row_number() OVER (PARTITION BY {value} ORDER BY i DESC) AS r FROM range({count}) t(i)")
    };
    for threads in [1, 4] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        let (mut most, mut stored, mut calls, mut count) = (0, 0, 0, 0);
        connection
            .query_stream(&window("i % 1000", 3_000_000), |chunk| {
                count += chunk.len();
                calls += 1;
                if calls % 50 == 1 {
                    let (memory, files) = held(&mut other);
                    most = most.max(memory);
                    stored = stored.max(files);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 3_000_000);
        assert!(stored > 30 << 20, "{threads} threads: {stored} bytes in files");
        assert!(most <= 30_000_000, "{threads} threads: {most} bytes in memory");
        assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "{threads} threads");
    }

    let wrong = window(
        "CAST(CASE WHEN i = 2900000 THEN 'x' ELSE '1' END AS INTEGER)",
        3_000_000,
    );
    let error = connection.query(&wrong).expect_err("not a number").to_string();
    assert!(error.contains("Conversion Error"), "{error}");
    assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "an error");

    let handle = connection.interrupt_handle();
    let directory = spilling.directory.clone();
    let interrupt = std::thread::spawn(move || {
        // once there are files, or after a while in any case
        for _ in 0..3000 {
            if std::fs::read_dir(&directory).map_or(0, |files| files.count()) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        handle.interrupt();
    });
    let query = format!("SELECT max(r) FROM ({})", window("i % 1000", 50_000_000));
    let error = connection.query(&query).expect_err("interrupted").to_string();
    interrupt.join().unwrap();
    assert!(error.contains("Interrupt"), "{error}");
    assert_eq!((held(&mut other), spilling.files()), ((0, 0), 0), "an interrupt");
}
