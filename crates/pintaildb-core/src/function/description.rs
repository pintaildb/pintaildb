//! The descriptions of the built-in functions that `pintaildb_functions()` shows: description, examples,
//! categories and parameter names, per overload. The text is in `descriptions.json`; `descriptions.rs` is
//! generated from it by `tools/function_docs.py rust`.

#[path = "descriptions.rs"]
mod table;

/// `FunctionDescription`: what is known about one overload, or about every overload of a function when it
/// has a single description.
#[derive(Debug)]
pub struct FunctionDescription {
    pub parameter_names: &'static [&'static str],
    /// type names, as SQL writes them; `ANY` matches every type
    pub parameter_types: &'static [&'static str],
    pub description: &'static str,
    pub examples: &'static [&'static str],
    pub categories: &'static [&'static str],
}

/// The descriptions of the function (or alias) with this name.
pub fn descriptions(name: &str) -> &'static [FunctionDescription] {
    table::DESCRIPTIONS
        .binary_search_by(|(n, _)| (*n).cmp(name))
        .map_or(&[], |i| table::DESCRIPTIONS[i].1)
}

/// `GetFunctionDescriptionIndex`: the description of the overload with these parameter types. A function
/// with one description uses it for every overload whose types do not contradict it; with several, the
/// most specific match wins (an exact type before `ANY`).
pub fn describe(name: &str, parameter_types: &[String]) -> Option<&'static FunctionDescription> {
    let all = descriptions(name);
    if let [only] = all {
        let fits = only
            .parameter_types
            .iter()
            .zip(parameter_types)
            .all(|(described, actual)| *described == "ANY" || same_type(described, actual));
        return fits.then_some(only);
    }
    all.iter()
        .filter_map(|d| specificity(d, parameter_types).map(|score| (score, d)))
        .min_by_key(|(score, _)| *score)
        .map(|(_, d)| d)
}

/// `CalcDescriptionSpecificity`: how many `ANY`s the match needs, or `None` when it does not match.
fn specificity(description: &FunctionDescription, parameter_types: &[String]) -> Option<usize> {
    if description.parameter_types.len() != parameter_types.len() {
        return None;
    }
    let mut any = 0;
    for (described, actual) in description.parameter_types.iter().zip(parameter_types) {
        if *described == "ANY" {
            any += 1;
        } else if !same_type(described, actual) {
            return None;
        }
    }
    Some(any)
}

/// Whether two type names name the same type, up to case, spaces and quoted field names. A bare `STRUCT`
/// (no fields) matches no struct, as a `LogicalType` parsed from it equals none with fields.
fn same_type(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case("STRUCT") {
        return false;
    }
    let canonical = |s: &str| {
        s.chars()
            .filter(|c| !c.is_whitespace() && *c != '"')
            .flat_map(char::to_uppercase)
            .collect::<String>()
    };
    canonical(a) == canonical(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn table_is_sorted_and_unique() {
        assert!(table::DESCRIPTIONS.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn one_description_covers_every_overload() {
        let d = describe("md5", &types(&["VARCHAR"])).unwrap();
        assert!(!d.description.is_empty());
        assert!(describe("md5", &types(&["BLOB"])).is_some());
    }

    #[test]
    fn several_descriptions_pick_the_matching_overload() {
        let list = describe("strptime", &types(&["VARCHAR", "VARCHAR[]"])).unwrap();
        let single = describe("strptime", &types(&["VARCHAR", "VARCHAR"])).unwrap();
        assert_eq!(list.parameter_names, ["text", "format-list"]);
        assert_eq!(single.parameter_names, ["text", "format"]);
        assert!(describe("strptime", &types(&["VARCHAR"])).is_none());
    }

    #[test]
    fn an_alias_has_examples_with_its_own_name() {
        let d = describe("array_filter", &types(&["ANY[]", "LAMBDA"])).unwrap();
        assert!(
            d.examples.iter().all(|e| e.starts_with("array_filter")),
            "{:?}",
            d.examples
        );
    }

    #[test]
    fn unknown_functions_have_none() {
        assert!(describe("no_such_function", &[]).is_none());
    }
}
