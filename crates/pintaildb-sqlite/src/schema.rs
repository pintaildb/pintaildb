//! The tables of a SQLite database: `sqlite_schema`, and what the CREATE TABLE statement of a table says about how its
//! rows are stored.

use pintaildb_common::types::LogicalType;
use pintaildb_common::{Error, ErrorKind, Result};

use crate::btree::{Rows, Stored};
use crate::file::{SqliteFile, TextEncoding};

/// `sqlite_schema` itself, which is not in its own rows.
const SCHEMA_SQL: &str = "CREATE TABLE sqlite_schema(type TEXT, name TEXT, tbl_name TEXT, rootpage INT, sql TEXT)";

/// The value a row has in a column that was added after the row was written.
#[derive(Debug, Clone, PartialEq)]
pub enum Default {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    /// an expression, which SQLite does not allow for a column added later
    Expression,
}

/// Where a column's values are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// the `INTEGER PRIMARY KEY`, which is the rowid
    Rowid,
    /// this place in the record
    Record(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    /// as declared; empty if it is not
    pub declared: String,
    pub ty: LogicalType,
    pub place: Place,
    pub default: Default,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub name: String,
    pub root: u32,
    /// a WITHOUT ROWID table, whose rows are in an index tree
    pub without_rowid: bool,
    /// the columns that are stored: a VIRTUAL generated column is not
    pub columns: Vec<Column>,
}

/// `bytes` in the encoding of the database, as text; `None` if they are not valid.
pub fn decode_text(bytes: &[u8], encoding: TextEncoding) -> Option<std::borrow::Cow<'_, str>> {
    let unit: fn([u8; 2]) -> u16 = match encoding {
        TextEncoding::Utf8 => return std::str::from_utf8(bytes).ok().map(Into::into),
        TextEncoding::Utf16Le => u16::from_le_bytes,
        TextEncoding::Utf16Be => u16::from_be_bytes,
    };
    let units = bytes.chunks_exact(2).map(|pair| unit([pair[0], pair[1]]));
    char::decode_utf16(units)
        .collect::<std::result::Result<String, _>>()
        .ok()
        .map(Into::into)
}

/// The type a declared type is read as: by SQLite's rules for the affinity of a column where they name one kind of
/// value, and by the name for dates, times and booleans, which SQLite has no kind of value for.
pub fn column_type(declared: &str) -> LogicalType {
    let lower = declared.to_ascii_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| lower.contains(part));
    if has(&["int"]) {
        LogicalType::BIGINT
    } else if has(&["char", "clob", "text"]) {
        LogicalType::VARCHAR
    } else if lower.is_empty() || has(&["blob"]) {
        LogicalType::BLOB
    } else if has(&["real", "floa", "doub", "dec", "num"]) {
        LogicalType::DOUBLE
    } else if lower.starts_with("bool") {
        LogicalType::BOOLEAN
    } else if lower == "date" {
        LogicalType::DATE
    } else if lower.starts_with("datetime") || lower.starts_with("timestamp") {
        LogicalType::TIMESTAMP
    } else {
        LogicalType::VARCHAR
    }
}

/// A row of `sqlite_schema` that is a table with rows of its own.
struct Listed {
    name: String,
    root: u32,
    sql: String,
}

fn listed(file: &SqliteFile) -> Result<Vec<Listed>> {
    let mut rows = Rows::new(1, false);
    let mut tables = Vec::new();
    while let Some(mut row) = rows.next(file)? {
        let (mut texts, mut root) = ([const { None }; 3], 0);
        // type, name, rootpage, sql
        row.values(file, &[0, 1, 3, 4], |index, value| {
            match (index, value) {
                (2, Some(Stored::Integer(page))) => root = u32::try_from(page).unwrap_or(0),
                (_, Some(Stored::Text(bytes))) if index != 2 => {
                    let text = decode_text(bytes, file.encoding()).ok_or_else(|| file.corrupt("a name is no text"))?;
                    texts[index.min(2)] = Some(text.into_owned());
                }
                _ => {}
            }
            Ok(())
        })?;
        // a virtual table has no page: a module of SQLite makes its rows
        if let [Some(kind), Some(name), Some(sql)] = texts
            && kind == "table"
            && root != 0
        {
            tables.push(Listed { name, root, sql });
        }
    }
    Ok(tables)
}

