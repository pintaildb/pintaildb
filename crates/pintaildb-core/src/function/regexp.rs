// Ported from cpp-baseline/src/function/scalar/string/regexp.cpp and regexp/*.cpp @ rust-port-baseline
//
//! The regular expression functions, over the `regex` crate instead of RE2. Both are linear-time
//! engines without backreferences, and their syntax mostly agrees. They match bytes, as RE2 does, so
//! that RE2's `\C` (any one byte) can be had.

use super::bit_functions::strict_rows;
use super::nested::row_wise;
use super::{ScalarCallback, ScalarFunction, ScalarFunctionSet};
use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};
use regex::bytes::{Regex, RegexBuilder};
use std::cell::RefCell;
use std::collections::HashMap;

/// The message RE2 has for what the `regex` crate reports as `error`, which shows the pattern with
/// carets under the part it means.
fn regex_error(error: &str, pattern: &str) -> String {
    let lines: Vec<&str> = error.lines().collect();
    let reason = lines
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix("error: "))
        .unwrap_or("");
    let span = lines
        .iter()
        .position(|line| line.trim_start().starts_with('^'))
        .filter(|at| *at > 0)
        .and_then(|at| {
            let (text, carets) = (lines[at - 1].trim_start(), lines[at]);
            let indent = lines[at - 1].len() - text.len();
            let start = carets.find('^')?.checked_sub(indent)?;
            let end = carets.rfind('^')?.checked_sub(indent)? + 1;
            text.chars().skip(start).take(end - start).collect::<String>().into()
        })
        .unwrap_or_else(|| pattern.to_string());
    match reason {
        "unclosed group" => format!("missing ): {pattern}"),
        "unclosed character class" => format!("missing ]: {span}"),
        "repetition operator missing expression" => format!("no argument for repetition operator: {span}"),
        "unrecognized escape sequence"
        | "invalid hexadecimal digit"
        | "invalid Unicode scalar value"
        | "hexadecimal literal is not a Unicode scalar value" => {
            format!("invalid escape sequence: {span}")
        }
        _ => format!("Invalid regular expression: {error}"),
    }
}

/// A compiled pattern: whether it has `\C`, which can match part of a character, so that what it gives
/// must be checked to be UTF-8 (`VerifyUTF8Result`).
#[derive(Clone)]
struct Compiled {
    regex: Regex,
    single_byte: bool,
}

impl Compiled {
    /// `VerifyUTF8Result`: a string a pattern with `\C` gave is one
    fn check(&self, bytes: &[u8]) -> Result<()> {
        if self.single_byte && std::str::from_utf8(bytes).is_err() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Regular expression result is not valid UTF-8 - \\C matched part of a character",
            ));
        }
        Ok(())
    }
}

thread_local! {
    static CACHE: RefCell<HashMap<String, Compiled>> = RefCell::new(HashMap::new());
}

/// How the option letters of `ParseRegexOptions` read.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Options {
    case_insensitive: bool,
    dot_matches_newline: bool,
    literal: bool,
    global: bool,
    /// `k`: the input when nothing matches, for `regexp_extract`
    keep: bool,
}

fn parse_options(options: &str) -> Result<Options> {
    let mut parsed = Options::default();
    for option in options.chars() {
        match option {
            'c' => parsed.case_insensitive = false,
            'i' => parsed.case_insensitive = true,
            'l' => parsed.literal = true,
            // newline-sensitive: `.` does not match a newline, as without an option
            'm' | 'n' | 'p' => parsed.dot_matches_newline = false,
            'g' => parsed.global = true,
            'k' => parsed.keep = true,
            's' => parsed.dot_matches_newline = true,
            ' ' | '\t' | '\n' => {}
            other => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("Unrecognized Regex option {other}"),
                ));
            }
        }
    }
    Ok(parsed)
}

