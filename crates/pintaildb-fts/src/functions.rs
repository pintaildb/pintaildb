//! The scalar functions of the extension (`fts_extension.cpp`): `stem` and `fts_tokenize_opensearch_standard`.

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};

use crate::snowball;
use crate::unicode_data as data;

/// `StemFunction`: `stem(word, stemmer)`, the word stemmed by the Snowball stemmer of that name, or as it is with
/// 'none'. A stemmer libstemmer does not know is an error.
pub(crate) fn stem(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = arguments.len();
    let words = arguments.column(0).to_unified(count);
    let stemmers = arguments.column(1).to_unified(count);
    let mut error = None;
    result.prepare_flat(count.max(1));
    result.write_strs(count, |row, out| {
        if error.is_some() || !words.is_valid(row) || !stemmers.is_valid(row) {
            return false;
        }
        let word = words.str_at(row);
        let name = String::from_utf8_lossy(stemmers.str_at(row));
        if name == "none" {
            out.extend_from_slice(word);
            return true;
        }
        match snowball::stem(&name, word) {
            Some(stemmed) => {
                out.extend_from_slice(&stemmed);
                true
            }
            None => {
                error = Some(Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "Unrecognized stemmer '{name}'. Supported stemmers are: ['{}'], or use 'none' for no stemming",
                        snowball::ALGORITHM_NAMES.join("', '")
                    ),
                ));
                false
            }
        }
    });
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// `FTSUnicodeProperties`: what the tokenizer asks of a code point.
#[derive(Clone, Copy)]
struct Properties(u8);

impl Properties {
    /// `FTSUnicodeClassifier::Classify`
    fn of(codepoint: i32) -> Self {
        if codepoint < 0 {
            return Self(0);
        }
        if let Some(&ascii) = data::ASCII_PROPERTIES.get(codepoint as usize) {
            return Self(ascii);
        }
        let found = data::RANGES.binary_search_by(|&(first, last, _)| {
            if codepoint < first {
                std::cmp::Ordering::Greater
            } else if codepoint > last {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        });
        Self(found.map_or(0, |at| data::RANGES[at].2))
    }

    fn script(self) -> u8 {
        self.0 & data::SCRIPT_MASK
    }

    fn has(self, flag: u8) -> bool {
        self.0 & flag != 0
    }

    /// `IsOpenSearchStandardSingleTokenScript`: Han and Hiragana characters are tokens of their own.
    fn single_token_script(self) -> bool {
        self.script() == data::SCRIPT_HAN || self.script() == data::SCRIPT_HIRAGANA
    }

    /// `IsOpenSearchStandardTokenChar`
    fn token_char(self, codepoint: i32) -> bool {
        if self.has(data::WHITESPACE) || self.has(data::PUNCTUATION) {
            return false;
        }
        self.has(data::ALPHABETIC)
            || self.has(data::DECIMAL_NUMBER)
            || self.script() == data::SCRIPT_KATAKANA
            // `IsJapaneseProlongedSoundMark`
            || codepoint == 0x30FC
            || codepoint == 0xFF70
    }

    /// `IsOpenSearchStandardContinuationChar`
    fn continuation_char(self, codepoint: i32) -> bool {
        !self.single_token_script()
            && !self.has(data::EMOJI)
            && (self.token_char(codepoint) || self.has(data::COMBINING_MARK))
    }
}

/// `IsOpenSearchStandardIntraTokenPunctuation`
fn intra_token_punctuation(codepoint: i32) -> bool {
    codepoint == '\'' as i32 || codepoint == 0x2019 || codepoint == '.' as i32 || codepoint == '_' as i32
}

/// `TokenizeOpenSearchStandard`: the byte ranges of the tokens of `input` (the cases of OpenSearch's standard
/// tokenizer the extension keeps local; see the comment there).
fn tokenize_opensearch_standard(input: &str, mut token: impl FnMut(&[u8])) {
    let bytes = input.as_bytes();
    let decode = |pos: usize| -> Option<(i32, usize, Properties)> {
        let ch = input.get(pos..)?.chars().next()?;
        let codepoint = ch as i32;
        Some((codepoint, ch.len_utf8(), Properties::of(codepoint)))
    };
    let mut token_start = 0;
    let mut token_size = 0;
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((codepoint, char_size, properties)) = decode(pos) else {
            if token_size > 0 {
                token(&bytes[token_start..token_start + token_size]);
                token_size = 0;
            }
            pos += 1;
            continue;
        };
        let mut flush = |token_size: &mut usize| {
            if *token_size > 0 {
                token(&bytes[token_start..token_start + *token_size]);
                *token_size = 0;
            }
        };
        if properties.has(data::COMBINING_MARK) && token_size > 0 {
            token_size += char_size;
        } else if properties.single_token_script() || properties.has(data::EMOJI) {
            flush(&mut token_size);
            token(&bytes[pos..pos + char_size]);
        } else if intra_token_punctuation(codepoint) && token_size > 0 {
            match decode(pos + char_size) {
                Some((next, _, next_properties)) if next_properties.continuation_char(next) => {
                    token_size += char_size;
                }
                _ => flush(&mut token_size),
            }
        } else if properties.token_char(codepoint) {
            if token_size == 0 {
                token_start = pos;
            }
            token_size += char_size;
        } else {
            flush(&mut token_size);
        }
        pos += char_size;
    }
    if token_size > 0 {
        token(&bytes[token_start..token_start + token_size]);
    }
}

