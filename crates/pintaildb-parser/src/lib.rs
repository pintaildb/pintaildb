//! The pintail SQL parser: a port of the C++ baseline's PEG parser (`cpp-baseline/src/parser/peg`).
//!
//! It tokenizes SQL, then matches the C++ baseline's own grammar (vendored from the baseline commit in
//! `grammar/`) to produce a parse tree, which the transformer turns into the AST ([`ast`]).
//! The transformer covers SELECT statements so far.

pub mod ast;
pub mod autocomplete;
pub mod grammar;
pub mod keywords;
pub mod matcher;
mod pool;
pub mod sql_formatter;
pub mod stack;
mod syntax_error;
pub mod tokenizer;
pub mod transformer;
pub mod unicode;

pub use grammar::Grammar;
pub use matcher::{ParseNode, TerminalValue};

use matcher::Matcher;
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;
use tokenizer::{Token, TokenType};

/// One parsed statement: its parse tree and the tokens it refers to.
#[derive(Debug, Clone)]
pub struct ParsedStatement {
    pub tree: Arc<ParseNode>,
    pub tokens: Arc<Vec<Token>>,
}

/// Parses SQL text into one parse tree per statement.
pub fn parse(sql: &str) -> Result<Vec<ParsedStatement>> {
    let sql = sql.to_string();
    let (tokens, trees) = pool::run(move || parse_on_this_thread(&sql))??;
    let tokens = Arc::new(tokens);
    Ok(trees
        .into_iter()
        .map(|tree| ParsedStatement {
            tree,
            tokens: tokens.clone(),
        })
        .collect())
}

/// Parses SQL text into one AST statement per statement.
pub fn parse_ast(sql: &str) -> Result<Vec<ast::Statement>> {
    parse_ast_with(sql, &ParserOptions::default())
}

/// Settings that change how SQL is parsed (`ParserOptions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParserOptions {
    /// `max_expression_depth`: how deep expression trees may nest.
    pub max_expression_depth: usize,
    /// `integer_division`: `/` divides integers as `//` does.
    pub integer_division: bool,
    /// `regex_match_operator_semantics = full`: `~` and friends match the whole string.
    pub regex_full_match: bool,
    /// `preserve_identifier_case` (`IdentifierCaseMode`): how unquoted identifiers are folded.
    pub identifier_case: matcher::IdentifierCase,
}

impl Default for ParserOptions {
    fn default() -> Self {
        Self {
            max_expression_depth: transformer::DEFAULT_MAX_EXPRESSION_DEPTH,
            integer_division: false,
            regex_full_match: false,
            identifier_case: matcher::IdentifierCase::Preserve,
        }
    }
}

/// [`parse_ast`] with explicit options.
pub fn parse_ast_with(sql: &str, options: &ParserOptions) -> Result<Vec<ast::Statement>> {
    let sql = sql.to_string();
    let options = options.clone();
    pool::run(move || {
        let (tokens, trees) = parse_on_this_thread_with(&sql, &options)?;
        let mut transformer = transformer::Transformer::new(Grammar::pintaildb());
        transformer.token_offsets = tokens.iter().map(|t| t.offset).collect();
        transformer.token_ends = tokens.iter().map(|t| t.offset + t.text.len()).collect();
        transformer.max_expression_depth = options.max_expression_depth;
        transformer.integer_division = options.integer_division;
        transformer.regex_full_match = options.regex_full_match;
        trees.iter().map(|tree| transformer.top_level_statement(tree)).collect()
    })?
}

/// [`parse_ast_with`], with the text of each statement (`SQLStatement::query`): from where it
/// starts to where the next one does, or to the end of the SQL for the last one.
pub fn parse_ast_with_text(sql: &str, options: &ParserOptions) -> Result<Vec<(ast::Statement, String)>> {
    parse_statements_with_text(sql, options, false)
}

/// [`parse_ast_with_text`], with the locations in each statement counted from where its own text starts, as parsing
/// that text alone would give them. Errors give where they are in `sql`.
pub fn parse_ast_with_own_text(sql: &str, options: &ParserOptions) -> Result<Vec<(ast::Statement, String)>> {
    parse_statements_with_text(sql, options, true)
}