/// RE2's Perl mode refuses a repetition operator right after another: `a**`, `a++` (a possessive
/// quantifier elsewhere), `a{2}*`; only `?` may follow, once, for a non-greedy repetition.
fn check_stacked_repetition(pattern: &str) -> Result<()> {
    let bytes = pattern.as_bytes();
    let mut last_repeat: Option<usize> = None;
    let mut at = 0;
    let counted = |at: usize| -> Option<usize> {
        // `{n}`, `{n,}`, `{n,m}`: the end of it
        let rest = &pattern[at..];
        let close = rest.find('}')?;
        let inner = &rest[1..close];
        let (low, high) = inner.split_once(',').unwrap_or((inner, "0"));
        (!low.is_empty() && low.bytes().all(|b| b.is_ascii_digit()) && high.bytes().all(|b| b.is_ascii_digit()))
            .then_some(at + close + 1)
    };
    while at < bytes.len() {
        let byte = bytes[at];
        let repeat_end = match byte {
            b'*' | b'+' | b'?' => Some(at + 1),
            b'{' => counted(at),
            _ => None,
        };
        if let Some(mut end) = repeat_end {
            if bytes.get(end) == Some(&b'?') {
                end += 1;
            }
            if let Some(start) = last_repeat {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("bad repetition operator: {}", &pattern[start..end]),
                ));
            }
            last_repeat = Some(at);
            at = end;
            continue;
        }
        last_repeat = None;
        match byte {
            b'\\' => at += 2,
            b'[' => {
                // a class up to its `]`, which may come first
                at += 1;
                if bytes.get(at) == Some(&b'^') {
                    at += 1;
                }
                if bytes.get(at) == Some(&b']') {
                    at += 1;
                }
                while at < bytes.len() && bytes[at] != b']' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'(' if bytes.get(at + 1) == Some(&b'?') => at += 2,
            _ => at += 1,
        }
    }
    Ok(())
}

/// RE2's `\C` (any one byte, even inside a character), outside a character class, as the `regex` crate has it,
/// or `None` of a pattern without one.
fn single_byte_pattern(pattern: &str) -> Option<String> {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut found = false;
    let mut in_class = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('C') if !in_class => {
                    out += "(?s-u:.)";
                    found = true;
                }
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                in_class = true;
                out.push('[');
                // a `]` first in a class is one of its characters
                if chars.peek() == Some(&'^') {
                    out.push(chars.next().expect("peeked"));
                }
                if chars.peek() == Some(&']') {
                    out.push(chars.next().expect("peeked"));
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            other => out.push(other),
        }
    }
    found.then_some(out)
}

fn compile(pattern: &str, options: Options, anchored: bool) -> Result<Compiled> {
    let key = format!("{options:?}{anchored}{pattern}");
    if let Some(compiled) = CACHE.with(|cache| cache.borrow().get(&key).cloned()) {
        return Ok(compiled);
    }
    if !options.literal {
        check_stacked_repetition(pattern)?;
    }
    let single_byte = if options.literal {
        None
    } else {
        single_byte_pattern(pattern)
    };
    let source = if options.literal {
        regex::escape(pattern)
    } else {
        single_byte.clone().unwrap_or_else(|| pattern.to_string())
    };
    let source = if anchored { format!("^(?:{source})$") } else { source };
    let regex = RegexBuilder::new(&source)
        .case_insensitive(options.case_insensitive)
        .dot_matches_new_line(options.dot_matches_newline)
        // RE2 reads `\123` as an octal character code
        .octal(true)
        .build()
        .map_err(|error| Error::new(ErrorKind::InvalidInput, regex_error(&error.to_string(), pattern)))?;
    let compiled = Compiled {
        regex,
        single_byte: single_byte.is_some(),
    };
    CACHE.with(|cache| cache.borrow_mut().insert(key, compiled.clone()));
    Ok(compiled)
}

/// The pattern of each row, compiled once while the pattern and the options stay the same, as they do for a
/// constant pattern.
struct Patterns {
    anchored: bool,
    global_ok: bool,
    keep_ok: bool,
    last: Option<(Vec<u8>, Vec<u8>, Options, Compiled)>,
}

impl Patterns {
    fn new(anchored: bool, global_ok: bool, keep_ok: bool) -> Self {
        Self {
            anchored,
            global_ok,
            keep_ok,
            last: None,
        }
    }

