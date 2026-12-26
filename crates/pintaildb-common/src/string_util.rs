// Ported from cpp-baseline/src/common/string_util.cpp (SimilarityRating, TopNStrings,
// CandidatesMessage) and cpp-baseline/third_party/jaro_winkler @ rust-port-baseline
//
//! String helpers for error messages: ranking the names a misspelled one may have meant.

use std::sync::OnceLock;

/// The Jaro similarity of two strings, in [0, 1].
fn jaro_similarity(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    let mut a_matched = vec![false; a.len()];
    let mut b_matched = vec![false; b.len()];
    let mut matches = 0usize;
    for (i, &c) in a.iter().enumerate() {
        let start = i.saturating_sub(window);
        let end = (i + window + 1).min(b.len());
        for j in start..end {
            if !b_matched[j] && b[j] == c {
                a_matched[i] = true;
                b_matched[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }
    let a_matches = a.iter().zip(&a_matched).filter(|(_, m)| **m).map(|(c, _)| c);
    let b_matches = b.iter().zip(&b_matched).filter(|(_, m)| **m).map(|(c, _)| c);
    let transpositions = a_matches.zip(b_matches).filter(|(x, y)| x != y).count() / 2;
    let m = matches as f64;
    (m / a.len() as f64 + m / b.len() as f64 + (m - transpositions as f64) / m) / 3.0
}

/// The text in lower case, one character for each as in the C++ baseline: `str::to_lowercase` gives two for `İ`, and
/// another sigma at the end of a word.
pub fn lower(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars().map(lower_char).collect()
}

/// The text in upper case, one character for each as in the C++ baseline.
pub fn upper(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_uppercase();
    }
    text.chars().map(upper_char).collect()
}

/// Appends [`lower`] of the text in `bytes` to `out`.
pub fn append_lower(bytes: &[u8], out: &mut Vec<u8>) {
    if bytes.is_ascii() {
        let start = out.len();
        out.extend_from_slice(bytes);
        out[start..].make_ascii_lowercase();
    } else {
        static TABLE: CaseTable = CaseTable::new(lower_char);
        append_with_table::<b'A'>(bytes, out, &TABLE);
    }
}

/// Appends [`upper`] of the text in `bytes` to `out`.
pub fn append_upper(bytes: &[u8], out: &mut Vec<u8>) {
    if bytes.is_ascii() {
        let start = out.len();
        out.extend_from_slice(bytes);
        out[start..].make_ascii_uppercase();
    } else {
        static TABLE: CaseTable = CaseTable::new(upper_char);
        append_with_table::<b'a'>(bytes, out, &TABLE);
    }
}

/// Appends `map` of each character; bytes that aren't UTF-8 become U+FFFD.
fn append_mapped(bytes: &[u8], out: &mut Vec<u8>, map: impl Fn(char) -> char) {
    for c in String::from_utf8_lossy(bytes).chars() {
        out.extend_from_slice(map(c).encode_utf8(&mut [0; 4]).as_bytes());
    }
}

/// The UTF-8 of the other case of the 64 characters that differ only in their last byte, with its length in the fourth
/// byte.
type CaseBlock = [[u8; 4]; 64];

/// The other case of every character of two or three bytes in UTF-8. A block is filled in when a text first needs it, and
/// is `None` if the other case of all its characters is the character itself.
struct CaseTable {
    map: fn(char) -> char,
    blocks: [OnceLock<Option<Box<CaseBlock>>>; 1024],
}

impl CaseTable {
    const fn new(map: fn(char) -> char) -> Self {
        CaseTable {
            map,
            blocks: [const { OnceLock::new() }; 1024],
        }
    }

    fn block(&self, block: usize) -> Option<&CaseBlock> {
        self.blocks[block].get_or_init(|| self.fill(block)).as_deref()
    }

    #[cold]
    fn fill(&self, block: usize) -> Option<Box<CaseBlock>> {
        // No surrogates: a text that has them isn't UTF-8, and doesn't get here.
        let chars: [char; 64] = std::array::from_fn(|i| char::from_u32((block << 6 | i) as u32).unwrap_or_default());
        if chars.iter().all(|&c| (self.map)(c) == c) {
            return None;
        }
        Some(Box::new(chars.map(|c| {
            let mut entry = [0; 4];
            let len = (self.map)(c).encode_utf8(&mut entry).len();
            assert!(len < 4, "the other case of {c:?} has four bytes");
            entry[3] = len as u8;
            entry
        })))
    }
}

/// Appends the text with each character mapped as `table` says, and the 26 ASCII letters from `FIRST` on in the other case.
fn append_with_table<const FIRST: u8>(bytes: &[u8], out: &mut Vec<u8>, table: &CaseTable) {
    const WORD: usize = 8;
    let mut pos = out.len();
    // Two bytes can become three, nothing grows by more. Whole words are written, so the last one needs some room.
    out.resize(pos + bytes.len() + bytes.len() / 2 + WORD, 0);
    let mut rest = bytes;
    while let Some(&first) = rest.first() {
        if first < 0x80 {
            if let Some(word) = rest.first_chunk::<WORD>() {
                let word = u64::from_le_bytes(*word);
                // Bytes after the first that isn't ASCII are written too, and then written over.
                out[pos..pos + WORD].copy_from_slice(&swap_ascii_case::<FIRST>(word).to_le_bytes());
                let ascii = ((word & HIGH_BITS).trailing_zeros() / 8) as usize;
                pos += ascii;
                rest = &rest[ascii..];
            } else {
                out[pos] = if first.wrapping_sub(FIRST) < 26 {
                    first ^ 0x20
                } else {
                    first
                };
                pos += 1;
                rest = &rest[1..];
            }
            continue;
        }
        // The character as in a `CaseBlock`, and the number of its block
        let (block, same) = match *rest {
            [a @ 0xc2..=0xdf, b @ 0x80..=0xbf, ..] => (usize::from(a & 0x1f), [a, b, 0, 2]),
            [a @ 0xe0..=0xef, b @ 0x80..=0xbf, c @ 0x80..=0xbf, ..] => {
                (usize::from(a & 0xf) << 6 | usize::from(b & 0x3f), [a, b, c, 3])
            }
            _ => (0, [0; 4]),
        };
        let len = usize::from(same[3]);
        // Three bytes for what fits in two, and surrogates, aren't UTF-8.
        if len == 0 || len == 3 && (block < 0x20 || (0x360..0x380).contains(&block)) {
            let four = rest.first_chunk::<4>().and_then(|four| std::str::from_utf8(four).ok());
            // A valid character of two or three bytes was handled above, so this is one of four.
            let Some(c) = four.and_then(|four| four.chars().next()) else {
                out.truncate(pos);
                return append_mapped(rest, out, table.map);
            };
            pos += (table.map)(c).encode_utf8(&mut out[pos..]).len();
            rest = &rest[4..];
            continue;
        }
        let entry = table
            .block(block)
            .map_or(same, |mapped| mapped[usize::from(same[len - 1] & 0x3f)]);
        out[pos..pos + 4].copy_from_slice(&entry);
        pos += usize::from(entry[3]);
        rest = &rest[len..];
    }
    out.truncate(pos);
}

const HIGH_BITS: u64 = 0x8080_8080_8080_8080;

/// The eight bytes with the 26 ASCII letters from `FIRST` on in the other case, all others as they are.
fn swap_ascii_case<const FIRST: u8>(word: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    let low = word & !HIGH_BITS;
    // The high bit of each byte says whether it is at least the first letter, and whether it is past the last one.
    let from_first = low + ONES * u64::from(0x80 - FIRST);
    let past_last = low + ONES * u64::from(0x80 - FIRST - 26);
    word ^ ((from_first & !past_last & !word & HIGH_BITS) >> 2)
}

/// Unicode's simple lower case of `c`.
fn lower_char(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Unicode's simple upper case of `c`. The standard library has the full one, of up to three characters; where that has
/// more than one, the simple one is the character itself but for these.
fn upper_char(c: char) -> char {
    let mut full = c.to_uppercase();
    if let (Some(only), None) = (full.next(), full.next()) {
        return only;
    }
    let simple = match c {
        'ß' => return 'ẞ',
        // Greek letters with an iota below
        '\u{1f80}'..='\u{1faf}' => c as u32 | 8,
        '\u{1fb3}' | '\u{1fc3}' | '\u{1ff3}' => c as u32 + 9,
        _ => return c,
    };
    char::from_u32(simple).unwrap_or(c)
}

/// `StringUtil::SimilarityRating`: Jaro-Winkler similarity (prefix weight 0.1, applied above
/// a Jaro score of 0.7).
pub fn similarity_rating(a: &str, b: &str) -> f64 {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let max_prefix = a.len().min(b.len()).min(4);
    let prefix = a.iter().zip(b).take(max_prefix).take_while(|(x, y)| x == y).count();
    let mut sim = jaro_similarity(a, b);
    if sim > 0.7 {
        sim += prefix as f64 * 0.1 * (1.0 - sim);
    }
    sim
}

/// `StringUtil::TopNStrings` (n = 5, threshold = 0.5): the best-scoring strings, best first,
/// ties broken case-insensitively. The best one is always included.
pub fn top_n_strings(scores: Vec<(String, f64)>) -> Vec<String> {
    top_n_strings_with(scores, 5, 0.5)
}

fn top_n_strings_with(mut scores: Vec<(String, f64)>, n: usize, threshold: f64) -> Vec<String> {
    if scores.is_empty() {
        return Vec::new();
    }
    scores.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            // `CILessThan`: bytes compared upper-cased
            .then_with(|| {
                a.0.bytes()
                    .map(|c| c.to_ascii_uppercase())
                    .cmp(b.0.bytes().map(|c| c.to_ascii_uppercase()))
            })
    });
    let mut result = vec![scores[0].0.clone()];
    for (name, score) in scores.into_iter().take(n).skip(1) {
        if score < threshold {
            break;
        }
        result.push(name);
    }
    result
}

/// `StringUtil::LevenshteinDistance` (case-insensitive), with a configurable substitution cost.
fn levenshtein_distance(a: &str, b: &str, not_equal_penalty: usize) -> usize {
    let (a, b) = (a.to_lowercase().into_bytes(), b.to_lowercase().into_bytes());
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut current = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let substitution = previous[j - 1] + if a[i - 1] == b[j - 1] { 0 } else { not_equal_penalty };
            current[j] = (previous[j] + 1).min(current[j - 1] + 1).min(substitution);
        }
        previous = current;
    }
    previous[b.len()]
}