/// `OpenSearchStandardTokenizeFunction`: `fts_tokenize_opensearch_standard(text)`, the list of its tokens.
pub(crate) fn opensearch_standard_tokenize(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = arguments.len();
    let input = arguments.column(0).to_unified(count);
    let mut bytes = Vec::new();
    let mut ends = Vec::new();
    let mut entries = Vec::with_capacity(count);
    let mut nulls = Vec::new();
    for row in 0..count {
        let start = ends.len();
        if input.is_valid(row) {
            let text = String::from_utf8_lossy(input.str_at(row));
            tokenize_opensearch_standard(&text, |token| {
                bytes.extend_from_slice(token);
                ends.push(bytes.len());
            });
        } else {
            nulls.push(row);
        }
        entries.push(ListEntry::new(start as u64, (ends.len() - start) as u64));
    }
    let total = ends.len();
    let mut child = Vector::new(LogicalType::VARCHAR, total.max(1));
    child.set_strs_owned(bytes, &ends);
    *result = Vector::new(LogicalType::list(LogicalType::VARCHAR), count.max(1));
    result.data_mut::<ListEntry>()[..count].copy_from_slice(&entries);
    result.set_list_size(total);
    *result.list_child_mut() = child;
    for row in nulls {
        result.set_null(row, true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: &str) -> Vec<String> {
        let mut out = Vec::new();
        tokenize_opensearch_standard(input, |t| out.push(String::from_utf8(t.to_vec()).unwrap()));
        out
    }

    #[test]
    fn opensearch_standard() {
        assert_eq!(tokens("Hello, world! it's 3.14"), ["Hello", "world", "it's", "3.14"]);
        assert_eq!(tokens("東京タワー"), ["東", "京", "タワー"]);
        assert_eq!(tokens("cafe\u{301} au lait"), ["cafe\u{301}", "au", "lait"]);
    }

    #[test]
    fn stems() {
        let stem = |name: &str, word: &str| String::from_utf8(snowball::stem(name, word.as_bytes()).unwrap()).unwrap();
        assert_eq!(stem("porter", "connection"), "connect");
        assert_eq!(stem("english", "generously"), "generous");
        assert_eq!(stem("german", "aufeinanderfolgenden"), "aufeinanderfolg");
        assert!(snowball::stem("klingon", b"word").is_none());
    }
}
