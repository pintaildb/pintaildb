//! No two operators of an optimized plan have the same table index: a pass that renumbers columns by
//! their binding would otherwise move the columns of both. The filter pushdown that the CTE filter
//! pusher runs on a CTE's definition numbers the projections it adds from the whole plan.

use pintaildb::{Connection, Database};

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The table indexes of the operators of a plan as `json_serialize_plan` writes it optimized, where the
/// column references are positions and every `table_index` is an operator's.
fn table_indexes(json: &str) -> Vec<u64> {
    json.split("\"table_index\":")
        .skip(1)
        .filter_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

const QUERIES: &[&str] = &[
    // the filter goes below the projection that computes k, past the one of v, which can fail
    "WITH c AS MATERIALIZED (SELECT i + 1 AS k, CASE WHEN i = 0 THEN error('x') ELSE i END AS v FROM r) \
     SELECT sum(v) FROM c WHERE k = 2",
    "WITH c AS MATERIALIZED (SELECT i + 1 AS k, i * 10 AS v, i * 100 AS w FROM r) \
     SELECT a.w, b.v FROM c a JOIN c b ON a.k = b.k WHERE a.k = 2 AND b.k = 2",
];

#[test]
fn cte_filter_pushdown_keeps_table_indexes_unique() {
    let db = Database::open_in_memory().unwrap();
    let mut c = db.connect().unwrap();
    c.query("CREATE TABLE r AS SELECT i FROM range(10) t(i)").unwrap();
    for query in QUERIES {
        let quoted = query.replace('\'', "''");
        let json = value(
            &mut c,
            &format!("SELECT json_serialize_plan('{quoted}', optimize := true)"),
        );
        let mut indexes = table_indexes(&json);
        assert!(!indexes.is_empty(), "{query}: no table index in {json}");
        indexes.sort_unstable();
        let repeated: Vec<u64> = indexes.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]).collect();
        assert!(
            repeated.is_empty(),
            "{query}: table indexes {repeated:?} defined twice in {json}"
        );
    }
    assert_eq!(value(&mut c, QUERIES[0]), "1");
    assert_eq!(value(&mut c, QUERIES[1]), "100");
}