    /// The pattern `pattern` with the options `options` (none when NULL or not given), and the options.
    fn get(&mut self, pattern: &[u8], options: Option<&[u8]>) -> Result<(&Compiled, Options)> {
        let options = options.unwrap_or_default();
        let same = self
            .last
            .as_ref()
            .is_some_and(|(p, o, ..)| p.as_slice() == pattern && o.as_slice() == options);
        if !same {
            let parsed = parse_options(&String::from_utf8_lossy(options))?;
            check_option_letters(parsed, self.global_ok, self.keep_ok)?;
            let compiled = compile(&String::from_utf8_lossy(pattern), parsed, self.anchored)?;
            self.last = Some((pattern.to_vec(), options.to_vec(), parsed, compiled));
        }
        let (_, _, parsed, compiled) = self.last.as_ref().expect("set above");
        Ok((compiled, *parsed))
    }
}

/// The arguments of a call as unified formats, and the rows to work out: one when all are constant.
struct Rows {
    formats: Vec<UnifiedFormat>,
    rows: usize,
    constant: bool,
}

impl Rows {
    fn new(args: &DataChunk) -> Self {
        let count = args.len();
        let constant = args.columns().iter().all(|c| c.vector_type() == VectorType::Constant);
        Self {
            formats: args.columns().iter().map(|c| c.to_unified(count)).collect(),
            rows: if constant { 1.min(count) } else { count },
            constant,
        }
    }

    /// The string of argument `at` in row `row`, `None` when NULL or not given.
    fn str(&self, at: usize, row: usize) -> Option<&[u8]> {
        let format = self.formats.get(at)?;
        format.is_valid(row).then(|| format.str_at(row))
    }

    fn is_null(&self, at: usize, row: usize) -> bool {
        self.formats.get(at).is_some_and(|f| !f.is_valid(row))
    }
}

/// Writes the boolean `f` gives each row (`None` for NULL) to `result`.
fn write_bools(rows: &Rows, result: &mut Vector, mut f: impl FnMut(usize) -> Result<Option<bool>>) -> Result<()> {
    result.prepare_flat(rows.rows.max(1));
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<bool>();
        for (row, slot) in out.iter_mut().enumerate().take(rows.rows) {
            match f(row)? {
                Some(value) => *slot = value,
                None => nulls.push(row),
            }
        }
    }
    nulls.into_iter().for_each(|row| result.set_null(row, true));
    if rows.constant {
        result.set_constant();
    }
    Ok(())
}

/// Writes the string `f` puts in the buffer for each row (`false` for NULL) to `result`.
fn write_strings(
    rows: &Rows,
    result: &mut Vector,
    mut f: impl FnMut(usize, &mut Vec<u8>) -> Result<bool>,
) -> Result<()> {
    result.prepare_flat(rows.rows.max(1));
    let mut error = None;
    result.write_strs(rows.rows, |row, buffer| {
        if error.is_some() {
            return false;
        }
        f(row, buffer).unwrap_or_else(|e| {
            error = Some(e);
            false
        })
    });
    if let Some(error) = error {
        return Err(error);
    }
    if rows.constant {
        result.set_constant();
    }
    Ok(())
}

/// The items of the lists, one after the other: their bytes, where each ends, and which are NULL.
#[derive(Default)]
struct ListItems {
    bytes: Vec<u8>,
    ends: Vec<usize>,
    nulls: Vec<usize>,
}

impl ListItems {
    fn push(&mut self, item: Option<&[u8]>) {
        match item {
            Some(item) => self.bytes.extend_from_slice(item),
            None => self.nulls.push(self.ends.len()),
        }
        self.ends.push(self.bytes.len());
    }
}

/// Writes the list of strings `f` adds to the items for each row (`false` for NULL) to `result`.
fn write_lists(
    rows: &Rows,
    result: &mut Vector,
    mut f: impl FnMut(usize, &mut ListItems) -> Result<bool>,
) -> Result<()> {
    let ty = result.logical_type().clone();
    let mut items = ListItems::default();
    let mut entries = Vec::with_capacity(rows.rows);
    let mut nulls = Vec::new();
    for row in 0..rows.rows {
        let start = items.ends.len();
        if !f(row, &mut items)? {
            items.ends.truncate(start);
            nulls.push(row);
        }
        entries.push(ListEntry::new(start as u64, (items.ends.len() - start) as u64));
    }
    let total = items.ends.len();
    let mut child = Vector::new(LogicalType::VARCHAR, total.max(1));
    child.set_strs_owned(items.bytes, &items.ends);
    for at in items.nulls {
        child.set_null(at, true);
    }
    *result = Vector::new(ty, rows.rows.max(1));
    result.data_mut::<ListEntry>()[..rows.rows].copy_from_slice(&entries);
    result.set_list_size(total);
    *result.list_child_mut() = child;
    for row in nulls {
        result.set_null(row, true);
    }
    if rows.constant {
        result.set_constant();
    }
    Ok(())
}