fn parse_statements_with_text(
    sql: &str,
    options: &ParserOptions,
    own_locations: bool,
) -> Result<Vec<(ast::Statement, String)>> {
    let sql = sql.to_string();
    let options = options.clone();
    pool::run(move || statements_with_text_on_this_thread(&sql, &options, own_locations))?
}

fn statements_with_text_on_this_thread(
    sql: &str,
    options: &ParserOptions,
    own_locations: bool,
) -> Result<Vec<(ast::Statement, String)>> {
    let (text, tokens, trees, starts) = parse_statements(sql, options)?;
    let mut transformer = transformer::Transformer::new(Grammar::pintaildb());
    transformer.token_offsets = tokens.iter().map(|t| t.offset).collect();
    transformer.token_ends = tokens.iter().map(|t| t.offset + t.text.len()).collect();
    transformer.max_expression_depth = options.max_expression_depth;
    transformer.integer_division = options.integer_division;
    transformer.regex_full_match = options.regex_full_match;
    trees
        .iter()
        .enumerate()
        .map(|(i, tree)| {
            let end = starts.get(i + 1).copied().unwrap_or(text.len());
            let base = if own_locations { starts[i] } else { 0 };
            transformer.location_base = base;
            let statement = transformer.top_level_statement(tree).map_err(|mut error| {
                error.position = error.position.map(|position| position + base);
                error
            })?;
            Ok((statement, text[starts[i]..end].to_string()))
        })
        .collect()
}

/// `text` without the number in the name of each type that a PIVOT makes: it counts up with every one that is parsed.
fn without_numbers_of_names(text: &str) -> String {
    const NAME: &str = "__pivot_enum_";
    let mut parts = text.split(NAME);
    let mut result = parts.next().unwrap_or_default().to_string();
    for part in parts {
        result += NAME;
        result += part.trim_start_matches(|c: char| c.is_ascii_hexdigit() || c == '-');
    }
    result
}

/// Parses `sql` with and without the short way for values that stand alone (`Matcher::match_lone_value`), and says what
/// differs: the statements with the locations of all their parts, the error and its position, what [`recognize`] says
/// and the kinds of [`highlight_tokens`]. For tests; nothing may differ.
#[doc(hidden)]
pub fn compare_lone_values(sql: &str, options: &ParserOptions) -> std::result::Result<(), String> {
    let sql = sql.to_string();
    let options = options.clone();
    pool::run(move || {
        let all = || {
            let statements = match statements_with_text_on_this_thread(&sql, &options, true) {
                Ok(statements) => without_numbers_of_names(&format!("{statements:?}")),
                Err(error) => format!("{error:?}\n{error}"),
            };
            [
                statements,
                format!("{:?}", recognize_on_this_thread(&sql)),
                format!("{:?}", highlight_on_this_thread(&sql)),
            ]
        };
        let (with, without) = (all(), matcher::without_lone_values(all));
        match with.iter().zip(&without).find(|(a, b)| a != b) {
            Some((a, b)) => Err(format!("with lone values: {a}\nwithout: {b}")),
            None => Ok(()),
        }
    })
    .unwrap_or_else(|error| Err(error.to_string()))
}

/// What [`parse_expression_with`] parses: `SELECT ` and then the expression.
const EXPRESSION_PREFIX: &str = "SELECT ";

/// Parses one expression, as it may stand in a select list: `price * qty`, `sum(x) FILTER (WHERE y)`,
/// `a AS b` (the alias is the expression's [`ast::Expr::alias`]), `* EXCLUDE (c)`.
pub fn parse_expression(text: &str) -> Result<ast::Expr> {
    parse_expression_with(text, &ParserOptions::default())
}

