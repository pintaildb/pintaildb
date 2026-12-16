// Ported from pintaildb-inet src/inet_escape_functions.cpp (`INetFunctions::Escape`, `INetFunctions::Unescape`,
// `Matcher`) and src/include/html_charref.hpp (`ReturnInvalidCharrefs`, `ReturnInvalidCodepoints`) @ fe7f60b
//
//! `html_escape` and `html_unescape`, which the inet extension registers too.

use crate::charref::NAMED;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::sync::OnceLock;

/// `EscapeInputStr`: `&`, `<` and `>` as references, and with `quote` `"` and `'` too.
fn escape(input: &[u8], quote: bool, out: &mut Vec<u8>) {
    for &ch in input {
        match ch {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'"' if quote => out.extend_from_slice(b"&quot;"),
            b'\'' if quote => out.extend_from_slice(b"&#x27;"),
            _ => out.push(ch),
        }
    }
}

/// `INetFunctions::Escape`: `html_escape(VARCHAR)` and `html_escape(VARCHAR, BOOLEAN)`.
pub(crate) fn html_escape(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = arguments.len();
    let strings = arguments.column(0).to_unified(count);
    let quotes = (arguments.column_count() > 1).then(|| arguments.column(1).to_unified(count));
    result.prepare_flat(count.max(1));
    result.write_strs(count, |row, out| {
        if !strings.is_valid(row) {
            return false;
        }
        let quote = match &quotes {
            None => true,
            Some(quotes) if quotes.is_valid(row) => quotes.data::<bool>()[quotes.sel.get(row)],
            Some(_) => return false,
        };
        escape(strings.str_at(row), quote, out);
        true
    });
    Ok(())
}

/// `MatchType`: what an `&` starts. The value is how far the match's start is past its `&`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchType {
    Unknown = 0,
    /// `&name`
    CharRef = 1,
    /// `&#digits`
    Decimal = 2,
    /// `&#xdigits`
    Hex = 3,
}

/// `UnescapeBindData`: the named references, the code points that are dropped, and the C1 controls that are read
/// as Windows-1252.
struct Tables {
    named: HashMap<&'static [u8], (u32, u32)>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| Tables {
        named: NAMED
            .iter()
            .map(|(name, first, second)| (name.as_bytes(), (*first, *second)))
            .collect(),
    })
}

/// `ReturnInvalidCharrefs`: the C1 control code points of a numeric reference, as Windows-1252 reads them.
fn invalid_charref(code: u32) -> Option<&'static str> {
    Some(match code {
        0x80 => "\u{20ac}",
        0x82 => "\u{201a}",
        0x83 => "\u{0192}",
        0x84 => "\u{201e}",
        0x85 => "\u{2026}",
        0x86 => "\u{2020}",
        0x87 => "\u{2021}",
        0x88 => "\u{02c6}",
        0x89 => "\u{2030}",
        0x8a => "\u{0160}",
        0x8b => "\u{2039}",
        0x8c => "\u{0152}",
        0x8e => "\u{017d}",
        0x91 => "\u{2018}",
        0x92 => "\u{2019}",
        0x93 => "\u{201c}",
        0x94 => "\u{201d}",
        0x95 => "\u{2022}",
        0x96 => "\u{2013}",
        0x97 => "\u{2014}",
        0x98 => "\u{02dc}",
        0x99 => "\u{2122}",
        0x9a => "\u{0161}",
        0x9b => "\u{203a}",
        0x9c => "\u{0153}",
        0x9e => "\u{017e}",
        0x9f => "\u{0178}",
        _ => return None,
    })
}

/// `ReturnInvalidCodepoints`: the code points a numeric reference drops: controls, noncharacters and 0x0b.
fn is_invalid_codepoint(code: u32) -> bool {
    matches!(code, 0x1..=0x8 | 0xb | 0xe..=0x1f | 0x7f | 0xfdd0..=0xfdef)
        || (code & 0xfffe == 0xfffe && code <= 0x10ffff)
}