/// `AdvanceOneUTF8Basic`: past the character at `at`, or one byte where none starts there (`\C` can leave a match
/// inside one).
fn advance_one(input: &[u8], at: usize) -> usize {
    let Some(&first) = input.get(at) else {
        return 1;
    };
    let len = match first {
        b if b & 0x80 == 0 => 1,
        b if b & 0xE0 == 0xC0 => 2,
        b if b & 0xF0 == 0xE0 => 3,
        b if b & 0xF8 == 0xF0 => 4,
        _ => return 1,
    };
    if at + len > input.len() { 1 } else { len }
}

fn text(value: &Value) -> String {
    match value.data() {
        ValueData::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => unreachable!("a string"),
    }
}

/// `ParseRegexOptions`: `g` only for `regexp_replace`, `k` only for `regexp_extract`.
fn check_option_letters(options: Options, global_ok: bool, keep_ok: bool) -> Result<()> {
    if options.global && !global_ok {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Option 'g' (global replace) is only valid for regexp_replace",
        ));
    }
    if options.keep && !keep_ok {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Option 'k' (keep input on no match) is only valid for regexp_extract",
        ));
    }
    Ok(())
}

/// The options of the regex functions with the pattern struct of `bind_regexp_struct`, of a row of values.
fn options_for(row: &[Value], at: usize, global_ok: bool, keep_ok: bool) -> Result<Options> {
    let options = match row.get(at) {
        Some(options) if !options.is_null() => parse_options(&text(options))?,
        _ => Options::default(),
    };
    check_option_letters(options, global_ok, keep_ok)?;
    Ok(options)
}

/// `regexp_matches` and `regexp_full_match`: whether the pattern matches somewhere, or all of the string.
fn matches_with(args: &DataChunk, result: &mut Vector, anchored: bool) -> Result<()> {
    let rows = Rows::new(args);
    let mut patterns = Patterns::new(anchored, false, false);
    write_bools(&rows, result, |row| {
        let (Some(input), Some(pattern)) = (rows.str(0, row), rows.str(1, row)) else {
            return Ok(None);
        };
        if rows.is_null(2, row) {
            return Ok(None);
        }
        let (compiled, _) = patterns.get(pattern, rows.str(2, row))?;
        Ok(Some(compiled.regex.is_match(input)))
    })
}

fn regexp_matches(args: &DataChunk, result: &mut Vector) -> Result<()> {
    matches_with(args, result, false)
}

fn regexp_full_match(args: &DataChunk, result: &mut Vector) -> Result<()> {
    matches_with(args, result, true)
}

/// RE2's `\1` in a rewrite string, as the `regex` crate wants it.
fn rewrite(replacement: &str) -> String {
    let mut out = String::with_capacity(replacement.len());
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(digit) if digit.is_ascii_digit() => out += &format!("${{{digit}}}"),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => {}
            },
            '$' => out += "$$",
            other => out.push(other),
        }
    }
    out
}

/// RE2's `CheckRewriteString`: a backslash takes a digit or another backslash, and the
/// groups it names exist.
fn check_rewrite(replacement: &str, groups: usize) -> Result<()> {
    let invalid = |message: String| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid replacement string for regexp_replace: {message}"),
        )
    };
    let mut max_token = 0;
    let mut bytes = replacement.bytes();
    while let Some(c) = bytes.next() {
        if c != b'\\' {
            continue;
        }
        match bytes.next() {
            None => return Err(invalid("Rewrite schema error: '\\' not allowed at end.".to_string())),
            Some(b'\\') => {}
            Some(digit) if digit.is_ascii_digit() => max_token = max_token.max(usize::from(digit - b'0')),
            Some(_) => {
                return Err(invalid(
                    "Rewrite schema error: '\\' must be followed by a digit or '\\'.".to_string(),
                ));
            }
        }
    }
    if max_token > groups {
        return Err(invalid(format!(
            "Rewrite schema requests {max_token} matches, but the regexp only has {groups} parenthesized \
             subexpressions."
        )));
    }
    Ok(())
}

