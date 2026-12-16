// Ported from cpp-baseline/src/parser/peg/syntax_error.cpp @ rust-port-baseline

//! `PEGSyntaxError`: the syntax error of a statement, with a hint found by re-parsing it with
//! small edits ("Did you mean", "Missing", "Unexpected", "Expected").

use crate::grammar::Grammar;
use crate::keywords::{self, category};
use crate::matcher::{Matcher, SuggestionState};
use crate::tokenizer::{Token, TokenType};
use pintaildb_common::{Error, ErrorKind};

/// What the grammar accepts at a token position (`ExpectedTokens`).
#[derive(Default)]
struct Expected {
    /// Literal keywords and punctuation, as spelled in the grammar.
    keywords: Vec<String>,
    /// Descriptions of non-literal alternatives ("a table name").
    categories: Vec<&'static str>,
    /// Labels of whole sub-grammars ("an expression").
    labels: Vec<&'static str>,
    /// Keyword categories the identifier positions here accept.
    identifier_mask: u8,
}

impl Expected {
    fn accepts_identifiers(&self) -> bool {
        !self.categories.is_empty() || !self.labels.is_empty()
    }

    fn has_keyword(&self, keyword: &str) -> bool {
        self.keywords.iter().any(|k| k == keyword)
    }
}

fn is_end_of_input(token: &Token) -> bool {
    token.token_type == TokenType::EndOfInput
}

/// An unquoted word: a keyword or a plain identifier.
fn is_word_token(token: &Token) -> bool {
    match token.token_type {
        TokenType::StringLiteral
        | TokenType::NumberLiteral
        | TokenType::Operator
        | TokenType::Comment
        | TokenType::Terminator
        | TokenType::EndOfInput => false,
        TokenType::Keyword | TokenType::Identifier => token
            .text
            .bytes()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_'),
    }
}

fn is_word_keyword(keyword: &str) -> bool {
    !keyword.is_empty() && keyword.bytes().all(|c| c.is_ascii_alphabetic() || c == b'_')
}

fn category_description(state: SuggestionState) -> Option<&'static str> {
    use SuggestionState::*;
    Some(match state {
        CatalogName => "a catalog name",
        SchemaName => "a schema name",
        TableName => "a table name",
        TypeName => "a type name",
        ColumnName => "a column name",
        FileName => "a file name",
        Directory => "a directory",
        Variable | BareLabel => "an identifier",
        ScalarFunctionName => "a function name",
        TableFunctionName => "a table function name",
        PragmaName => "a pragma name",
        SettingName => "a setting name",
        Keyword => return None,
    })
}

/// `DefaultKeywordMaps::GetIdentifierMask`
fn identifier_mask(state: SuggestionState) -> u8 {
    use SuggestionState::*;
    match state {
        BareLabel => category::BARE_LABEL,
        TypeName => category::UNRESERVED | category::TYPE_NAME,
        ScalarFunctionName | TableFunctionName => category::UNRESERVED | category::TYPE_FUNC,
        _ => category::UNRESERVED | category::COL_NAME,
    }
}

/// Whether the statement in `tokens` parses, and the furthest token the grammar reached.
fn recognize(tokens: &[Token]) -> (bool, usize) {
    let grammar = Grammar::pintaildb();
    let rule = grammar
        .rule("TopLevelStatement")
        .expect("the grammar has a TopLevelStatement rule");
    let mut matcher = Matcher::new(grammar, tokens);
    let result = matcher.match_rule(rule, 0);
    let end = result.as_ref().map_or(0, |(end, _)| *end);
    (result.is_some(), matcher.max_position.max(end))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Insert,
    Replace,
    Delete,
}

/// The statement's tokens with one token inserted before, replaced at, or deleted from `index`.
fn edited(tokens: &[Token], start: usize, index: usize, edit: Edit, text: &str) -> Vec<Token> {
    let mut result = Vec::with_capacity(tokens.len() - start + 1);
    for (i, token) in tokens.iter().enumerate().skip(start) {
        if i == index {
            if edit != Edit::Delete {
                result.push(Token {
                    token_type: if is_word_keyword(text) {
                        TokenType::Keyword
                    } else {
                        TokenType::Operator
                    },
                    text: text.to_string(),
                    offset: token.offset,
                    preceded_by_newline: false,
                    preceded_by_block_comment: false,
                });
            }
            if edit != Edit::Insert {
                continue;
            }
        }
        result.push(token.clone());
    }
    result
}

