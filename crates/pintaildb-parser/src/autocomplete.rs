// Ported from cpp-baseline/src/parser/peg/autocomplete_core.cpp @ rust-port-baseline
//
//! SQL autocompletion (`GenerateAutoCompleteSuggestions`): the grammar says what may follow the
//! end of the input, a [`CatalogProvider`] turns that into names, and the names are ranked
//! against the unfinished last word (`ComputeSuggestions`).

use crate::ast::sql_identifier;
use crate::matcher::SuggestionState;
use pintaildb_common::string_util::{similarity_score, top_n_by_distance};
use std::collections::HashMap;

/// `CandidateType`: how a candidate is written back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateType {
    /// Cased like the prefix.
    Keyword,
    /// Quoted where needed.
    Identifier,
    /// As it is (file names).
    Literal,
}

/// `AutoCompleteCandidate`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub text: String,
    pub state: SuggestionState,
    /// The higher, the more likely the candidate is chosen.
    pub score_bonus: i32,
    pub candidate_type: CandidateType,
    /// Appended when the candidate is completed.
    pub extra_char: Option<char>,
}

impl Candidate {
    pub fn new(text: impl Into<String>, state: SuggestionState, score_bonus: i32) -> Self {
        Self {
            text: text.into(),
            state,
            score_bonus,
            candidate_type: CandidateType::Identifier,
            extra_char: None,
        }
    }
}

/// `AutoCompleteSuggestion`: one row of `sql_auto_complete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub text: String,
    /// Byte offset where the suggestion replaces the input.
    pub start: usize,
    /// `GetSuggestionType`
    pub suggestion_type: &'static str,
    pub score: usize,
    pub extra_char: Option<char>,
}

/// `AutoCompleteParameters`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameters {
    pub max_suggestion_count: usize,
    pub max_file_suggestion_count: usize,
    pub max_exact_suggestion_count: usize,
}

impl Default for Parameters {
    fn default() -> Self {
        Self {
            max_suggestion_count: 20,
            max_file_suggestion_count: 1,
            max_exact_suggestion_count: 100,
        }
    }
}

/// `AutoCompleteCatalogProvider`: the names the database knows.
pub trait CatalogProvider {
    /// The candidates for a kind of name other than a keyword or a file name.
    fn candidates(&mut self, state: SuggestionState) -> Vec<Candidate>;
    /// `SuggestFileName`: the files under the directory part of `prefix`, which is cut to its
    /// last component; `start` moves to where that component starts.
    fn file_candidates(&mut self, prefix: &mut String, start: &mut usize) -> Vec<Candidate>;
}

/// `GetSuggestionType`
pub fn suggestion_type(state: SuggestionState) -> &'static str {
    use SuggestionState::*;
    match state {
        Keyword => "keyword",
        CatalogName => "catalog",
        SchemaName => "schema",
        TableName => "table",
        TypeName => "type",
        ColumnName => "column",
        FileName => "file_name",
        Directory => "directory",
        ScalarFunctionName => "scalar_function",
        TableFunctionName => "table_function",
        PragmaName => "pragma_function",
        SettingName => "setting",
        Variable | BareLabel => "",
    }
}

/// `PreferCaseMatching`
fn prefer_case_matching(state: SuggestionState) -> bool {
    use SuggestionState::*;
    matches!(
        state,
        ScalarFunctionName | TableFunctionName | PragmaName | SettingName | FileName
    )
}

