//! Which of the suggestions of `sql_auto_complete` Tab offers, and in which order. The function lists all that the
//! grammar takes at the cursor, down to operators and functions of the system; at a prompt, the user's own columns and
//! tables come first, and what is hardly meant is left out where anything better is found.

use crate::completion::Completion;
use std::collections::HashMap;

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
            // `context_completion::find_user_tables` tells the user's from the others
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

/// What the shell knows of the query.
#[derive(Default)]
pub struct Known {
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
pub fn name(completion: &Completion) -> String {
    let text = completion.text.trim_end_matches([' ', '.']);
    let name = text.strip_prefix('"').and_then(|text| text.strip_suffix('"'));
    name.unwrap_or(text).replace("\"\"", "\"").to_lowercase()
}

/// A suggestion with its name, which is worked out once: there can be thousands.
struct Suggestion {
    kind: Kind,
    name: String,
    completion: Completion,
}

/// Leaves out what `keep` refuses, unless that is everything.
fn prefer(found: &mut Vec<Suggestion>, keep: impl Fn(&Suggestion) -> bool) {
    if found.iter().any(&keep) {
        found.retain(keep);
    }
}

/// The suggestions for `line` that Tab offers, best first.
pub fn rank(found: Vec<(Kind, Completion)>, known: &Known, line: &str) -> Vec<Completion> {
    let mut positions: HashMap<String, usize> = HashMap::new();
    for (at, (column, _)) in known.columns.iter().enumerate() {
        positions.entry(column.to_lowercase()).or_insert(at);
    }
    let mut found: Vec<Suggestion> = found
        .into_iter()
        .map(|(kind, completion)| {
            let name = name(&completion);
            Suggestion { kind, name, completion }
        })
        .collect();
    let offers = |kinds: &[Kind]| found.iter().any(|s| kinds.contains(&s.kind));
    let in_expression = offers(&[Kind::Column, Kind::Function]);
    let takes_table = !in_expression && offers(&[Kind::Table, Kind::TableFunction, Kind::SystemTable]);
    let word = |s: &Suggestion| {
        let word = line[s.completion.start..].to_lowercase();
        word.trim_start_matches('"').to_string()
    };

    // `"!="` and `+`
    prefer(&mut found, |s| {
        s.name.starts_with(|c: char| c.is_alphanumeric() || c == '_')
    });
    // names that only contain what was typed, or resemble it
    prefer(&mut found, |s| s.name.starts_with(&word(s)));
    if in_expression || takes_table {
        // a word that is no name in SQL: `ordinality` where a table is meant
        prefer(&mut found, |s| {
            s.kind != Kind::Keyword
                || pintaildb_parser::keywords::is_reserved(&s.name)
                || KEYWORDS_AMONG_NAMES.contains(&s.name.as_str())
        });
    }
    if in_expression && !known.columns.is_empty() {
        // columns of tables that the query does not read
        prefer(&mut found, |s| {
            s.kind != Kind::Column || positions.contains_key(&s.name)
        });
    }
    let nothing_typed = found.iter().all(|s| word(s).is_empty());
    if nothing_typed && in_expression {
        // hundreds of functions fit everywhere
        prefer(&mut found, |s| {
            s.kind == Kind::Column || (known.columns.is_empty() && s.kind == Kind::Table)
        });
    } else if nothing_typed && takes_table {
        prefer(&mut found, |s| {
            s.kind == Kind::Table || (s.kind == Kind::Schema && !SYSTEM_SCHEMAS.contains(&s.name.as_str()))
        });
    } else if takes_table && found.iter().any(|s| s.kind == Kind::Table) {
        prefer(&mut found, |s| s.kind != Kind::Keyword);
    }

    let position = |s: &Suggestion| match s.kind {
        Kind::Column => positions.get(&s.name).copied(),
        _ => None,
    };
    // (the sort is stable: what ties stays in alphabetical order)
    found.sort_by_key(|s| (s.completion.score, s.kind, position(s).unwrap_or(usize::MAX)));
    found
        .into_iter()
        .map(|s| {
            let label = match position(&s) {
                Some(at) => known.columns[at].1.to_lowercase(),
                None => s.kind.label().to_string(),
            };
            Completion { label, ..s.completion }
        })
        .collect()
}