fn regexp_replace(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let rows = Rows::new(args);
    let mut patterns = Patterns::new(false, true, false);
    // the rewrite of the last replacement, checked against the last pattern
    let mut last_rewrite: Option<(Vec<u8>, usize, Vec<u8>)> = None;
    write_strings(&rows, result, |row, out| {
        let (Some(input), Some(pattern), Some(replacement)) = (rows.str(0, row), rows.str(1, row), rows.str(2, row))
        else {
            return Ok(false);
        };
        if rows.is_null(3, row) {
            return Ok(false);
        }
        let (compiled, options) = patterns.get(pattern, rows.str(3, row))?;
        let groups = compiled.regex.captures_len() - 1;
        if !last_rewrite
            .as_ref()
            .is_some_and(|(r, g, _)| r.as_slice() == replacement && *g == groups)
        {
            let text = String::from_utf8_lossy(replacement);
            check_rewrite(&text, groups)?;
            last_rewrite = Some((replacement.to_vec(), groups, rewrite(&text).into_bytes()));
        }
        let rewritten = last_rewrite.as_ref().expect("set above").2.as_slice();
        let replaced = if options.global {
            compiled.regex.replace_all(input, rewritten)
        } else {
            compiled.regex.replace(input, rewritten)
        };
        compiled.check(&replaced)?;
        out.extend_from_slice(&replaced);
        Ok(true)
    })
}

/// The group argument (the third) of row `row`: 0 without one, `None` when it is NULL.
fn group_at(rows: &Rows, row: usize) -> Option<i64> {
    let format = rows.formats.get(2)?;
    if format.is_valid(row) {
        Some(i64::from(format.data::<i32>()[format.sel.get(row)]))
    } else {
        None
    }
}

/// Whether the third argument is the group, rather than options given in its place.
fn has_group(args: &DataChunk) -> bool {
    args.column_count() > 2 && args.column(2).logical_type().id() != LogicalTypeId::Varchar
}

fn regexp_extract(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let rows = Rows::new(args);
    let with_group = has_group(args);
    let mut patterns = Patterns::new(false, false, true);
    write_strings(&rows, result, |row, out| {
        // a NULL group is no NULL result
        let (Some(input), Some(pattern)) = (rows.str(0, row), rows.str(1, row)) else {
            return Ok(false);
        };
        let (compiled, options) = patterns.get(pattern, rows.str(3, row))?;
        // `RegexExtractBind`: a NULL group never captures
        let group = match with_group.then(|| group_at(&rows, row)) {
            None => 0,
            Some(None) => -1,
            Some(Some(group)) if !(0..=9).contains(&group) => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Group index must be between 0 and 9!",
                ));
            }
            Some(Some(group)) => group,
        };
        // `ExtractCaptureGroup`: a group the pattern does not have is no match
        let captured = usize::try_from(group)
            .ok()
            .filter(|&group| group < compiled.regex.captures_len())
            .and_then(|group| {
                compiled
                    .regex
                    .captures(input)
                    .map(|c| c.get(group).map_or(&[][..], |m| m.as_bytes()))
            });
        match captured {
            Some(captured) => {
                compiled.check(captured)?;
                out.extend_from_slice(captured);
            }
            None if options.keep => out.extend_from_slice(input),
            None => {}
        }
        Ok(true)
    })
}