/// The names of the tables, without SQLite's own (`sqlite_sequence`, `sqlite_stat1`).
pub fn table_names(file: &SqliteFile) -> Result<Vec<String>> {
    Ok(listed(file)?
        .into_iter()
        .map(|table| table.name)
        .filter(|name| !is_internal(name))
        .collect())
}

fn is_internal(name: &str) -> bool {
    name.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("sqlite_"))
}

/// The table `name`, whose case does not matter.
pub fn find_table(file: &SqliteFile, name: &str) -> Result<Table> {
    if ["sqlite_schema", "sqlite_master"]
        .iter()
        .any(|own| own.eq_ignore_ascii_case(name))
    {
        return parse_table(name, 1, SCHEMA_SQL);
    }
    let tables = listed(file)?;
    if let Some(table) = tables.iter().find(|table| table.name.eq_ignore_ascii_case(name)) {
        return parse_table(&table.name, table.root, &table.sql);
    }
    let names: Vec<&str> = tables
        .iter()
        .map(|table| table.name.as_str())
        .filter(|name| !is_internal(name))
        .collect();
    let mut message = format!(
        "The SQLite database \"{}\" has no table \"{name}\" that can be read.",
        file.path()
    );
    if !names.is_empty() {
        message.push_str(&format!("\nIts tables: {}", names.join(", ")));
    }
    Err(Error::new(ErrorKind::Catalog, message))
}

/// A token of SQL. Names keep whether they were quoted: a quoted one is never a keyword.
#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Quoted(String),
    /// in single quotes: a string, though SQLite takes one for a name as well
    Text(String),
    Blob(Vec<u8>),
    Number(String),
    Sign(char),
}

impl Token {
    fn is(&self, keyword: &str) -> bool {
        matches!(self, Token::Word(word) if word.eq_ignore_ascii_case(keyword))
    }

    fn name(&self) -> Option<&str> {
        match self {
            Token::Word(name) | Token::Quoted(name) | Token::Text(name) => Some(name),
            _ => None,
        }
    }
}

/// The tokens of `sql`; `None` if a quote or comment does not end.
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = sql;
    while let Some(first) = rest.chars().next() {
        let after = &rest[first.len_utf8()..];
        if first.is_whitespace() {
            rest = after;
        } else if rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if rest.starts_with("/*") {
            // SQLite lets the end of the statement end one
            rest = rest[2..].find("*/").map_or("", |end| &rest[end + 4..]);
        } else if matches!(first, '"' | '`' | '\'' | '[') {
            let close = if first == '[' { ']' } else { first };
            let mut text = String::new();
            let mut inner = after;
            loop {
                let end = inner.find(close)?;
                text.push_str(&inner[..end]);
                inner = &inner[end + 1..];
                // two quotes stand for one
                if first == '[' || !inner.starts_with(close) {
                    break;
                }
                text.push(close);
                inner = &inner[1..];
            }
            rest = inner;
            tokens.push(if first == '\'' {
                Token::Text(text)
            } else {
                Token::Quoted(text)
            });
        } else if matches!(first, 'x' | 'X') && after.starts_with('\'') {
            let end = after[1..].find('\'')?;
            let digits = &after.as_bytes()[1..=end];
            let bytes = digits.chunks(2).map(|pair| {
                let high = char::from(pair[0]).to_digit(16)?;
                let low = char::from(*pair.get(1)?).to_digit(16)?;
                Some((high * 16 + low) as u8)
            });
            tokens.push(Token::Blob(bytes.collect::<Option<Vec<u8>>>()?));
            rest = &after[end + 2..];
        } else if first.is_ascii_digit() || first == '.' && after.starts_with(|c: char| c.is_ascii_digit()) {
            let mut end = 0;
            let mut before = ' ';
            for c in rest.chars() {
                let exponent_sign = matches!(c, '+' | '-') && matches!(before, 'e' | 'E') && !rest.starts_with("0x");
                if !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_') || exponent_sign) {
                    break;
                }
                end += c.len_utf8();
                before = c;
            }
            tokens.push(Token::Number(rest[..end].replace('_', "")));
            rest = &rest[end..];
        } else if first.is_alphabetic() || first == '_' || !first.is_ascii() {
            let end = rest
                .find(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric() && c != '_' && c != '$')
                .unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].to_string()));
            rest = &rest[end..];
        } else {
            tokens.push(Token::Sign(first));
            rest = after;
        }
    }
    Some(tokens)
}