fn edit_repairs(tokens: &[Token], start: usize, index: usize, edit: Edit, text: &str) -> bool {
    recognize(&edited(tokens, start, index, edit, text)).0
}

/// `ComputeExpectedTokens`: what fits at `position`, from an autocomplete cursor there.
fn expected_tokens(tokens: &[Token], start: usize, position: usize, expand_labels: bool) -> Expected {
    let mut prefix = tokens[start..position].to_vec();
    prefix.push(Token {
        token_type: TokenType::EndOfInput,
        text: String::new(),
        offset: tokens[position].offset,
        preceded_by_newline: false,
        preceded_by_block_comment: false,
    });
    let grammar = Grammar::pintaildb();
    let rule = grammar
        .rule("TopLevelStatement")
        .expect("the grammar has a TopLevelStatement rule");
    let mut matcher = Matcher::new(grammar, &prefix);
    matcher.cursor = Some(prefix.len() - 1);
    matcher.use_labels = true;
    matcher.expand_labels = expand_labels;
    matcher.match_rule(rule, 0);

    let mut result = Expected::default();
    let mut seen = std::collections::HashSet::new();
    for suggestion in &matcher.suggestions {
        let is_keyword = suggestion.state == SuggestionState::Keyword;
        if !is_keyword {
            result.identifier_mask |= identifier_mask(suggestion.state);
        }
        if let Some(label) = suggestion.label {
            if !result.labels.contains(&label) {
                result.labels.push(label);
            }
            if !is_keyword {
                continue;
            }
        }
        if is_keyword {
            let keyword = &suggestion.keyword;
            if !keyword.is_empty() && seen.insert(keyword.to_lowercase()) {
                result.keywords.push(keyword.to_uppercase());
            }
            continue;
        }
        if let Some(description) = category_description(suggestion.state)
            && !result.categories.contains(&description)
        {
            result.categories.push(description);
        }
    }
    result.keywords.sort();
    result
}

/// A keyword the identifier positions here accept as an identifier is no alternative worth naming.
fn is_redundant_keyword(keyword: &str, expected: &Expected) -> bool {
    is_word_keyword(keyword) && keywords::categories(keyword) & expected.identifier_mask != 0
}

/// `StringUtil::DamerauLevenshteinDistance`, case-insensitive.
fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a = a.to_lowercase().into_bytes();
    let b = b.to_lowercase().into_bytes();
    let width = b.len() + 1;
    let mut score = vec![0usize; (a.len() + 1) * width];
    for i in 0..=a.len() {
        score[i * width] = i;
    }
    for (j, cell) in score.iter_mut().enumerate().take(width) {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (score[(i - 1) * width + j] + 1).min(score[i * width + j - 1] + 1);
            best = best.min(score[(i - 1) * width + j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(score[(i - 2) * width + j - 2] + 1);
            }
            score[i * width + j] = best;
        }
    }
    score[a.len() * width + b.len()]
}

/// Expected keywords that `text` could be a misspelling of, closest first.
fn similar_keywords(text: &str, expected: &Expected) -> Vec<String> {
    if text.len() < 2 {
        return Vec::new();
    }
    // short words tolerate a single edit, longer ones two
    let max_distance = if text.len() <= 4 { 1 } else { 2 };
    let mut scored: Vec<(usize, &String)> = expected
        .keywords
        .iter()
        .filter(|k| is_word_keyword(k) && k.len() >= 2 && !is_redundant_keyword(k, expected))
        .map(|k| (damerau_levenshtein(text, k), k))
        .filter(|(distance, _)| *distance <= max_distance)
        .collect();
    scored.sort();
    scored.into_iter().map(|(_, k)| k.clone()).collect()
}

/// Whether replacing the token at `index` with `replacement` gets the parser past the failure.
fn substitution_advances(tokens: &[Token], start: usize, index: usize, replacement: &str, error: usize) -> bool {
    let (parses, furthest) = recognize(&edited(tokens, start, index, Edit::Replace, replacement));
    parses || start + furthest > error
}