fn regexp_extract_all(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let rows = Rows::new(args);
    let with_group = has_group(args);
    let mut patterns = Patterns::new(false, false, false);
    write_lists(&rows, result, |row, items| {
        let (Some(input), Some(pattern)) = (rows.str(0, row), rows.str(1, row)) else {
            return Ok(false);
        };
        let (compiled, _) = patterns.get(pattern, rows.str(3, row))?;
        let regex = &compiled.regex;
        // `GetGroupIndex`: a NULL group makes the result NULL
        let group = if with_group {
            match group_at(&rows, row) {
                Some(group) => group,
                None => return Ok(false),
            }
        } else {
            0
        };
        // `ExtractAllMatches`: a negative group matches nothing, and one the pattern does not have
        // is an error once something matches
        let Ok(group) = usize::try_from(group) else {
            return Ok(true);
        };
        let groups = regex.captures_len() - 1;
        if group > groups {
            if regex.is_match(input) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("Pattern has {groups} groups. Cannot access group {group}"),
                ));
            }
            return Ok(true);
        }
        // `ExtractAllMatches`: an empty match moves one character on, and one at the end is the last
        let mut start = 0;
        while start <= input.len() {
            let Some(captures) = regex.captures_at(input, start) else {
                break;
            };
            let matched = captures.get(0).expect("the whole match");
            // a group that took no part in the match is NULL
            let item = captures.get(group).map(|m| m.as_bytes());
            if let Some(item) = item {
                compiled.check(item)?;
            }
            items.push(item);
            start = matched.end();
            if matched.is_empty() {
                start += advance_one(input, start);
            }
        }
        Ok(true)
    })
}

/// `StringSplitter::Split` with `RegexpStringSplit`: a match that is empty where the part starts
/// splits off one character, and an empty pattern splits an empty string into nothing.
fn split_regex<'a>(input: &'a [u8], pattern: &[u8], regex: &Regex) -> Vec<&'a [u8]> {
    if input.is_empty() && pattern.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0;
    while start < input.len() {
        let Some(found) = regex.find_at(input, start) else {
            break;
        };
        let (mut position, size) = (found.start(), found.len());
        if size == 0 && position == start {
            position += advance_one(input, start);
            if position >= input.len() {
                break;
            }
        }
        parts.push(&input[start..position]);
        start = position + size;
    }
    parts.push(&input[start.min(input.len())..]);
    parts
}

fn regexp_split(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let rows = Rows::new(args);
    let mut patterns = Patterns::new(false, false, false);
    write_lists(&rows, result, |row, items| {
        let (Some(input), Some(pattern)) = (rows.str(0, row), rows.str(1, row)) else {
            return Ok(false);
        };
        let (compiled, _) = patterns.get(pattern, rows.str(2, row))?;
        for part in split_regex(input, pattern, &compiled.regex) {
            compiled.check(part)?;
            items.push(Some(part));
        }
        Ok(true)
    })
}

fn regexp_escape(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let mut out = String::new();
        for c in text(&row[0]).chars() {
            if !c.is_alphanumeric() && c != '_' {
                out.push('\\');
            }
            out.push(c);
        }
        Ok(Value::varchar(out))
    })
}

pub fn regexp_functions() -> Vec<ScalarFunctionSet> {
    let v = LogicalType::VARCHAR;
    let b = LogicalType::BOOLEAN;
    let i = LogicalType::INTEGER;
    let list = LogicalType::list(LogicalType::VARCHAR);
    let mut sets = Vec::new();
    let mut add = |name: &str, overloads: Vec<(Vec<LogicalType>, LogicalType, ScalarCallback)>| {
        let mut set = ScalarFunctionSet::new(name);
        for (arguments, return_type, callback) in overloads {
            set.add(ScalarFunction::new(name, arguments, return_type, callback));
        }
        sets.push(set);
    };
    for (name, callback) in [
        ("regexp_matches", regexp_matches as ScalarCallback),
        ("regexp_full_match", regexp_full_match),
    ] {
        add(
            name,
            vec![
                (vec![v.clone(), v.clone()], b.clone(), callback),
                (vec![v.clone(), v.clone(), v.clone()], b.clone(), callback),
            ],
        );
    }
    add(
        "regexp_replace",
        vec![
            (
                vec![v.clone(), v.clone(), v.clone()],
                v.clone(),
                regexp_replace as ScalarCallback,
            ),
            (
                vec![v.clone(), v.clone(), v.clone(), v.clone()],
                v.clone(),
                regexp_replace,
            ),
        ],
    );
    add(
        "regexp_extract",
        vec![
            (vec![v.clone(), v.clone()], v.clone(), regexp_extract as ScalarCallback),
            (vec![v.clone(), v.clone(), i.clone()], v.clone(), regexp_extract),
            (
                vec![v.clone(), v.clone(), i.clone(), v.clone()],
                v.clone(),
                regexp_extract,
            ),
        ],
    );
    add(
        "regexp_extract_all",
        vec![
            (
                vec![v.clone(), v.clone()],
                list.clone(),
                regexp_extract_all as ScalarCallback,
            ),
            (vec![v.clone(), v.clone(), i.clone()], list.clone(), regexp_extract_all),
            (
                vec![v.clone(), v.clone(), i.clone(), v.clone()],
                list.clone(),
                regexp_extract_all,
            ),
        ],
    );
    for name in ["string_split_regex", "str_split_regex", "regexp_split_to_array"] {
        add(
            name,
            vec![
                (vec![v.clone(), v.clone()], list.clone(), regexp_split as ScalarCallback),
                (vec![v.clone(), v.clone(), v.clone()], list.clone(), regexp_split),
            ],
        );
    }
    add(
        "regexp_escape",
        vec![(vec![v.clone()], v.clone(), regexp_escape as ScalarCallback)],
    );
    sets
}

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message.into())
}