/// `Blob::HEX_MAP`: the value of a hex digit.
fn hex_value(byte: u8) -> Option<u32> {
    char::from(byte).to_digit(16)
}

/// `Matcher`: decodes one string into `out`.
struct Matcher<'a> {
    input: &'a [u8],
    out: &'a mut Vec<u8>,
    tables: &'static Tables,
}

impl Matcher<'_> {
    /// `Append`: the input from `start` to `end`, inclusive.
    fn append(&mut self, start: usize, end: usize) {
        if end + 1 > start {
            self.out.extend_from_slice(&self.input[start..=end]);
        }
    }

    /// `Matcher::Decode`.
    fn decode(&mut self) -> Result<()> {
        let size = self.input.len();
        // the number a numeric reference spells
        let mut num: u32 = 0;
        // where the match's name or digits start
        let mut start = 0;
        let mut kind = MatchType::Unknown;
        let mut i = 0;
        while i < size {
            let ch = self.input[i];
            if kind != MatchType::Unknown {
                if ch == b'&' {
                    // a new match begins
                    self.decode_match(kind, start, i - 1, num)?;
                    num = 0;
                    kind = self.match_type(&mut i, &mut start);
                } else if ch == b';' {
                    self.decode_match(kind, start, i, num)?;
                    kind = MatchType::Unknown;
                } else {
                    let valid = match kind {
                        MatchType::Decimal => check_digit(ch, 10, &mut num),
                        MatchType::Hex => check_digit(ch, 16, &mut num),
                        _ => true,
                    };
                    if !valid {
                        if start == i {
                            self.decode_match(MatchType::Unknown, start - kind as usize, i, 0)?;
                        } else {
                            self.decode_match(kind, start, i - 1, num)?;
                            self.out.push(ch);
                        }
                        kind = MatchType::Unknown;
                    }
                }
            } else {
                num = 0;
                kind = self.match_type(&mut i, &mut start);
                if kind == MatchType::Unknown {
                    self.out.push(self.input[i]);
                }
            }
            i += 1;
        }
        if kind != MatchType::Unknown {
            self.decode_match(kind, start, size - 1, num)?;
        }
        Ok(())
    }

    /// `Matcher::GetMatchType`: what starts at `i`, moving `i` to the last character of the match's opening and
    /// `start` past it.
    fn match_type(&self, i: &mut usize, start: &mut usize) -> MatchType {
        let input = self.input;
        let remaining = input.len() - *i;
        if remaining <= 2 || input[*i] != b'&' {
            return MatchType::Unknown;
        }
        let kind = if input[*i + 1] == b'#' {
            if matches!(input[*i + 2], b'x' | b'X') {
                if remaining == 3 || matches!(input[*i + 3], b'&' | b';') {
                    return MatchType::Unknown;
                }
                *i += 2;
                MatchType::Hex
            } else {
                *i += 1;
                MatchType::Decimal
            }
        } else {
            MatchType::CharRef
        };
        *start = *i + 1;
        kind
    }

    /// `Matcher::DecodeMatch`.
    fn decode_match(&mut self, kind: MatchType, start: usize, end: usize, num: u32) -> Result<()> {
        match kind {
            MatchType::Unknown => self.append(start, end),
            MatchType::CharRef => self.charref(start, end),
            MatchType::Decimal | MatchType::Hex => self.unicode(num)?,
        }
        Ok(())
    }

    /// `AppendUnicodeMatch`: the character of a numeric reference.
    fn unicode(&mut self, num: u32) -> Result<()> {
        // a carriage return comes out as the two characters `\r`, as in the extension
        if num == 0x0d {
            self.out.extend_from_slice(b"\\r");
            return Ok(());
        }
        if num == 0 || (0xd800..=0xdfff).contains(&num) || num > 0x10ffff {
            self.out.extend_from_slice("\u{fffd}".as_bytes());
            return Ok(());
        }
        if (0x80..=0x9f).contains(&num) {
            let text = match (invalid_charref(num), num) {
                (Some(text), _) => text,
                // the C1 controls that cannot be printed, written out
                (None, 0x81) => "\\x81",
                (None, 0x8d) => "\\x8d",
                (None, 0x8f) => "\\x8f",
                (None, 0x90) => "\\x90",
                (None, 0x9d) => "\\x9d",
                (None, _) => {
                    return Err(Error::new(
                        ErrorKind::Internal,
                        format!("Tried to decode contol point {num}, but it was not handled"),
                    ));
                }
            };
            self.out.extend_from_slice(text.as_bytes());
            return Ok(());
        }
        if is_invalid_codepoint(num) {
            return Ok(());
        }
        let ch = char::from_u32(num)
            .ok_or_else(|| Error::new(ErrorKind::Internal, format!("Cannot convert codepoint {num}")))?;
        let mut buffer = [0u8; 4];
        self.out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
        Ok(())
    }

    /// `AppendCharRefMatch`: the longest named reference the match starts with, then the rest of the match; or
    /// the whole match, `&` and all, when it starts with none.
    fn charref(&mut self, start: usize, end: usize) {
        let size = (end + 1).saturating_sub(start);
        // the longest named reference has 32 characters
        if size < 33 {
            for length in (1..=size).rev() {
                if let Some(&(first, second)) = self.tables.named.get(&self.input[start..start + length]) {
                    let mut buffer = [0u8; 4];
                    for code in [first, second].into_iter().filter(|&code| code != 0) {
                        let ch = char::from_u32(code).expect("named references are characters");
                        self.out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                    }
                    self.append(start + length, end);
                    return;
                }
            }
        }
        self.append(start - 1, end);
    }
}