/// "Did you mean" for the token at `index`, checked by re-parsing with the correction in place.
fn keyword_correction(
    tokens: &[Token],
    start: usize,
    index: usize,
    error: usize,
    expected: &Expected,
) -> Option<String> {
    const MAX_CANDIDATES: usize = 3;
    let text = &tokens[index].text;
    let candidates = if expected.labels.is_empty() {
        similar_keywords(text, expected)
    } else {
        // keywords that start a labelled rule (CASE, CAST, ...) are hidden behind the label
        similar_keywords(text, &expected_tokens(tokens, start, index, true))
    };
    candidates
        .iter()
        .take(MAX_CANDIDATES)
        .find(|c| substitution_advances(tokens, start, index, c, error))
        .map(|c| format!("Did you mean \"{c}\"?"))
}

/// `FindMissingToken`: a token whose insertion repairs the statement, and where it belongs.
fn find_missing_token(
    tokens: &[Token],
    start: usize,
    error: usize,
    expected: &Expected,
    previous_expected: &Expected,
) -> Option<(String, usize)> {
    // each candidate costs one parse of the statement
    const MAX_REPAIR_CANDIDATES: usize = 32;
    // a forgotten comma or closing bracket is the most common cause, so punctuation goes first
    for (i, punctuation) in [",", ")", "]", "}"].into_iter().enumerate() {
        if expected.accepts_identifiers() && i > 0 {
            // where an identifier would also fit, only a comma is a safe guess
            break;
        }
        if expected.has_keyword(punctuation) && edit_repairs(tokens, start, error, Edit::Insert, punctuation) {
            return Some((punctuation.to_string(), error));
        }
    }
    // a comma may be missing one token earlier, when the previous word was taken as an alias
    if error > start {
        let previous = &tokens[error - 1];
        if is_word_token(previous)
            && !keywords::is_keyword(&previous.text)
            && previous_expected.has_keyword(",")
            && edit_repairs(tokens, start, error - 1, Edit::Insert, ",")
        {
            return Some((",".to_string(), error - 1));
        }
    }
    if expected.accepts_identifiers() {
        // a missing identifier cannot be guessed
        return None;
    }
    let candidates: Vec<&String> = expected.keywords.iter().filter(|k| is_word_keyword(k)).collect();
    if candidates.is_empty() || candidates.len() > MAX_REPAIR_CANDIDATES {
        return None;
    }
    let mut repairs = Vec::new();
    for candidate in candidates {
        if repairs.len() > 1 {
            // only a unique keyword repair is reported
            break;
        }
        if edit_repairs(tokens, start, error, Edit::Insert, candidate) {
            repairs.push(candidate.clone());
        }
    }
    if repairs.len() != 1 {
        return None;
    }
    Some((repairs.remove(0), error))
}

/// Keywords and punctuation can be stray; opening brackets are not, as nesting repeats them.
fn is_droppable(token: &Token) -> bool {
    if token.token_type == TokenType::Operator {
        return !matches!(token.text.as_str(), "(" | "[" | "{");
    }
    is_word_token(token) && keywords::is_keyword(&token.text)
}

/// Whether the token at `index` repeats its predecessor and dropping it repairs the statement.
fn is_repeated_token(tokens: &[Token], start: usize, index: usize) -> bool {
    if index <= start || !tokens[index - 1].text.eq_ignore_ascii_case(&tokens[index].text) {
        return false;
    }
    // a word followed by "(", as in "COUNT COUNT(*)", is a doubled function name
    let repeated_function = is_word_token(&tokens[index]) && tokens.get(index + 1).is_some_and(|t| t.text == "(");
    if !is_droppable(&tokens[index]) && !repeated_function {
        return false;
    }
    edit_repairs(tokens, start, index, Edit::Delete, "")
}

fn find_repeated_token(tokens: &[Token], start: usize, error: usize) -> Option<usize> {
    if is_repeated_token(tokens, start, error) {
        return Some(error);
    }
    if error > start && is_repeated_token(tokens, start, error - 1) {
        return Some(error - 1);
    }
    None
}

/// Whether the failing token is stray where only literal tokens fit, and dropping it repairs.
fn is_stray_token(tokens: &[Token], start: usize, error: usize, expected: &Expected) -> bool {
    !expected.accepts_identifiers()
        && is_droppable(&tokens[error])
        && edit_repairs(tokens, start, error, Edit::Delete, "")
}