/// `regexp_extract(string, pattern, ['a', 'b'][, options])` and the same of
/// `regexp_extract_all`: the groups as the fields of a STRUCT (`ParseGroupNameList`), of every
/// match for `regexp_extract_all`.
pub(crate) fn bind_regexp_struct(
    name: &str,
    children: Vec<crate::planner::expression::BoundExpr>,
) -> Result<crate::planner::expression::BoundExpr> {
    use crate::planner::expression::BoundExpr;
    let all = name == "regexp_extract_all";
    let fold = |expr: &BoundExpr| crate::execution::expression_executor::evaluate_scalar(expr);
    // `TryParseConstantPattern`: a NULL is no constant pattern either
    let pattern = if children[1].is_foldable() {
        Some(fold(&children[1].clone().cast_to(&LogicalType::VARCHAR, false))?).filter(|p| !p.is_null())
    } else {
        None
    };
    let Some(pattern) = pattern else {
        return Err(binder_error(if all {
            format!("{name} with LIST requires a constant pattern")
        } else {
            format!("{name} with LIST of group names requires a constant pattern")
        }));
    };
    let mut options = Options::default();
    if let Some(given) = children.get(3) {
        if !given.is_foldable() {
            return Err(binder_error(format!(
                "Argument #4 in function {name} must be a constant expression"
            )));
        }
        let given = fold(given)?;
        if given.is_null() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Regex options field must not be NULL",
            ));
        }
        options = parse_options(&given.try_to_string()?)?;
        if options.global || options.keep {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                if options.global {
                    "Option 'g' (global replace) is only valid for regexp_replace"
                } else {
                    "Option 'k' (keep input on no match) is only valid for regexp_extract"
                },
            ));
        }
    }
    if !children[2].is_foldable() {
        return Err(binder_error(format!(
            "Argument #3 in function {name} must be a constant expression"
        )));
    }
    let list = fold(&children[2])?;
    let ValueData::List(items) = list.data() else {
        return Err(binder_error("Group specification must be a non-NULL LIST"));
    };
    if items.is_empty() {
        return Err(binder_error("Group name list must be non-empty"));
    }
    let mut names: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        if item.is_null() {
            return Err(binder_error(format!("NULL group name in {name}")));
        }
        let group = item.try_to_string()?;
        if group.is_empty() {
            return Err(binder_error(format!("Empty group name in {name}")));
        }
        if names.iter().any(|n| n.eq_ignore_ascii_case(&group)) {
            return Err(binder_error(format!("Duplicate group name '{group}' in {name}")));
        }
        names.push(group);
    }
    let compiled = compile(&text(&pattern), options, false)
        .map_err(|e| binder_error(format!("Pattern failed to parse: {}", e.message)))?;
    let groups = compiled.regex.captures_len() - 1;
    if groups < names.len() {
        return Err(binder_error(format!(
            "Not enough capturing groups ({groups}) for provided names ({})",
            names.len()
        )));
    }
    let fields = LogicalType::struct_type(names.into_iter().map(|n| (n, LogicalType::VARCHAR)).collect());
    let mut arguments = children;
    arguments[0] = arguments[0].clone().cast_to(&LogicalType::VARCHAR, false);
    arguments[1] = arguments[1].clone().cast_to(&LogicalType::VARCHAR, false);
    Ok(if all {
        super::nested::bound_function(name, arguments, LogicalType::list(fields), regexp_extract_all_struct)
    } else {
        super::nested::bound_function(name, arguments, fields, regexp_extract_struct)
    })
}

