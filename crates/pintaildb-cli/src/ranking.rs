//! Which of the suggestions of `sql_auto_complete` Tab offers, and in which order. The function lists all that the
//! grammar takes at the cursor, down to operators and functions of the system; at a prompt, the user's own columns and
//! tables come first, and what is hardly meant is left out where anything better is found.

use crate::completion::Completion;
use std::collections::{HashMap, HashSet};

/// `suggestion_type`, in the order Tab lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Column,
    /// a table or view of the user
    Table,
    Function,
    Type,
    /// a database or a schema
    Schema,
    TableFunction,
    /// a table or view of the system, or a table function where the grammar takes it for a table
    SystemTable,
    /// a setting, a pragma, a file
    Other,
    Keyword,
}

impl Kind {
    pub fn new(suggestion_type: &str) -> Self {
        match suggestion_type {
            "column" => Kind::Column,
            // `rank` tells the user's from the others
            "table" => Kind::SystemTable,
            "table_function" => Kind::TableFunction,
            "scalar_function" => Kind::Function,
            "type" => Kind::Type,
            "catalog" | "schema" => Kind::Schema,
            "keyword" => Kind::Keyword,
            _ => Kind::Other,
        }
    }

    /// What the list shows beside the name.
    fn label(self) -> &'static str {
        match self {
            Kind::Column => "column",
            Kind::Table => "table",
            Kind::Function => "function",
            Kind::Type => "type",
            Kind::Schema => "schema",
            Kind::TableFunction => "table function",
            Kind::SystemTable => "system",
            Kind::Other | Kind::Keyword => "",
        }
    }
}

/// What the shell knows of the database and the query.
#[derive(Default)]
pub struct Known {
    /// the names of the user's tables and views
    pub tables: Vec<String>,
    /// the columns of the tables the query reads, with their types; empty when not all of them are known
    pub columns: Vec<(String, String)>,
}

/// Keywords that are no reserved words but are meant as keywords where a name may be written.
const KEYWORDS_AMONG_NAMES: [&str; 13] = [
    "cast", "coalesce", "columns", "exists", "extract", "grouping", "if", "interval", "nullif", "row", "struct",
    "try_cast", "values",
];

/// The databases and schemas that are always there.
const SYSTEM_SCHEMAS: [&str; 6] = ["information_schema", "main", "memory", "pg_catalog", "system", "temp"];

/// A suggestion's name in lower case, without quotes and what follows it.
fn name(completion: &Completion) -> String {
    let text = completion.text.trim_end_matches([' ', '.']);
    let name = text.strip_prefix('"').and_then(|text| text.strip_suffix('"'));
    name.unwrap_or(text).replace("\"\"", "\"").to_lowercase()
}

/// Leaves out what `keep` refuses, unless that is everything.
fn prefer(found: &mut Vec<(Kind, Completion)>, keep: impl Fn(&(Kind, Completion)) -> bool) {
    if found.iter().any(&keep) {
        found.retain(keep);
    }
}

/// The suggestions for `line` that Tab offers, best first.
pub fn rank(mut found: Vec<(Kind, Completion)>, known: &Known, line: &str) -> Vec<Completion> {
    let tables: HashSet<String> = known.tables.iter().map(|table| table.to_lowercase()).collect();
    for (kind, completion) in &mut found {
        if *kind == Kind::SystemTable && tables.contains(&name(completion)) {
            *kind = Kind::Table;
        }
    }
    let offers = |kinds: &[Kind]| found.iter().any(|(kind, _)| kinds.contains(kind));
    let in_expression = offers(&[Kind::Column, Kind::Function]);
    let takes_table = !in_expression && offers(&[Kind::Table, Kind::TableFunction, Kind::SystemTable]);
    let word = |completion: &Completion| {
        let word = line[completion.start..].to_lowercase();
        word.trim_start_matches('"').to_string()
    };

    // `"!="` and `+`
    prefer(&mut found, |(_, completion)| {
        name(completion).starts_with(|c: char| c.is_alphanumeric() || c == '_')
    });
    // names that only contain what was typed, or resemble it
    prefer(&mut found, |(_, completion)| {
        name(completion).starts_with(&word(completion))
    });
    if in_expression || takes_table {
        // a word that is no name in SQL: `ordinality` where a table is meant
        prefer(&mut found, |(kind, completion)| {
            let name = name(completion);
            *kind != Kind::Keyword
                || pintaildb_parser::keywords::is_reserved(&name)
                || KEYWORDS_AMONG_NAMES.contains(&name.as_str())
        });
    }
    let mut positions: HashMap<String, usize> = HashMap::new();
    for (at, (column, _)) in known.columns.iter().enumerate() {
        positions.entry(column.to_lowercase()).or_insert(at);
    }
    let of_the_query = |completion: &Completion| positions.get(&name(completion)).copied();
    if in_expression && !known.columns.is_empty() {
        // columns of tables that the query does not read
        prefer(&mut found, |(kind, completion)| {
            *kind != Kind::Column || of_the_query(completion).is_some()
        });
    }
    let nothing_typed = found.iter().all(|(_, completion)| word(completion).is_empty());
    if nothing_typed && in_expression {
        // hundreds of functions fit everywhere
        prefer(&mut found, |(kind, _)| {
            *kind == Kind::Column || (known.columns.is_empty() && *kind == Kind::Table)
        });
    } else if nothing_typed && takes_table {
        prefer(&mut found, |(kind, completion)| {
            *kind == Kind::Table || (*kind == Kind::Schema && !SYSTEM_SCHEMAS.contains(&name(completion).as_str()))
        });
    } else if takes_table {
        let typed_a_table = found.iter().any(|(kind, _)| *kind == Kind::Table);
        prefer(&mut found, |(kind, _)| !typed_a_table || *kind != Kind::Keyword);
    }

    // (the sort is stable: what ties stays in alphabetical order)
    found.sort_by_key(|(kind, completion)| {
        let position = if *kind == Kind::Column {
            of_the_query(completion)
        } else {
            None
        };
        (completion.score, *kind, position.unwrap_or(usize::MAX))
    });
    found
        .into_iter()
        .map(|(kind, mut completion)| {
            completion.label = match of_the_query(&completion) {
                Some(at) if kind == Kind::Column => known.columns[at].1.to_lowercase(),
                _ => kind.label().to_string(),
            };
            completion
        })
        .collect()
}