fn describe_expected(expected: &Expected) -> String {
    // long lists tell the user nothing
    const MAX_EXPECTED: usize = 8;
    let mut items: Vec<String> = expected
        .keywords
        .iter()
        .filter(|k| !is_redundant_keyword(k, expected))
        .map(|k| format!("\"{k}\""))
        .collect();
    items.extend(expected.labels.iter().map(|l| l.to_string()));
    items.extend(expected.categories.iter().map(|c| c.to_string()));
    if items.len() > MAX_EXPECTED {
        if expected.labels.is_empty() || expected.labels.len() + expected.categories.len() > MAX_EXPECTED {
            return String::new();
        }
        items = expected
            .labels
            .iter()
            .chain(&expected.categories)
            .map(|s| s.to_string())
            .collect();
    }
    match items.len() {
        0 => String::new(),
        1 => format!("Expected {}", items[0]),
        _ => format!("Expected one of: {}", items.join(", ")),
    }
}

fn unexpected(tokens: &[Token], index: usize) -> (String, usize) {
    (format!("Unexpected \"{}\"", tokens[index].text), index)
}

/// `FindHint`: the most specific hint for the failure, and the token it is about.
fn find_hint(tokens: &[Token], start: usize, error: usize) -> (String, usize) {
    let expected = expected_tokens(tokens, start, error, false);
    let error_token = &tokens[error];
    let at_end = is_end_of_input(error_token);
    if !at_end
        && is_word_token(error_token)
        && let Some(correction) = keyword_correction(tokens, start, error, error, &expected)
    {
        return (correction, error);
    }

    // a misspelled keyword or a missing comma often hides one token earlier, in a word taken as an alias
    let previous_is_word =
        error > start && is_word_token(&tokens[error - 1]) && !keywords::is_keyword(&tokens[error - 1].text);
    let mut previous_expected = Expected::default();
    if previous_is_word {
        previous_expected = expected_tokens(tokens, start, error - 1, false);
        if let Some(correction) = keyword_correction(tokens, start, error - 1, error, &previous_expected) {
            return (correction, error - 1);
        }
    }

    if !at_end && let Some(repeated) = find_repeated_token(tokens, start, error) {
        return unexpected(tokens, repeated);
    }
    if let Some((text, index)) = find_missing_token(tokens, start, error, &expected, &previous_expected) {
        return (format!("Missing \"{text}\""), index);
    }
    if !at_end && is_stray_token(tokens, start, error, &expected) {
        return unexpected(tokens, error);
    }
    (describe_expected(&expected), error)
}

/// `PEGSyntaxError::Create`: the syntax error of the statement starting at token `start`, which
/// failed at token `failure`.
pub(crate) fn create(tokens: &[Token], start: usize, failure: usize) -> Error {
    // hints re-parse the statement several times; huge statements get none
    const MAX_HINT_TOKENS: usize = 5000;
    let error = failure.min(tokens.len() - 1).max(start);
    let mut at_end = is_end_of_input(&tokens[error]);
    let (hint, hint_index) = if tokens.len() - start <= MAX_HINT_TOKENS {
        find_hint(tokens, start, error)
    } else {
        (String::new(), error)
    };
    let mut report = error;
    if hint_index != error {
        // the hint is about an earlier token, so the error is reported there
        report = hint_index;
        at_end = false;
    }
    let mut message = if at_end {
        // the end of input has no text to underline
        if report > start {
            report -= 1;
        }
        "syntax error at end of input".to_string()
    } else {
        format!("syntax error at or near \"{}\"", tokens[report].text)
    };
    if !hint.is_empty() {
        message.push('\n');
        message.push_str(&hint);
    }
    let error = Error::new(ErrorKind::Parser, message);
    let token = &tokens[report];
    if is_end_of_input(token) {
        error.with_position(token.offset)
    } else {
        error.with_location(token.offset, token.text.len())
    }
}

#[cfg(test)]
mod tests {
    use super::damerau_levenshtein;

    #[test]
    fn distance_counts_transpositions_once() {
        assert_eq!(damerau_levenshtein("GRUOP", "group"), 1);
        assert_eq!(damerau_levenshtein("FORM", "FROM"), 1);
        assert_eq!(damerau_levenshtein("SELEC", "SELECT"), 1);
        assert_eq!(damerau_levenshtein("abc", "xyz"), 3);
    }
}