/// `GenerateAutoCompleteSuggestions`: the completions of the end of `sql`, best first.
pub fn auto_complete(sql: &str, provider: &mut dyn CatalogProvider, parameters: &Parameters) -> Vec<Suggestion> {
    let Some((suggestions, prefix)) = crate::completion_suggestions(sql) else {
        return Vec::new();
    };
    let mut word = prefix.word;
    let mut contains_files = false;
    let mut available = Vec::new();
    for suggestion in suggestions {
        let mut start = prefix.offset;
        let candidates = match suggestion.state {
            SuggestionState::Variable | SuggestionState::BareLabel => Vec::new(),
            SuggestionState::Keyword => vec![Candidate {
                text: suggestion.keyword.clone(),
                state: SuggestionState::Keyword,
                score_bonus: suggestion.score_bonus,
                candidate_type: CandidateType::Keyword,
                extra_char: suggestion.extra_char,
            }],
            SuggestionState::FileName => {
                if parameters.max_file_suggestion_count == 0 {
                    Vec::new()
                } else {
                    contains_files = true;
                    provider.file_candidates(&mut word, &mut start)
                }
            }
            state => provider.candidates(state),
        };
        for mut candidate in candidates {
            if candidate.extra_char.is_none() && suggestion.state != SuggestionState::Keyword {
                candidate.extra_char = suggestion.extra_char;
            }
            available.push((candidate, start));
        }
    }
    compute_suggestions(available, &word, parameters, contains_files)
}

/// `ComputeSuggestions`: candidates ranked by how well their start matches the prefix, less
/// their score bonus; past the fuzzy count only candidates that start with the prefix are kept.
fn compute_suggestions(
    candidates: Vec<(Candidate, usize)>,
    prefix: &str,
    parameters: &Parameters,
    contains_files: bool,
) -> Vec<Suggestion> {
    const BASE_SCORE: i32 = 10;
    const SUBSTRING_PENALTY: usize = 10;
    let mut scores = Vec::with_capacity(candidates.len());
    // case-insensitive: the first candidate of a text wins
    let mut matches: HashMap<String, (usize, usize)> = HashMap::new();
    let prefix_is_lower = prefix == prefix.to_lowercase();
    let prefix_is_upper = prefix == prefix.to_uppercase();
    let lower_prefix = prefix.to_lowercase();
    for (i, (candidate, _)) in candidates.iter().enumerate() {
        let mut text = candidate.text.clone();
        if let Some(c) = candidate.extra_char {
            text.push(c);
        }
        let key = text.to_lowercase();
        if matches.contains_key(&key) {
            continue;
        }
        let mut score = (BASE_SCORE - candidate.score_bonus).max(0) as usize;
        let match_score = if prefix.is_empty() {
            0
        } else if prefix.len() < text.len() {
            similarity_score(text.get(..prefix.len()).unwrap_or(&text), prefix)
        } else {
            similarity_score(&text, prefix)
        };
        let mut match_score = match_score;
        let state = candidate.state;
        if text.starts_with('.') {
            if matches!(state, SuggestionState::Directory | SuggestionState::FileName) {
                score += 1;
            }
        } else if state == SuggestionState::Directory && score > 0 {
            score -= 1;
        }
        if !text.to_lowercase().contains(&lower_prefix) {
            score += SUBSTRING_PENALTY;
        } else if prefer_case_matching(state) && !text.contains(prefix) {
            match_score += 1;
        }
        score += match_score;
        matches.insert(key, (i, match_score));
        scores.push((text, score));
    }
    let fuzzy_count = if contains_files {
        parameters.max_file_suggestion_count
    } else {
        parameters.max_suggestion_count
    };
    let count = parameters.max_exact_suggestion_count.max(fuzzy_count);
    let mut results = Vec::new();
    for mut result in top_n_by_distance(scores, count, 999) {
        let (index, match_score) = matches[&result.to_lowercase()];
        if results.len() > fuzzy_count && !result.to_lowercase().starts_with(&lower_prefix) {
            break;
        }
        let (candidate, start) = &candidates[index];
        if candidate.extra_char.is_some() {
            result.pop();
        }
        result = match candidate.candidate_type {
            CandidateType::Keyword if prefix_is_lower => result.to_lowercase(),
            CandidateType::Keyword if prefix_is_upper => result.to_uppercase(),
            CandidateType::Identifier => sql_identifier(&result),
            _ => result,
        };
        if let Some(c) = candidate.extra_char {
            result.push(c);
        }
        results.push(Suggestion {
            text: result,
            start: *start,
            suggestion_type: suggestion_type(candidate.state),
            score: match_score,
            extra_char: candidate.extra_char,
        });
    }
    results
}
