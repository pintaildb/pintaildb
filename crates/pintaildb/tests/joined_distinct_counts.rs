//! `count(DISTINCT x)` by groups that come out of a join, which one operator counts by numbered groups: the answers are
//! those over a stored copy of the joined rows, which two aggregates count, on one thread and on eight, with room and
//! without.

use pintaildb::{Connection, Database};

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut out = String::new();
    for row in 0..result.row_count() {
        for column in 0..result.column_count() {
            let value = result.value(column, row).try_to_string();
            out.push_str(&value.unwrap_or_else(|_| "NULL".into()));
            out.push('\t');
        }
        out.push('\n');
    }
    out
}

const JOIN: &str = "sales JOIN items ON sales.item = items.id";

/// `sales`, joined with `items`, whose columns are the groups; `joined` has the same rows, stored.
fn tables(connection: &mut Connection) {
    for sql in [
        "CREATE TABLE items AS SELECT i AS id, 'brand ' || (i % 7) AS brand, \
         CASE WHEN i % 50 = 3 THEN NULL ELSE 'a longer name of a kind ' || (i % 40) END AS kind, \
         (i % 11)::INTEGER AS size, CASE WHEN i % 2 = 0 THEN 'Word' ELSE 'word' END || (i % 5) AS word, \
         'one of many ' || i AS name, i // 30 AS late FROM range(20000) t(i)",
        "CREATE TABLE sales AS SELECT (i * 7919) % 20000 AS item, \
         CASE WHEN i % 101 = 0 THEN NULL ELSE ((i * 31) % 997)::INTEGER END AS buyer, \
         (i % 200 - 100)::TINYINT AS tiny, ((i * 17) % 50000)::UINTEGER AS u, \
         CASE WHEN i % 90000 = 5 THEN 9223372036854775807 - i ELSE i % 3000 - 1500 END AS wide, \
         DATE '2020-01-01' + (i % 700)::INTEGER AS day, NULL::INTEGER AS nothing, i AS n FROM range(200000) t(i)",
        "CREATE TABLE joined AS SELECT * FROM sales JOIN items ON sales.item = items.id",
    ] {
        text(connection, sql);
    }
}

/// `select` over the join and over its stored rows, `{}` being where they come from, for each number of threads.
fn same(connection: &mut Connection, select: &str) {
    text(connection, "SET threads = 8");
    let expected = text(connection, &select.replace("{}", "joined"));
    assert!(!expected.is_empty(), "{select}");
    for threads in [1, 8] {
        text(connection, &format!("SET threads = {threads}"));
        let found = text(connection, &select.replace("{}", JOIN));
        assert!(
            found == expected,
            "{threads} threads: {select}\n{found}\nagainst\n{expected}"
        );
    }
}

fn with_tables(test: impl FnOnce(&mut Connection)) {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    tables(&mut connection);
    test(&mut connection);
}

const QUERIES: &[&str] = &[
    "SELECT brand, kind, size, count(DISTINCT buyer) FROM {} GROUP BY ALL ORDER BY ALL",
    // the groups in another order than they are grouped in, and one only
    "SELECT count(DISTINCT buyer), size, brand FROM {} GROUP BY brand, size ORDER BY ALL",
    "SELECT kind, count(DISTINCT buyer) FROM {} GROUP BY kind ORDER BY ALL",
    "SELECT size, count(DISTINCT buyer) FROM {} GROUP BY size ORDER BY ALL",
    // the types of the value, negative ones, and those that do not fit
    "SELECT brand, kind, count(DISTINCT tiny) FROM {} GROUP BY ALL ORDER BY ALL",
    "SELECT brand, kind, count(DISTINCT u) FROM {} GROUP BY ALL ORDER BY ALL",
    "SELECT brand, kind, count(DISTINCT wide) FROM {} GROUP BY ALL ORDER BY ALL",
    "SELECT brand, kind, count(DISTINCT day) FROM {} GROUP BY ALL ORDER BY ALL",
    // nothing but NULLs
    "SELECT brand, kind, count(DISTINCT nothing) FROM {} GROUP BY ALL ORDER BY ALL",
    // groups that come one after another, and many of them
    "SELECT late, brand, count(DISTINCT buyer) FROM {} GROUP BY ALL ORDER BY ALL",
    "SELECT name, brand, count(DISTINCT buyer) FROM {} GROUP BY ALL ORDER BY ALL",
    "SELECT n // 30, brand, count(DISTINCT buyer) FROM {} GROUP BY ALL ORDER BY ALL LIMIT 5000",
    // expressions
    "SELECT upper(brand), size + 1, count(DISTINCT buyer % 100) FROM {} GROUP BY ALL ORDER BY ALL",
    // rows and values that a NULL tells apart
    "SELECT brand, kind, count(*), count(b) FROM (SELECT DISTINCT brand, kind, buyer AS b FROM {}) GROUP BY ALL \
     ORDER BY ALL",
    "SELECT brand, kind, count(*) FROM (SELECT brand, kind, buyer FROM {} GROUP BY ALL) GROUP BY ALL ORDER BY ALL",
    // what it leaves to others
    "SELECT brand, kind, count(DISTINCT buyer) FILTER (WHERE size > 4) FROM {} GROUP BY ALL ORDER BY ALL",
    "SELECT brand, kind, count(DISTINCT buyer), count(DISTINCT tiny), sum(DISTINCT u), count(*) FROM {} GROUP BY ALL \
     ORDER BY ALL",
    "SELECT brand, kind, size, count(DISTINCT buyer) FROM {} GROUP BY ROLLUP (brand, kind, size) ORDER BY ALL",
    "SELECT brand, size, count(DISTINCT buyer) FROM {} GROUP BY GROUPING SETS ((brand, size), (size), ()) ORDER BY ALL",
    "SELECT lower(min(word COLLATE NOCASE)), count(DISTINCT buyer) FROM {} GROUP BY word COLLATE NOCASE ORDER BY ALL",
    "SELECT brand, size, count(DISTINCT word COLLATE NOCASE) FROM {} GROUP BY ALL ORDER BY ALL",
    // no rows
    "SELECT count(*) FROM (SELECT brand, kind, count(DISTINCT buyer) FROM {} WHERE n < 0 GROUP BY ALL)",
    // over it: another count, a condition, a join
    "SELECT c, count(*) FROM (SELECT brand, kind, size, count(DISTINCT buyer) AS c FROM {} GROUP BY ALL) GROUP BY c \
     ORDER BY ALL",
    "SELECT brand, kind, count(DISTINCT buyer) AS c FROM {} WHERE buyer NOT IN (SELECT u FROM sales WHERE n < 90) \
     GROUP BY ALL HAVING c > 100 ORDER BY ALL",
];