/// [`parse_expression`] with explicit options. The expression is parsed as the select list of `SELECT {text}`, so
/// the byte offsets in its locations are those of that text, `SELECT ` and then `text`.
pub fn parse_expression_with(text: &str, options: &ParserOptions) -> Result<ast::Expr> {
    let not_one = || {
        Error::new(
            ErrorKind::Parser,
            format!("Expected a single expression, got \"{text}\""),
        )
    };
    let mut statements = parse_ast_with(&format!("{EXPRESSION_PREFIX}{text}"), options)?;
    let Some(ast::Statement::Select(select)) = statements.pop() else {
        return Err(not_one());
    };
    if !statements.is_empty() || !select.node.modifiers.is_empty() || !select.node.cte_map.0.is_empty() {
        return Err(not_one());
    }
    let ast::QueryNodeKind::Select(node) = select.node.kind else {
        return Err(not_one());
    };
    let ast::SelectNode {
        mut select_list,
        from_table,
        where_clause,
        groups,
        having,
        qualify,
        force_aggregates,
        sample,
    } = *node;
    let bare = matches!(from_table.kind, ast::TableRefKind::Empty)
        && where_clause.is_none()
        && groups.group_expressions.is_empty()
        && groups.grouping_sets.is_empty()
        && having.is_none()
        && qualify.is_none()
        && !force_aggregates
        && sample.is_none();
    match select_list.pop() {
        Some(expression) if bare && select_list.is_empty() => Ok(expression),
        _ => Err(not_one()),
    }
}

/// Parses on the current thread (which must have a large enough stack).
pub fn parse_on_this_thread(sql: &str) -> Result<(Vec<Token>, Vec<Arc<ParseNode>>)> {
    parse_on_this_thread_with(sql, &ParserOptions::default())
}

/// [`parse_on_this_thread`] with explicit options.
pub fn parse_on_this_thread_with(sql: &str, options: &ParserOptions) -> Result<(Vec<Token>, Vec<Arc<ParseNode>>)> {
    let (_, tokens, statements, _) = parse_statements(sql, options)?;
    Ok((tokens, statements))
}

/// The statements of `sql` and the offset each starts at, in the text they were parsed from.
type ParsedStatements = (String, Vec<Token>, Vec<Arc<ParseNode>>, Vec<usize>);

fn parse_statements(sql: &str, options: &ParserOptions) -> Result<ParsedStatements> {
    let stripped = unicode::strip_unicode_spaces(sql);
    let text = stripped.unwrap_or_else(|| sql.to_string());
    let tokens = tokenizer::tokenize(&text)?;
    let grammar = Grammar::pintaildb();
    let statement = grammar.rule("Statement").expect("the grammar has a Statement rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    matcher.identifier_case = options.identifier_case;
    let mut statements = Vec::new();
    let mut starts = Vec::new();
    let mut pos = 0;
    // Program <- TopLevelStatement*;  TopLevelStatement <- Statement? (';'+ / EndOfInput)
    loop {
        let matched = matcher.match_rule(statement, pos);
        if matcher.depth_exceeded {
            if cfg!(target_family = "wasm") {
                return Err(Error::new(ErrorKind::Parser, stack::TOO_DEEP));
            }
            return Err(Error::new(
                ErrorKind::Parser,
                format!(
                    "Max expression depth limit of {} exceeded. Use \"SET max_expression_depth TO x\" to increase the \
                     maximum expression depth.",
                    options.max_expression_depth
                ),
            ));
        }
        let end = match matched {
            Some((end, tree)) => {
                statements.push(tree);
                starts.push(tokens[pos].offset);
                end
            }
            None => pos,
        };
        match tokens[end].token_type {
            TokenType::Terminator => {
                pos = end;
                while tokens[pos].token_type == TokenType::Terminator {
                    pos += 1;
                }
                if tokens[pos].token_type == TokenType::EndOfInput {
                    break;
                }
            }
            TokenType::EndOfInput => break,
            _ => {
                let position = matcher.max_position.max(end);
                return Err(syntax_error::create(&tokens, pos, position));
            }
        }
    }
    Ok((text, tokens, statements, starts))
}

/// Where `check_peg_parser` stopped: the token it got to and the text of every token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecognizeFailure {
    /// Index of the token the program matcher got to.
    pub position: usize,
    /// The tokens, with `""` for the end of input.
    pub tokens: Vec<String>,
}

