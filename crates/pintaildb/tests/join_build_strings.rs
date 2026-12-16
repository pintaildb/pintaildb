//! A hash join gives the VARCHAR columns of its build side as vectors of their own. A grouping above it hashes,
//! matches and keeps those strings: long ones, inlined ones and NULLs, many rows to a group. The expected groups are
//! worked out here from the formulas that fill the tables.

use pintaildb::{Connection, Database};

const CUSTOMERS: i64 = 20_000;
const ORDERS: i64 = 150_000;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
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
        .collect()
}

/// The name of customer `c`: longer than a string inlines, or NULL for every 97th.
fn name(c: i64) -> Option<String> {
    (c % 97 != 0).then(|| format!("Customer#{c:09}"))
}

/// The address of customer `c`: short enough to inline for some, long for others.
fn address(c: i64) -> String {
    if c % 3 == 0 {
        format!("a{}", c % 100)
    } else {
        format!("an address of customer {c} that is long")
    }
}

#[test]
fn groups_of_joined_build_strings() {
    for threads in [1, 4] {
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection
            .query(&format!(
                "CREATE TABLE customer AS SELECT c, \
                 CASE WHEN c % 97 = 0 THEN NULL ELSE 'Customer#' || lpad(CAST(c AS VARCHAR), 9, '0') END AS name, \
                 CASE WHEN c % 3 = 0 THEN 'a' || (c % 100) \
                 ELSE 'an address of customer ' || c || ' that is long' END AS address \
                 FROM range({CUSTOMERS}) r(c)"
            ))
            .unwrap();
        connection
            .query(&format!(
                "CREATE TABLE orders AS SELECT o, (o * 7919) % {CUSTOMERS} AS customer, o % 1000 AS price \
                 FROM range({ORDERS}) r(o)"
            ))
            .unwrap();
        connection.query(&format!("SET threads = {threads}")).unwrap();
        // orders of a fifth of the customers: the customers are the build side
        let got = rows(
            &mut connection,
            "SELECT c, name, address, count(*), sum(price) FROM orders JOIN customer ON customer = c \
             WHERE c % 5 = 1 GROUP BY c, name, address ORDER BY c",
        );
        let mut groups = std::collections::BTreeMap::<i64, (i64, i64)>::new();
        for o in 0..ORDERS {
            let c = (o * 7919) % CUSTOMERS;
            if c % 5 == 1 {
                let group = groups.entry(c).or_default();
                group.0 += 1;
                group.1 += o % 1000;
            }
        }
        let want: Vec<Vec<String>> = groups
            .into_iter()
            .map(|(c, (count, sum))| {
                vec![
                    c.to_string(),
                    name(c).unwrap_or_else(|| "NULL".into()),
                    address(c),
                    count.to_string(),
                    sum.to_string(),
                ]
            })
            .collect();
        assert_eq!(got.len(), want.len(), "threads {threads}");
        assert!(got == want, "threads {threads}: the groups differ");

        // grouped by the strings alone, NULL names one group
        let got = rows(
            &mut connection,
            "SELECT name IS NULL, count(DISTINCT address), count(*) FROM orders JOIN customer ON customer = c \
             GROUP BY name IS NULL ORDER BY 1",
        );
        let nulls = (0..ORDERS).filter(|o| (o * 7919) % CUSTOMERS % 97 == 0).count();
        let null_customers = (0..CUSTOMERS).filter(|c| c % 97 == 0);
        let null_addresses: std::collections::BTreeSet<String> = null_customers.map(address).collect();
        let addresses: std::collections::BTreeSet<String> =
            (0..CUSTOMERS).filter(|c| c % 97 != 0).map(address).collect();
        assert_eq!(
            got,
            vec![
                vec![
                    "false".into(),
                    addresses.len().to_string(),
                    (ORDERS as usize - nulls).to_string()
                ],
                vec!["true".into(), null_addresses.len().to_string(), nulls.to_string()],
            ],
            "threads {threads}"
        );
    }
}