#[test]
fn answers_are_those_of_stored_rows() {
    with_tables(|connection| {
        for query in QUERIES {
            same(connection, query);
        }
    });
}

#[test]
fn rows_past_the_memory_limit_go_to_aggregates_that_spill() {
    with_tables(|connection| {
        // each row a key of its own, more of them than there is room for
        text(
            connection,
            "CREATE TABLE many AS SELECT (i * 7919) % 20000 AS item, i::INTEGER AS buyer FROM range(3000000) t(i)",
        );
        let query = "SELECT count(*), sum(c), min(c), max(c), sum(c * size) FROM (SELECT brand, kind, size, \
                     count(DISTINCT buyer) AS c FROM many JOIN items ON item = id GROUP BY ALL)";
        let expected = text(connection, query);
        assert!(expected.contains("3000000"), "{expected}");
        for (limit, threads) in [("60MB", 1), ("60MB", 4), ("100MB", 8), ("200MB", 8)] {
            text(connection, &format!("SET memory_limit = '{limit}'"));
            text(connection, &format!("SET threads = {threads}"));
            assert_eq!(text(connection, query), expected, "{limit}, {threads} threads");
        }
    });
}

#[test]
fn values_that_come_again_and_again_are_kept_once() {
    with_tables(|connection| {
        let query =
            "SELECT brand, kind, count(DISTINCT buyer) FROM (FROM {} CROSS JOIN range(15)) GROUP BY ALL ORDER BY ALL";
        let expected = text(
            connection,
            &query.replace("{}", "joined").replace(" CROSS JOIN range(15)", ""),
        );
        for threads in [1, 8] {
            text(connection, &format!("SET threads = {threads}"));
            let rows = "sales CROSS JOIN range(15) JOIN items ON sales.item = items.id";
            let found = text(connection, &query.replace("{} CROSS JOIN range(15)", rows));
            assert!(found == expected, "{threads} threads");
        }
    });
}

/// Rows of one build row side by side, of a large build side. With several threads only the first of them is looked up; one
/// thread, which meets each build row four times, finds the groups by it. Neighbours that have the same number, NULL or text are of different groups by another column.
#[test]
fn rows_of_a_build_row_side_by_side() {
    with_tables(|connection| {
        for sql in [
            "CREATE TABLE parts AS SELECT i AS id, 'brand ' || (i // 3 % 7) AS brand, CASE WHEN i % 5 < 2 THEN NULL ELSE \
             'a longer name of a kind ' || (i // 2 % 40) END AS kind, (i % 11)::INTEGER AS size FROM range(90000) t(i)",
            "CREATE TABLE offers AS SELECT i // 4 AS part, CASE WHEN i % 97 = 0 THEN NULL ELSE ((i * 31) % 99991)::INTEGER END AS \
             buyer, i % 7 AS k FROM range(360000) t(i)",
            "CREATE TABLE offered AS SELECT * FROM offers JOIN parts ON part = id",
        ] {
            text(connection, sql);
        }
        for groups in [
            "brand, kind, size",
            "kind",
            "brand",
            "size, kind",
            "kind, k // 5",
            "upper(kind), size",
        ] {
            for condition in [
                "true",
                "k <> 3",
                "size <> 4 AND k > 1",
                "kind IS NOT NULL",
                "id % 1000 < 300",
            ] {
                let query = |from| {
                    format!(
                        "SELECT {groups}, count(DISTINCT buyer) FROM {from} WHERE {condition} GROUP BY ALL ORDER BY ALL"
                    )
                };
                let expected = text(connection, &query("offered"));
                for threads in [1, 8] {
                    text(connection, &format!("SET threads = {threads}"));
                    let found = text(connection, &query("offers JOIN parts ON part = id"));
                    assert!(
                        found == expected,
                        "{groups} {condition} {threads}\n{found}\nagainst\n{expected}"
                    );
                }
            }
        }
    });
}