/// `StringUtil::SimilarityScore`: the edit distance, ignoring case, where a substitution costs 3.
pub fn similarity_score(a: &str, b: &str) -> usize {
    levenshtein_distance(a, b, 3)
}

/// `StringUtil::TopNStrings` over distances: they are normalized to ratings in [0, 1], where
/// `threshold` and the largest distance bound the scale.
pub fn top_n_by_distance(scores: Vec<(String, usize)>, n: usize, threshold: usize) -> Vec<String> {
    let max_score = scores.iter().map(|(_, d)| *d).max().unwrap_or(0).max(threshold);
    let normalize = |d: usize| 1.0 - d as f64 / max_score as f64;
    let rated = scores.into_iter().map(|(s, d)| (s, normalize(d))).collect();
    top_n_strings_with(rated, n, normalize(threshold))
}

/// `StringUtil::TopNLevenshtein` (n = 5, threshold = 5): the strings closest to `target`, where
/// a string longer than the target is compared by its prefix of the target's length.
pub fn top_n_levenshtein(strings: &[String], target: &str) -> Vec<String> {
    const THRESHOLD: usize = 5;
    let scores: Vec<(String, usize)> = strings
        .iter()
        .map(|s| {
            let compared = if target.len() < s.len() {
                s.get(..target.len()).unwrap_or(s)
            } else {
                s
            };
            (s.clone(), levenshtein_distance(compared, target, 3))
        })
        .collect();
    // normalize the distances to [0, 1] ratings
    let max_score = scores.iter().map(|(_, d)| *d).max().unwrap_or(0).max(THRESHOLD);
    let normalize = |d: usize| 1.0 - d as f64 / max_score as f64;
    let rated = scores.into_iter().map(|(s, d)| (s, normalize(d))).collect();
    top_n_strings_with(rated, 5, normalize(THRESHOLD))
}