/// `tokens` cut at the commas that are in no parentheses.
fn split(tokens: &[Token]) -> Vec<&[Token]> {
    let mut depth = 0i32;
    tokens
        .split(|token| {
            match token {
                Token::Sign('(') => depth += 1,
                Token::Sign(')') => depth -= 1,
                _ => {}
            }
            depth == 0 && *token == Token::Sign(',')
        })
        .collect()
}

/// How many tokens the parentheses take that `tokens` starts with, with both of them.
fn parenthesized(tokens: &[Token]) -> Option<usize> {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Sign('(') => depth += 1,
            Token::Sign(')') => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(index + 1);
        }
    }
    None
}

fn number(text: &str, negative: bool) -> Default {
    if let Some(digits) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return u64::from_str_radix(digits, 16).map_or(Default::Expression, |value| {
            let value = value.cast_signed();
            Default::Integer(if negative { value.wrapping_neg() } else { value })
        });
    }
    let text = if negative { format!("-{text}") } else { text.to_string() };
    match (text.parse::<i64>(), text.parse::<f64>()) {
        (Ok(value), _) => Default::Integer(value),
        (_, Ok(value)) => Default::Real(value),
        _ => Default::Expression,
    }
}

/// The value after DEFAULT.
fn default_value(tokens: &[Token]) -> Default {
    match tokens {
        [Token::Sign('('), inner @ ..] => {
            let end = parenthesized(tokens).unwrap_or(0).saturating_sub(2);
            match inner.get(..end) {
                Some(inner @ ([_] | [Token::Sign(_), Token::Number(_)])) => default_value(inner),
                _ => Default::Expression,
            }
        }
        [Token::Sign('-'), Token::Number(text), ..] => number(text, true),
        [Token::Sign('+'), Token::Number(text), ..] | [Token::Number(text), ..] => number(text, false),
        [Token::Text(text) | Token::Quoted(text), ..] => Default::Text(text.clone()),
        [Token::Blob(bytes), ..] => Default::Blob(bytes.clone()),
        [word @ Token::Word(text), ..] => {
            if word.is("null") {
                Default::Null
            } else if word.is("true") {
                Default::Integer(1)
            } else if word.is("false") {
                Default::Integer(0)
            } else if text.to_ascii_lowercase().starts_with("current_") {
                Default::Expression
            } else {
                // SQLite takes a bare word for a string
                Default::Text(text.clone())
            }
        }
        _ => Default::Expression,
    }
}

/// A column as its definition has it.
struct Definition {
    name: String,
    declared: String,
    default: Default,
    primary_key: bool,
    descending: bool,
    /// a generated column that is not stored
    is_virtual: bool,
}

/// The words that end the type of a column.
const CONSTRAINT_WORDS: [&str; 11] = [
    "constraint",
    "primary",
    "not",
    "null",
    "unique",
    "check",
    "default",
    "collate",
    "references",
    "generated",
    "as",
];