#[test]
fn random_queries_give_what_stored_rows_give() {
    with_tables(|connection| {
        let groups = [
            "brand",
            "kind",
            "size",
            "word",
            "late",
            "late // 7",
            "name",
            "item % 13",
            "day",
            "n // 30",
        ];
        let values = [
            "buyer", "tiny", "u", "wide", "day", "size", "n % 77", "-buyer", "nothing",
        ];
        let mut state = 20_261_230u64;
        let mut random = |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % below
        };
        for _ in 0..60 {
            let mut keys: Vec<&str> = (0..1 + random(3)).map(|_| groups[random(groups.len())]).collect();
            keys.dedup();
            let keys = keys.join(", ");
            let (value, most) = (values[random(values.len())], 1 + random(200_000));
            let columns = keys.split(", ").enumerate().map(|(at, key)| format!("{key} AS g{at}"));
            let columns = columns.collect::<Vec<_>>().join(", ");
            // the groups' order is told whole by a hash of each row
            same(
                connection,
                &format!(
                    "SELECT count(*), sum(c), sum(hash(r) % 1000003) FROM (SELECT r, r.c AS c FROM (SELECT {columns}, \
                     count(DISTINCT {value}) AS c FROM {{}} WHERE n < {most} GROUP BY {keys}) r)"
                ),
            );
        }
    });
}

/// Groups found by the row of a large build side, through what is between the join and the count: a filter, a `NOT IN`,
/// computed groups, another join above, and a LEFT JOIN whose rows without a match are a group of NULLs. The numbers
/// counted are too many for 16 bits: a plan that narrows and widens them again counts them with two aggregates.
#[test]
fn groups_by_the_rows_of_a_large_build_side() {
    with_tables(|connection| {
        for sql in [
            "CREATE TABLE parts AS SELECT (i * 7919) % 90000 AS id, CASE WHEN i % 13 = 0 THEN NULL ELSE 'brand ' || (i % 7) \
             END AS brand, 'a longer name of a kind ' || (i % 3000) AS kind, (i % 11)::INTEGER AS size, \
             CASE WHEN i % 2 = 0 THEN 'Word' ELSE 'word' END || (i % 5) AS word FROM range(90000) t(i)",
            // some parts are not there, some are in no offer
            "CREATE TABLE offers AS SELECT (i * 104729) % 100000 AS part, CASE WHEN i % 97 = 0 THEN NULL \
             ELSE ((i * 31) % 99991)::INTEGER END AS buyer, i % 7 AS k FROM range(500000) t(i)",
            "CREATE TABLE bad AS SELECT (i * 37)::INTEGER AS buyer FROM range(2000) t(i)",
            "CREATE TABLE regions AS SELECT i AS k, 'region ' || (i % 3) AS region FROM range(7) t(i)",
        ] {
            text(connection, sql);
        }
        for (join, groups) in [
            ("offers JOIN parts ON part = id", "brand, kind, size"),
            ("offers LEFT JOIN parts ON part = id", "brand, kind, size"),
            ("offers LEFT JOIN parts ON part = id", "brand"),
            ("offers JOIN parts ON part = id", "upper(word), size // 3"),
            ("offers JOIN parts ON part = id", "word COLLATE NOCASE, brand"),
            ("offers JOIN parts ON part = id JOIN regions USING (k)", "brand, region"),
            ("offers JOIN parts ON part = id JOIN regions USING (k)", "kind"),
        ] {
            text(
                connection,
                &format!("CREATE OR REPLACE TABLE stored AS SELECT * FROM {join}"),
            );
            for condition in [
                "true",
                "buyer NOT IN (SELECT buyer FROM bad)",
                "size <> 4 AND kind NOT LIKE '%1' AND buyer NOT IN (SELECT buyer FROM bad WHERE buyer % 2 = 0)",
            ] {
                let query = |from: &str| {
                    format!(
                        "SELECT {groups}, count(DISTINCT buyer) FROM {from} WHERE {condition} GROUP BY ALL ORDER BY ALL"
                    )
                };
                let expected = text(connection, &query("stored"));
                for threads in [1, 2, 8] {
                    text(connection, &format!("SET threads = {threads}"));
                    let found = text(connection, &query(join));
                    // which spelling stands for a group without case is not defined
                    assert!(
                        found.to_lowercase() == expected.to_lowercase(),
                        "{join}, {groups}, {condition}, {threads} threads\n{found}\nagainst\n{expected}"
                    );
                }
            }
        }
    });
}
