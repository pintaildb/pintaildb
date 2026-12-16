//! Tests of strings read with their dictionary, and the plans and joins around them, must give the rows the same
//! tests of the same rows in memory give: a prefix, suffix or substring test, its NOT, and a comparison, each once
//! per entry of the dictionary (with NULLs among the entries and as the pattern); the filters of a scan with an IN
//! list, which go below the MARK join of the list; a MARK, SEMI or ANTI join on an integer key with NULLs on either
//! side; and the groups of an aggregate on one thread, with few groups and with more than its table holds at once.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows: Vec<Vec<String>> = (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    result
                        .value(column, row)
                        .try_to_string()
                        .unwrap_or_else(|_| "NULL".into())
                })
                .collect()
        })
        .collect();
    rows.sort();
    rows
}

fn fill(connection: &mut Connection) {
    for sql in [
        // strings of few values, some longer than a short string, some NULL; small integer keys, some NULL
        "CREATE TABLE t AS SELECT i AS id, \
           CASE WHEN i % 17 = 0 THEN NULL \
                ELSE ['ECONOMY ANODIZED STEEL', 'MEDIUM POLISHED TIN', 'MEDIUM BRUSHED COPPER', 'Brand#45', 'Brand#12', \
                      'abc', 'ab', '', 'PROMO PLATED BRASS', 'STANDARD POLISHED BRASS'][i % 10 + 1] END AS s, \
           CASE WHEN i % 23 = 0 THEN NULL ELSE i % 60 END::INTEGER AS k, \
           i % 97 AS g \
         FROM range(150000) r(i)",
        // build keys of a MARK join, with a NULL
        "CREATE TABLE b AS SELECT * FROM (VALUES (3), (9), (14), (NULL), (45)) v(k)",
        "CREATE TABLE b2 AS SELECT * FROM (VALUES (3), (9), (14), (45)) v(k)",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

const QUERIES: &[&str] = &[
    "SELECT id FROM t WHERE s LIKE 'MEDIUM%'",
    "SELECT id FROM t WHERE s NOT LIKE 'MEDIUM POLISHED%'",
    "SELECT id FROM t WHERE s LIKE '%BRASS'",
    "SELECT id FROM t WHERE s LIKE '%POLISHED%'",
    "SELECT id FROM t WHERE NOT (s LIKE '%POLISHED%')",
    "SELECT id FROM t WHERE s <> 'Brand#45'",
    "SELECT id FROM t WHERE s = 'ab' OR s = ''",
    "SELECT id, s LIKE 'ab%', NOT (s LIKE 'ab%'), starts_with(s, NULL), s <> 'abc' FROM t",
    "SELECT id FROM t WHERE starts_with(s, NULL) IS NULL AND id % 1000 = 0",
    // the filters of the scan go below the MARK join of the list
    "SELECT id FROM t WHERE s <> 'Brand#45' AND s NOT LIKE 'MEDIUM POLISHED%' \
       AND k IN (49, 14, 23, 45, 19, 3, 36, 9)",
    "SELECT id FROM t WHERE s <> 'Brand#45' AND (k IN (49, 14, 23, 45, 19, 3, 36, 9) OR s = 'abc')",
    "SELECT id FROM t WHERE k NOT IN (49, 14, 23, 45, 19, 3, 36, 9) AND s LIKE '%BRASS'",
    "SELECT count(*), count(s), max(s), sum(k) FROM t WHERE s <> 'Brand#45' AND s NOT LIKE 'MEDIUM POLISHED%' \
       AND k IN (49, 14, 23, 45, 19, 3, 36, 9)",
    // MARK, SEMI and ANTI joins on an integer key, with a NULL among the build keys and without
    "SELECT id, k IN (SELECT k FROM b) FROM t",
    "SELECT id, k IN (SELECT k FROM b2) FROM t",
    "SELECT id, k NOT IN (SELECT k FROM b2) FROM t",
    "SELECT id FROM t WHERE k IN (SELECT k FROM b2)",
    "SELECT id FROM t WHERE k NOT IN (SELECT k FROM b2)",
    "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM b WHERE b.k = t.k)",
    "SELECT id FROM t WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = t.k)",
    // groups of one thread: few of them, and more than the table of a thread holds at once
    "SELECT s, k, count(*), sum(id) FROM t GROUP BY s, k",
    "SELECT id % 100000 AS m, count(*), min(s) FROM t GROUP BY m",
    "SELECT s, count(DISTINCT k) FROM t GROUP BY s",
];

fn answers(database: &Database, threads: usize, rewrite: impl Fn(&str) -> String) -> Vec<Vec<Vec<String>>> {
    let mut connection = database.connect().unwrap();
    connection.query(&format!("SET threads = {threads}")).unwrap();
    QUERIES.iter().map(|sql| rows(&mut connection, &rewrite(sql))).collect()
}

/// `sql` with the columns `s` and `k` as expressions of them: strings that are not read with their dictionary, and
/// keys that are not a column of the scan.
fn slow(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'.';
    let mut out = String::new();
    let mut quoted = false;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\'' {
            quoted = !quoted;
        }
        let alone = !quoted && (i == 0 || !word(bytes[i - 1])) && bytes.get(i + 1).is_none_or(|&next| !word(next));
        match b {
            b's' if alone => out.push_str("(s || '')"),
            b'k' if alone => out.push_str("(k + 0)"),
            _ => out.push(b as char),
        }
    }
    out
}

#[test]
fn dictionary_predicates_match_memory() {
    let memory = Database::open_in_memory().unwrap();
    fill(&mut memory.connect().unwrap());
    let want = answers(&memory, 1, slow);
    for threads in [1, 4] {
        for ((sql, got), want) in QUERIES.iter().zip(answers(&memory, threads, str::to_string)).zip(&want) {
            assert_eq!(&got, want, "in memory, {threads} threads: {sql}");
        }
    }

    let directory = std::env::temp_dir().join(format!("pintail-dictionary-predicates-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("dictionary_predicates.db");
    let _ = std::fs::remove_file(&path);
    {
        let database = Database::open(&path, false).unwrap();
        fill(&mut database.connect().unwrap());
        database.connect().unwrap().query("CHECKPOINT").unwrap();
    }
    let file = Database::open(&path, true).unwrap();
    for threads in [1, 4] {
        for ((sql, got), want) in QUERIES.iter().zip(answers(&file, threads, str::to_string)).zip(&want) {
            assert_eq!(&got, want, "from a file, {threads} threads: {sql}");
        }
    }
    drop(file);
    let _ = std::fs::remove_dir_all(&directory);
}