fn column_definition(tokens: &[Token]) -> Option<Definition> {
    let (name, mut rest) = tokens.split_first()?;
    let mut declared: Vec<&str> = Vec::new();
    while let Some(word) = rest.first().and_then(Token::name)
        && !CONSTRAINT_WORDS.iter().any(|end| rest[0].is(end))
    {
        declared.push(word);
        rest = &rest[1..];
    }
    let mut definition = Definition {
        name: name.name()?.to_string(),
        declared: declared.join(" "),
        default: Default::Null,
        primary_key: false,
        descending: false,
        is_virtual: false,
    };
    if !declared.is_empty() && rest.first() == Some(&Token::Sign('(')) {
        rest = &rest[parenthesized(rest)?..];
    }
    while let Some(token) = rest.first() {
        if token == &Token::Sign('(') {
            rest = &rest[parenthesized(rest)?..];
            continue;
        }
        if token.is("primary") {
            definition.primary_key = true;
            definition.descending = rest.get(2).is_some_and(|next| next.is("desc"));
        } else if token.is("default") {
            definition.default = default_value(&rest[1..]);
            // its value is no constraint
            let signed = matches!(rest.get(1), Some(Token::Sign('-' | '+')));
            if rest.get(1) != Some(&Token::Sign('(')) {
                rest = &rest[(1 + usize::from(signed)).min(rest.len() - 1)..];
            }
        } else if token.is("constraint") || token.is("collate") || token.is("references") {
            // so is the name after these
            rest = &rest[1.min(rest.len() - 1)..];
        } else if token.is("as") {
            definition.is_virtual = true;
        } else if token.is("stored") {
            definition.is_virtual = false;
        }
        rest = &rest[1..];
    }
    Some(definition)
}

/// The columns of the PRIMARY KEY among the constraints of a table.
fn primary_key(constraint: &[Token]) -> Option<Vec<String>> {
    let start = constraint
        .windows(2)
        .position(|pair| pair[0].is("primary") && pair[1].is("key"))?
        + 2;
    let list = &constraint[start..];
    let end = parenthesized(list)?;
    split(list.get(1..end - 1)?)
        .into_iter()
        .map(|column| Some(column.first()?.name()?.to_string()))
        .collect()
}