/// `RegexExtractStructFunction`: the groups of the first match, empty without one.
fn regexp_extract_struct(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let count = ty.struct_children().len();
    row_wise(args, result, |row| {
        if row[0].is_null() || row[1].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        let compiled = compile(&text(&row[1]), options_for(row, 3, false, false)?, false)?;
        let input = text(&row[0]);
        let captures = compiled.regex.captures(input.as_bytes());
        let mut fields = Vec::with_capacity(count);
        for i in 1..=count {
            let field = captures
                .as_ref()
                .and_then(|c| c.get(i))
                .map_or(&[][..], |m| m.as_bytes());
            compiled.check(field)?;
            fields.push(Value::varchar(String::from_utf8_lossy(field)));
        }
        Value::new(ty.clone(), ValueData::Struct(fields))
    })
}

/// `ExtractStructAllSingleTuple`: the groups of every match, with an unmatched optional group
/// NULL.
fn regexp_extract_all_struct(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let element = ty.child_type().expect("a list of structs").clone();
    let count = element.struct_children().len();
    row_wise(args, result, |row| {
        if row[0].is_null() || row[1].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        let compiled = compile(&text(&row[1]), options_for(row, 3, false, false)?, false)?;
        let input = text(&row[0]);
        let input = input.as_bytes();
        let mut items = Vec::new();
        let mut start = 0;
        while start <= input.len() {
            let Some(captures) = compiled.regex.captures_at(input, start) else {
                break;
            };
            let matched = captures.get(0).expect("the whole match");
            let mut fields = Vec::with_capacity(count);
            for i in 1..=count {
                fields.push(match captures.get(i) {
                    Some(m) => {
                        compiled.check(m.as_bytes())?;
                        Value::varchar(String::from_utf8_lossy(m.as_bytes()))
                    }
                    None => Value::null(LogicalType::VARCHAR),
                });
            }
            items.push(Value::new(element.clone(), ValueData::Struct(fields))?);
            start = matched.end();
            if matched.is_empty() {
                start += advance_one(input, start);
            }
        }
        Value::new(ty.clone(), ValueData::List(items))
    })
}

/// `RegexInitLocalState`: a constant pattern compiles before the function runs, so a pattern that does not parse
/// fails without rows. The binder checks it, as no state is made for a function here.
pub(crate) fn check_constant_pattern(pattern: &str, options: Option<&str>) -> Result<()> {
    let options = match options {
        Some(options) => parse_options(options)?,
        None => Options::default(),
    };
    // only an error RE2 shares: the regex crate refuses some patterns RE2 takes
    match compile(pattern, options, false) {
        Err(error) if error.message.starts_with("Invalid regular expression:") => Ok(()),
        result => result.map(|_| ()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_byte_escape_outside_classes_only() {
        assert_eq!(single_byte_pattern("a\\C").as_deref(), Some("a(?s-u:.)"));
        assert_eq!(single_byte_pattern("\\\\C"), None);
        assert_eq!(single_byte_pattern("[\\C]"), None);
        assert_eq!(single_byte_pattern("[]\\C]\\C").as_deref(), Some("[]\\C](?s-u:.)"));
        assert_eq!(single_byte_pattern("abc"), None);
    }

    #[test]
    fn single_byte_results_are_checked() {
        let compiled = compile("\\C", Options::default(), false).expect("compiles");
        let found = compiled.regex.find("ä".as_bytes()).expect("a byte");
        assert_eq!(found.len(), 1);
        assert!(compiled.check(found.as_bytes()).is_err());
        assert!(compiled.check("a".as_bytes()).is_ok());
    }

    #[test]
    fn advance_one_steps_over_a_character_or_a_byte() {
        let input = "aäb".as_bytes();
        assert_eq!(advance_one(input, 0), 1);
        assert_eq!(advance_one(input, 1), 2);
        // inside the `ä`
        assert_eq!(advance_one(input, 2), 1);
        assert_eq!(advance_one(input, 4), 1);
    }
}