/// `CheckDecDigit` / `CheckHexDigit`: whether `ch` is a digit of `radix`, adding it to `num` while that stays below
/// `u32::MAX` (the check wraps as the extension's does).
fn check_digit(ch: u8, radix: u32, num: &mut u32) -> bool {
    let Some(digit) = hex_value(ch).filter(|&digit| digit < radix) else {
        return false;
    };
    if num.wrapping_mul(radix) < (u32::MAX - digit) / radix {
        *num = *num * radix + digit;
    }
    true
}

/// `INetFunctions::Unescape`: `html_unescape(VARCHAR)`, the named and numeric character references of a string
/// replaced by their characters, as Python's `html.unescape` does.
pub(crate) fn html_unescape(arguments: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = arguments.len();
    let strings = arguments.column(0).to_unified(count);
    let tables = tables();
    result.prepare_flat(count.max(1));
    let mut error = None;
    result.write_strs(count, |row, out| {
        if error.is_some() || !strings.is_valid(row) {
            return false;
        }
        let mut matcher = Matcher {
            input: strings.str_at(row),
            out,
            tables,
        };
        if let Err(e) = matcher.decode() {
            error = Some(e);
            return false;
        }
        true
    });
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unescape(text: &str) -> String {
        let mut out = Vec::new();
        Matcher {
            input: text.as_bytes(),
            out: &mut out,
            tables: tables(),
        }
        .decode()
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn references() {
        assert_eq!(unescape("&amp;&lt;&gt;&quot;"), "&<>\"");
        assert_eq!(unescape("&#65;&#x42;&#X43"), "ABC");
        assert_eq!(unescape("&notit;"), "\u{ac}it;");
        assert_eq!(unescape("&#x80;"), "\u{20ac}");
        assert_eq!(unescape("&#0;"), "\u{fffd}");
        assert_eq!(unescape("a & b"), "a & b");
        let mut out = Vec::new();
        escape(b"<a href='x'>&", true, &mut out);
        assert_eq!(out, b"&lt;a href=&#x27;x&#x27;&gt;&amp;");
    }
}
