//! `pintaildb_functions()` lists every function the binder knows: those of the typed registry, and the ones bound by
//! name that `listed_functions.tsv` holds. Each listed one binds, and each of the baseline's functions that isn't
//! listed doesn't, so a function ported later fails here until it is listed.

use pintaildb::Database;
use std::collections::HashSet;

const LISTED: &str = include_str!("../../pintaildb-core/src/planner/binder/listed_functions.tsv");
const BASELINE: &str = include_str!("../../pintaildb-core/src/planner/binder/builtin_function_names.tsv");

/// Whether pintail binds `name` as a function of `kind`: a call with none, one or two arguments that fails neither
/// with "Function with name ... does not exist" nor with "not yet ported". A name that isn't ported at all says
/// so whatever its arguments.
fn binds(kind: &str, name: &str) -> bool {
    let quoted = format!("\"{}\"", name.replace('"', "\"\""));
    let lower = name.to_lowercase();
    for arity in 0..3 {
        let values: &[&str] = if matches!(name, "range" | "generate_series") {
            &["1", "2"]
        } else {
            &["'a'", "'b'"]
        };
        let arguments = values[..arity].join(", ");
        let sql = match kind {
            "pragma" if arity == 0 => format!("PRAGMA {quoted}"),
            "pragma" => format!("PRAGMA {quoted}({arguments})"),
            "table" | "table_macro" => format!("SELECT * FROM {quoted}({arguments}) LIMIT 0"),
            _ => format!("SELECT {quoted}({arguments})"),
        };
        // a database of its own: a pragma may change settings
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let message = match connection.query(&sql) {
            Ok(_) => return true,
            Err(error) => error.to_string().to_lowercase(),
        };
        if message.contains(&format!("{lower} is not yet ported")) {
            return false;
        }
        if message.contains(&format!("function with name {lower} does not exist"))
            || ["not yet ported", "not implemented", "not supported"]
                .iter()
                .any(|m| message.contains(m))
        {
            continue;
        }
        return true;
    }
    false
}

fn listed_lines() -> impl Iterator<Item = (&'static str, &'static str)> {
    LISTED.lines().filter(|line| !line.starts_with('#')).map(|line| {
        let mut fields = line.split('\t');
        (fields.next().unwrap(), fields.next().unwrap())
    })
}

#[test]
fn every_function_of_the_list_binds() {
    let names: HashSet<_> = listed_lines().collect();
    let unbound: Vec<_> = names.iter().filter(|(kind, name)| !binds(kind, name)).collect();
    assert!(unbound.is_empty(), "listed but not bound: {unbound:?}");
}

#[test]
fn pintaildb_functions_lists_them_once() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for (kind, name) in [
        ("scalar", "array_cat"),
        ("scalar", "list_transform"),
        ("scalar", "json_extract"),
        ("table", "read_csv"),
        ("table", "range"),
        ("pragma", "version"),
    ] {
        let sql = format!(
            "SELECT count(*) FROM pintaildb_functions() WHERE function_type = '{kind}' AND function_name = '{name}'"
        );
        let count: i64 = connection
            .query(&sql)
            .unwrap()
            .value(0, 0)
            .try_to_string()
            .unwrap()
            .parse()
            .unwrap();
        assert!(count > 0, "{kind} {name} isn't listed");
    }
    // a name and kind comes from the registry or from the file, not both
    let sql = "SELECT count(*) FROM (SELECT function_name, parameter_types FROM pintaildb_functions() \
               WHERE function_type IN ('scalar', 'aggregate') GROUP BY ALL HAVING count(*) > 1 \
               AND count(DISTINCT function_type) > 1)";
    let doubled = connection.query(sql).unwrap().value(0, 0).try_to_string().unwrap();
    assert_eq!(doubled, "0");
}

#[test]
fn every_function_that_binds_is_listed() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let result = connection
        .query("SELECT DISTINCT function_type, function_name FROM pintaildb_functions()")
        .unwrap();
    let mut scalar = HashSet::new();
    let mut table = HashSet::new();
    let mut pragma = HashSet::new();
    for row in 0..result.row_count() {
        let kind = result.value(0, row).try_to_string().unwrap();
        let name = result.value(1, row).try_to_string().unwrap();
        match kind.as_str() {
            "table" | "table_macro" => table.insert(name),
            "pragma" => pragma.insert(name),
            _ => scalar.insert(name),
        };
    }
    let mut missing = Vec::new();
    for line in BASELINE.lines() {
        let Some((set, name)) = line.split_once('\t') else {
            continue;
        };
        // operators and internal functions are no names to complete
        if !name.starts_with(|c: char| c.is_ascii_alphabetic()) || name.starts_with("__") {
            continue;
        }
        let listed = match set {
            "table" => &table,
            "pragma" => &pragma,
            _ => &scalar,
        };
        if !listed.contains(name) && binds(set, name) {
            missing.push(format!("{set} {name}"));
        }
    }
    assert!(
        missing.is_empty(),
        "these bind but pintaildb_functions() doesn't list them: {missing:?}"
    );
}