/// `StringUtil::CandidatesErrorMessage`: the closest strings by Levenshtein distance.
pub fn candidates_error_message(strings: &[String], target: &str, label: &str) -> String {
    candidates_message(&top_n_levenshtein(strings, target), label)
}

/// `StringUtil::CandidatesMessage`: `\n<label>: "a", "b"`, or nothing without candidates.
pub fn candidates_message(candidates: &[String], label: &str) -> String {
    if candidates.is_empty() {
        return String::new();
    }
    let quoted: Vec<String> = candidates.iter().map(|c| format!("\"{c}\"")).collect();
    format!("\n{label}: {}", quoted.join(", "))
}

/// `StringUtil::CharacterIsSpace`.
pub fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

/// `StringUtil::BytesToHumanReadableString` with 1024: the largest unit with a whole number, and
/// its first decimal, cut off rather than rounded.
pub fn bytes_to_human_readable(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut parts = [0u64; 6];
    parts[0] = bytes;
    for i in 1..6 {
        parts[i] = parts[i - 1] / 1024;
        parts[i - 1] %= 1024;
    }
    for i in (1..6).rev() {
        if parts[i] != 0 {
            return format!("{}.{} {}", parts[i], parts[i - 1] * 10 / 1024, UNITS[i]);
        }
    }
    if bytes == 1 {
        "1 byte".into()
    } else {
        format!("{bytes} bytes")
    }
}