/// What `sql`, the CREATE TABLE statement of the table, says about its rows.
fn parse_table(name: &str, root: u32, sql: &str) -> Result<Table> {
    let unknown = || {
        Error::not_implemented(format!(
            "The definition of the SQLite table \"{name}\" is not understood: {sql}"
        ))
    };
    let tokens = tokens(sql).ok_or_else(unknown)?;
    let open = tokens
        .iter()
        .position(|token| *token == Token::Sign('('))
        .ok_or_else(unknown)?;
    let end = open + parenthesized(&tokens[open..]).ok_or_else(unknown)?;
    let mut definitions: Vec<Definition> = Vec::new();
    let mut key: Option<Vec<String>> = None;
    for part in split(&tokens[open + 1..end - 1]) {
        let constraint = ["constraint", "primary", "unique", "check", "foreign"];
        if part
            .first()
            .is_some_and(|first| constraint.iter().any(|word| first.is(word)))
        {
            key = key.or_else(|| primary_key(part));
        } else {
            definitions.push(column_definition(part).ok_or_else(unknown)?);
        }
    }
    let without_rowid = tokens[end..]
        .windows(2)
        .any(|pair| pair[0].is("without") && pair[1].is("rowid"));
    let find = |name: &str| {
        definitions
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
    };
    let inline = definitions.iter().position(|column| column.primary_key);
    let key: Vec<usize> = match (&key, inline) {
        (Some(names), _) => names
            .iter()
            .map(|name| find(name))
            .collect::<Option<_>>()
            .ok_or_else(unknown)?,
        (None, Some(column)) => vec![column],
        (None, None) => Vec::new(),
    };
    let mut places = vec![None; definitions.len()];
    let mut next = 0;
    let mut place = |column: usize, places: &mut Vec<Option<Place>>| {
        places[column] = Some(Place::Record(next));
        next += 1;
    };
    if without_rowid {
        // the columns of the key come first
        for &column in &key {
            if places[column].is_some() {
                return Err(unknown());
            }
            place(column, &mut places);
        }
    }
    for (column, definition) in definitions.iter().enumerate() {
        if places[column].is_none() && !definition.is_virtual {
            place(column, &mut places);
        }
    }
    // an INTEGER PRIMARY KEY is the rowid, and NULL in the record. SQLite keeps an old mistake: not one with DESC
    if let ([column], false) = (key.as_slice(), without_rowid)
        && definitions[*column].declared.eq_ignore_ascii_case("integer")
        && !(inline == Some(*column) && definitions[*column].descending)
    {
        places[*column] = Some(Place::Rowid);
    }
    let columns: Vec<Column> = definitions
        .into_iter()
        .zip(places)
        .filter_map(|(definition, place)| {
            Some(Column {
                ty: column_type(&definition.declared),
                name: definition.name,
                declared: definition.declared,
                place: place?,
                default: definition.default,
            })
        })
        .collect();
    if columns.is_empty() {
        return Err(unknown());
    }
    Ok(Table {
        name: name.to_string(),
        root,
        without_rowid,
        columns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(sql: &str) -> Vec<(String, Place)> {
        let table = parse_table("t", 2, sql).unwrap();
        table
            .columns
            .into_iter()
            .map(|column| (column.name, column.place))
            .collect()
    }

    fn place(name: &str, place: Place) -> (String, Place) {
        (name.to_string(), place)
    }

    #[test]
    fn rowid_columns() {
        use Place::{Record, Rowid};
        let rowid = [place("a", Rowid), place("b", Record(1))];
        let record = [place("a", Record(0)), place("b", Record(1))];
        assert_eq!(places("CREATE TABLE t(a INTEGER PRIMARY KEY, b)"), rowid);
        assert_eq!(
            places("CREATE TABLE t(a integer not null, b, primary key (\"A\" desc))"),
            rowid
        );
        assert_eq!(
            places("CREATE TABLE t(a INTEGER CONSTRAINT k PRIMARY KEY AUTOINCREMENT, b)"),
            rowid
        );
        assert_eq!(places("CREATE TABLE t(a INTEGER PRIMARY KEY DESC, b)"), record);
        assert_eq!(places("CREATE TABLE t(a INT PRIMARY KEY, b)"), record);
        assert_eq!(places("CREATE TABLE t(a INTEGER, b, PRIMARY KEY (a, b))"), record);
        assert_eq!(places("CREATE TABLE t(a INTEGER DEFAULT primary, b)"), record);
    }

    #[test]
    fn stored_columns() {
        use Place::Record;
        assert_eq!(
            places("CREATE TABLE t(a, b, c, PRIMARY KEY(c, a)) STRICT, WITHOUT ROWID"),
            [place("a", Record(1)), place("b", Record(2)), place("c", Record(0))]
        );
        assert_eq!(
            places("CREATE TABLE t(a, v AS (a + 1), s INT GENERATED ALWAYS AS (a * 2) STORED, b)"),
            [place("a", Record(0)), place("s", Record(1)), place("b", Record(2))]
        );
    }

    #[test]
    fn names_types_and_comments() {
        let sql = "CREATE TABLE \"a (b\" ([x y] VARCHAR(10, 2) NOT NULL, -- one, two)\n `q``r` /* , */ UNSIGNED BIG INT,\
                   'z' DOUBLE PRECISION DEFAULT -1.5e3 CHECK (z IN (1, 2)), w DECIMAL(10,2) DEFAULT 'a''b', \
                   v DEFAULT x'0aFF', u datetime DEFAULT CURRENT_TIMESTAMP)";
        let columns = parse_table("t", 2, sql).unwrap().columns;
        let shown: Vec<_> = columns
            .iter()
            .map(|c| (c.name.as_str(), c.declared.as_str(), &c.default))
            .collect();
        assert_eq!(
            shown,
            [
                ("x y", "VARCHAR", &Default::Null),
                ("q`r", "UNSIGNED BIG INT", &Default::Null),
                ("z", "DOUBLE PRECISION", &Default::Real(-1500.0)),
                ("w", "DECIMAL", &Default::Text("a'b".to_string())),
                ("v", "", &Default::Blob(vec![10, 255])),
                ("u", "datetime", &Default::Expression),
            ]
        );
    }

    #[test]
    fn types() {
        for (declared, ty) in [
            ("INTEGER", LogicalType::BIGINT),
            ("nvarchar", LogicalType::VARCHAR),
            ("", LogicalType::BLOB),
            ("NUMERIC", LogicalType::DOUBLE),
            ("Boolean", LogicalType::BOOLEAN),
            ("DATE", LogicalType::DATE),
            ("DATETIME", LogicalType::TIMESTAMP),
            ("TIME", LogicalType::VARCHAR),
            ("STRING", LogicalType::VARCHAR),
        ] {
            assert_eq!(column_type(declared), ty, "{declared}");
        }
    }
}