/// `CheckPEGParserBind`: matches `Program <- TopLevelStatement*` in recognize-only mode. A
/// statement that does not end at `;` or the end of input stops the repeat at its first token.
/// Input the tokenizer rejects is not checked.
pub fn recognize(sql: &str) -> std::result::Result<(), RecognizeFailure> {
    let sql = sql.to_string();
    pool::run(move || recognize_on_this_thread(&sql)).unwrap_or(Ok(()))
}

fn recognize_on_this_thread(sql: &str) -> std::result::Result<(), RecognizeFailure> {
    let text = unicode::strip_unicode_spaces(sql).unwrap_or_else(|| sql.to_string());
    let Ok(tokens) = tokenizer::tokenize(&text) else {
        return Ok(());
    };
    let grammar = Grammar::pintaildb();
    let statement = grammar.rule("Statement").expect("the grammar has a Statement rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    let mut pos = 0;
    loop {
        let end = matcher.match_rule(statement, pos).map_or(pos, |(end, _)| end);
        match tokens[end].token_type {
            TokenType::Terminator => {
                pos = end;
                while tokens[pos].token_type == TokenType::Terminator {
                    pos += 1;
                }
            }
            TokenType::EndOfInput => return Ok(()),
            _ => break,
        }
    }
    Err(RecognizeFailure {
        position: pos,
        tokens: tokens
            .iter()
            .map(|t| match t.token_type {
                TokenType::EndOfInput => String::new(),
                _ => t.text.clone(),
            })
            .collect(),
    })
}

/// The first half of `GenerateAutoCompleteSuggestions`: what the grammar expects at the end of
/// `sql`, and the unfinished word there. Nothing is suggested where the input ends in a comment.
pub fn completion_suggestions(sql: &str) -> Option<(Vec<matcher::MatcherSuggestion>, tokenizer::CompletionPrefix)> {
    let sql = sql.to_string();
    pool::run(move || completion_on_this_thread(&sql)).ok().flatten()
}

fn completion_on_this_thread(sql: &str) -> Option<(Vec<matcher::MatcherSuggestion>, tokenizer::CompletionPrefix)> {
    let text = unicode::strip_unicode_spaces(sql).unwrap_or_else(|| sql.to_string());
    let (tokens, prefix) = tokenizer::tokenize_for_completion(&text)?;
    if prefix.in_string {
        let suggestion = matcher::MatcherSuggestion::new(matcher::SuggestionState::FileName);
        return Some((vec![suggestion], prefix));
    }
    let grammar = Grammar::pintaildb();
    let program = grammar.rule("Program").expect("the grammar has a Program rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    matcher.cursor = Some(tokens.len() - 1);
    matcher.match_rule(program, 0);
    Some((matcher.suggestions, prefix))
}

/// `GenerateTokens` of `sql_tokenize`: each token's offset, type and text. The grammar names the
/// kind of each identifier it matches, up to the first comment.
pub fn highlight_tokens(sql: &str) -> Vec<(usize, &'static str, String)> {
    let sql = sql.to_string();
    pool::run(move || highlight_on_this_thread(&sql)).unwrap_or_default()
}

fn highlight_on_this_thread(sql: &str) -> Vec<(usize, &'static str, String)> {
    use matcher::SuggestionState as S;
    let tokens = tokenizer::tokenize_for_highlight(sql);
    let mut matched: Vec<Token> = tokens
        .iter()
        .take_while(|t| !matches!(t.token_type, TokenType::Comment | TokenType::EndOfInput))
        .cloned()
        .collect();
    matched.push(Token {
        token_type: TokenType::EndOfInput,
        text: String::new(),
        offset: sql.len(),
        preceded_by_newline: false,
        preceded_by_block_comment: false,
    });
    let grammar = Grammar::pintaildb();
    let program = grammar.rule("Program").expect("the grammar has a Program rule");
    let mut matcher = Matcher::new(grammar, &matched);
    matcher.annotations = Some(vec![None; matched.len()]);
    matcher.match_rule(program, 0);
    let annotations = matcher.annotations.take().unwrap_or_default();
    tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.token_type != TokenType::EndOfInput)
        .map(|(i, t)| {
            let kind = match annotations.get(i).copied().flatten() {
                Some(S::CatalogName) => "CATALOG_NAME",
                Some(S::SchemaName) => "SCHEMA_NAME",
                Some(S::TableName) => "TABLE_NAME",
                Some(S::TypeName) => "TYPE_NAME",
                Some(S::ColumnName) => "COLUMN_NAME",
                Some(S::ScalarFunctionName) => "SCALAR_FUNCTION",
                Some(S::TableFunctionName) => "TABLE_FUNCTION",
                Some(S::PragmaName) => "PRAGMA_FUNCTION",
                Some(S::SettingName) => "SETTING_NAME",
                Some(_) => "IDENTIFIER",
                None => match t.token_type {
                    TokenType::Keyword => "KEYWORD",
                    TokenType::StringLiteral => "STRING_LITERAL",
                    TokenType::NumberLiteral => "NUMBER_LITERAL",
                    TokenType::Operator => "OPERATOR",
                    TokenType::Identifier => "IDENTIFIER",
                    TokenType::Terminator => "TERMINATOR",
                    TokenType::Comment => "COMMENT",
                    TokenType::EndOfInput => "END_OF_INPUT",
                },
            };
            (t.offset, kind, t.text.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_statements() {
        assert_eq!(parse("SELECT 42").unwrap().len(), 1);
        assert_eq!(parse("SELECT 1; SELECT 2;;").unwrap().len(), 2);
        assert_eq!(parse("").unwrap().len(), 0);
        assert_eq!(parse(";").unwrap().len(), 0);
        let ok = [
            "SELECT a, b + 1 AS c FROM t WHERE x > 5 GROUP BY ALL ORDER BY 1 DESC LIMIT 10",
            "FROM tbl SELECT *",
            "CREATE TABLE t (i INTEGER PRIMARY KEY, s VARCHAR DEFAULT 'x', d DECIMAL(10, 2))",
            "INSERT INTO t VALUES (1, 'a'), (2, NULL)",
            "WITH RECURSIVE r AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM r WHERE x < 10) SELECT * FROM r",
            "SELECT [1, 2, 3][2], {'a': 1}.a, list_transform([1, 2], x -> x * 2)",
            "SELECT CAST('1' AS INTEGER), '2'::BIGINT, INTERVAL '1 day', DATE '1992-01-01'",
            "SELECT * EXCLUDE (a) REPLACE (b + 1 AS b) FROM t",
            "PIVOT t ON year USING sum(x)",
            "UPDATE t SET a = 1 WHERE b IN (SELECT c FROM u)",
            "COPY t TO 'out.csv' (HEADER, DELIMITER ',')",
            "SELECT \"Quoted\", `bt` FROM 'data/file.csv'",
            "SELECT 'a'\n'b'",
        ];
        for sql in ok {
            if let Err(e) = parse(sql) {
                panic!("{sql}: {e}");
            }
        }
    }

    #[test]
    fn syntax_errors_match_pintaildb() {
        assert_eq!(
            parse("SELEC 1").unwrap_err().to_string(),
            "Parser Error: syntax error at or near \"SELEC\"\nDid you mean \"SELECT\"?"
        );
        assert!(
            parse("SELECT 1 +")
                .unwrap_err()
                .to_string()
                .starts_with("Parser Error: syntax error at end of input\nExpected one of: ")
        );
        assert_eq!(
            parse("SELECT * FROM t WHERE").unwrap_err().to_string(),
            "Parser Error: syntax error at end of input\nExpected an expression"
        );
        assert_eq!(
            parse("SELECT a b c FROM t").unwrap_err().to_string(),
            "Parser Error: syntax error at or near \"c\"\nMissing \",\""
        );
    }

    #[test]
    fn lone_values_are_what_the_rules_of_the_operators_make_of_them() {
        let values = [
            "5",
            "1.5e-3",
            ".5",
            "1_000",
            "-5",
            "+5",
            "-.5",
            "- x",
            "'text'",
            "'it''s'",
            "E'a\\nb'",
            "x'41'",
            "$$a$$",
            "NULL",
            "true",
            "FALSE",
            "col",
            "\"Quoted\"",
            "?",
            "$1",
            "$name",
            "#1",
            "*",
            "DEFAULT",
            "DATE '2020-01-01'",
            "timestamp '2020-01-01 00:00:00'",
            "INTERVAL '1 day'",
            "my_type 'x'",
            "'a'\n'b'",
            "NOT",
            "NOT 'a'",
            "-",
            "--5\n",
            "~5",
            "- -5",
            "-'a'",
            "1 2",
            "a 'b' 'c'",
            "current_date",
            "select",
            "'a' 'b'",
            "5::INTEGER",
            "1 + 2",
            "NOT a",
            "a.b",
            "f(1)",
            "(1)",
            "(1, -2)",
            "[1, 'a']",
            "{'a': 1}",
            "x -> x",
            "a IS NULL",
            "'a' COLLATE nocase",
            "-1::INTEGER",
            "1 IS NULL",
            "1 BETWEEN 0 AND 2",
            "1 IN (1, 2)",
            "1 AT TIME ZONE 'UTC'",
            "DATE '2020-01-01' + 1",
            "5 /* behind */",
            "/* before */ 5",
            "5 -- behind\n",
            "year",
            "date",
            "values",
            "row",
            "interval",
            "lambda",
            "a AS b",
            "a := 1",
            "",
        ];
        let places = [
            "INSERT INTO t VALUES (@)",
            "INSERT INTO t VALUES (@, 2), (1, @)",
            "SELECT @",
            "SELECT (@), @, [@, @], f(@), f(a := @, @), {'k': @}",
            "SELECT a IN (@, @), a IN (@), x[@], CAST(@ AS INTEGER), (@)::VARCHAR, -(@)",
            "SELECT count(DISTINCT @) FILTER (@), list_transform([@], x -> @)",
            "SELECT * FROM f(@) WHERE a IN (1, @) GROUP BY (@), ROLLUP (@, a) ORDER BY (@), @",
            "FROM (VALUES (@, @)) v(a, b), g(@, k = @)",
            "CREATE TABLE t (a INTEGER DEFAULT (@), b VARCHAR CHECK (@))",
            "INSERT INTO t VALUES (@",
            "INSERT INTO t VALUES (@,",
            "INSERT INTO t VALUES (@ 7, 8)",
            "INSERT INTO t VALUES (7, @,, 8)",
            "INSERT INTO t VALUES (@))",
            "SELECT f(@, ), [@, ], (@, )",
            "SELECT @; SELECT f(@); SELECT (@)",
        ];
        let options = [
            ParserOptions::default(),
            ParserOptions {
                max_expression_depth: 2,
                integer_division: true,
                regex_full_match: true,
                identifier_case: matcher::IdentifierCase::Upper,
            },
        ];
        for place in places {
            for value in values {
                let sql = place.replace('@', value);
                for options in &options {
                    if let Err(difference) = compare_lone_values(&sql, options) {
                        panic!("{sql}\n{difference}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_long_list_of_values_makes_a_small_tree() {
        let row = "(1, 'text', -2.5, DATE '2020-01-01', NULL)";
        let sql = format!("INSERT INTO t VALUES {row}{}", format!(", {row}").repeat(99));
        let size = |lone_values: bool| {
            fn nodes(node: &ParseNode) -> usize {
                1 + match node {
                    ParseNode::Terminal { .. } | ParseNode::Optional(None) => 0,
                    ParseNode::List(items) | ParseNode::Repeat(items) => items.iter().map(nodes).sum(),
                    ParseNode::Choice { child, .. } | ParseNode::Optional(Some(child)) => nodes(child),
                    ParseNode::Rule { child, .. } => nodes(child),
                }
            }
            let sql = sql.clone();
            pool::run(move || {
                let parse = || parse_on_this_thread(&sql).unwrap().1;
                let trees = if lone_values {
                    parse()
                } else {
                    matcher::without_lone_values(parse)
                };
                trees.iter().map(|tree| nodes(tree)).sum::<usize>()
            })
            .unwrap()
        };
        let (small, large) = (size(true), size(false));
        assert!(small * 3 < large, "{small} nodes instead of {large}");
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let depth = 2000;
        let sql = format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth));
        // Either outcome is fine; it must not crash.
        let _ = parse(&sql);
    }
}