/// `StringUtil::TryParseFormattedBytes`.
pub fn parse_formatted_bytes(text: &str) -> std::result::Result<u64, String> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let start = index;
    while index < bytes.len() && (bytes[index].is_ascii_digit() || b".eE-".contains(&bytes[index])) {
        index += 1;
    }
    if index == start {
        return Err("Memory must have a number (e.g. 1GB)".into());
    }
    let number = &text[start..index];
    let limit: f64 = number
        .parse()
        .map_err(|_| format!("Invalid memory limit: '{number}'"))?;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let unit_start = index;
    while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if limit < 0.0 {
        return Err("Memory cannot be negative".into());
    }
    let unit = text[unit_start..index].to_lowercase();
    let multiplier: u64 = match unit.as_str() {
        "byte" | "bytes" | "b" => 1,
        "kilobyte" | "kilobytes" | "kb" | "k" => 1000,
        "megabyte" | "megabytes" | "mb" | "m" => 1000 * 1000,
        "gigabyte" | "gigabytes" | "gb" | "g" => 1000 * 1000 * 1000,
        "terabyte" | "terabytes" | "tb" | "t" => 1000 * 1000 * 1000 * 1000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        _ => {
            return Err(format!(
                "Unknown unit for memory: '{unit}' (expected: KB, MB, GB, TB for 1000^i units or KiB, MiB, GiB, TiB \
                 for 1024^i units)"
            ));
        }
    };
    if number.bytes().all(|b| b.is_ascii_digit()) {
        let integer: u64 = number
            .parse()
            .map_err(|_| "Memory value out of range: value is too large".to_string())?;
        return integer
            .checked_mul(multiplier)
            .ok_or_else(|| "Memory value out of range: value is too large".to_string());
    }
    let result = limit * multiplier as f64;
    if result >= u64::MAX as f64 {
        return Err("Memory value out of range: value is too large".into());
    }
    Ok(result as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `append_upper` and `append_lower` give, and what mapping one character at a time gives.
    fn check_case(bytes: &[u8]) {
        for (append, map) in [
            (append_upper as fn(&[u8], &mut Vec<u8>), upper_char as fn(char) -> char),
            (append_lower, lower_char),
        ] {
            let (mut got, mut expected) = (b"before".to_vec(), b"before".to_vec());
            append(bytes, &mut got);
            append_mapped(bytes, &mut expected, map);
            assert_eq!(got, expected, "{bytes:x?}");
        }
    }

    #[test]
    fn case_of_every_character() {
        let all: Vec<char> = ('\0'..=char::MAX).collect();
        // Miri takes too long for all of them.
        for chars in all.chunks(64).step_by(if cfg!(miri) { 499 } else { 1 }) {
            // One after another, and with ASCII letters between them
            check_case(chars.iter().collect::<String>().as_bytes());
            check_case(
                chars
                    .iter()
                    .flat_map(|&c| [c, 'a', 'Z', '@', '[', '`', '{', 'z', 'A', 'b'])
                    .collect::<String>()
                    .as_bytes(),
            );
        }
    }

    #[test]
    fn case_of_mixed_texts() {
        for text in [
            "Größe 1234567 éÀ",
            "ßßßßßßßßßßßßßßßß",
            "aé",
            "ÀÉ日本語 ⱥⱥ İı ſ K Å ǆ ᾳ 😀𐐨𐐀 zZ",
            "Привет, Мир",
            "ệẾ",
        ] {
            for (start, _) in text.char_indices() {
                check_case(&text.as_bytes()[start..]);
                check_case(&text.as_bytes()[..start]);
            }
            check_case(text.repeat(9).as_bytes());
        }
    }

    #[test]
    fn case_of_bytes_that_are_not_utf8() {
        // Every first byte with second bytes around the limits of UTF-8, whole and cut off, and followed by more
        for a in 0x80..=0xffu8 {
            for b in [
                0, b'a', 0x7f, 0x80, 0x8f, 0x90, 0x9f, 0xa0, 0xbf, 0xc0, 0xc3, 0xe1, 0xf0, 0xff,
            ] {
                for tail in [&b""[..], b"\x80", b"\xbf\x80", b"\x80\x80\x80", b"aB", "éa".as_bytes()] {
                    check_case(&[&[a, b], tail].concat());
                    check_case(&[b"abcdefgH\xc3\xa9", &[a, b][..], tail].concat());
                }
            }
        }
    }

    #[test]
    fn case_goes_character_by_character() {
        assert_eq!(lower("ABC z1"), "abc z1");
        assert_eq!(lower("İ ΑΣ ẞ Ä \u{212a}"), "i ασ ß ä k");
        assert_eq!(upper("abc Z1"), "ABC Z1");
        assert_eq!(upper("straße ŉ ﬁ ǆ ä ı ς"), "STRAẞE ŉ ﬁ Ǆ Ä I Σ");
        assert_eq!(upper("ᾀ ᾯ ᾳ ῃ ῳ ᾲ ΐ"), "ᾈ ᾯ ᾼ ῌ ῼ ᾲ ΐ");
        // Miri would take hours for all of them
        let step = if cfg!(miri) { 4099 } else { 1 };
        for c in (1..=0x10ffff).step_by(step).filter_map(char::from_u32) {
            let text = c.to_string();
            assert_eq!(
                (lower(&text).chars().count(), upper(&text).chars().count()),
                (1, 1),
                "{c}"
            );
        }
    }

    #[test]
    fn jaro_winkler_matches_the_reference_values() {
        // classic examples
        assert!((similarity_rating("MARTHA", "MARHTA") - 0.9611).abs() < 1e-3);
        assert!((similarity_rating("DIXON", "DICKSONX") - 0.8133).abs() < 1e-3);
        assert_eq!(similarity_rating("abc", "abc"), 1.0);
        assert_eq!(similarity_rating("abc", "xyz"), 0.0);
    }

    #[test]
    fn levenshtein_suggestions() {
        let names: Vec<String> = ["threads", "temp_directory", "default_order"]
            .map(String::from)
            .to_vec();
        assert_eq!(top_n_levenshtein(&names, "thread")[0], "threads");
        assert_eq!(levenshtein_distance("abc", "abd", 3), 2);
    }

    #[test]
    fn top_n() {
        let scores = vec![("b".to_string(), 0.4), ("a".to_string(), 0.9), ("c".to_string(), 0.6)];
        assert_eq!(top_n_strings(scores), vec!["a", "c"]);
        assert_eq!(
            candidates_message(&["x".into(), "y".into()], "Candidate bindings"),
            "\nCandidate bindings: \"x\", \"y\""
        );
    }
}
