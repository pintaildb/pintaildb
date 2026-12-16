// Ported from cpp-baseline/extension/icu/collation/collation_normalizer.cpp @ rust-port-baseline

//! `Normalizer`: UTF-8 into code points, and the canonical decomposition a collation compares by.

use super::data::normalization;
use pintaildb_common::{Error, ErrorKind, Result};

/// No character below these limits has a combining class or a canonical decomposition.
const FIRST_COMBINING_MARK: u32 = 0x300;
const FIRST_DECOMPOSING_CHARACTER: u32 = 0xC0;

// Hangul syllables are decomposed algorithmically
const HANGUL_S_BASE: u32 = 0xAC00;
const HANGUL_L_BASE: u32 = 0x1100;
const HANGUL_V_BASE: u32 = 0x1161;
const HANGUL_T_BASE: u32 = 0x11A7;
const HANGUL_V_COUNT: u32 = 21;
const HANGUL_T_COUNT: u32 = 28;
const HANGUL_N_COUNT: u32 = HANGUL_V_COUNT * HANGUL_T_COUNT;
const HANGUL_S_COUNT: u32 = 19 * HANGUL_N_COUNT;

/// `TEXT_HAS_HANGUL`: a Hangul syllable, which is always decomposed.
pub(super) const TEXT_HAS_HANGUL: u32 = 1;
/// `TEXT_HAS_MARKS`: a character that can carry a combining class.
pub(super) const TEXT_HAS_MARKS: u32 = 2;

fn is_hangul_syllable(codepoint: u32) -> bool {
    (HANGUL_S_BASE..HANGUL_S_BASE + HANGUL_S_COUNT).contains(&codepoint)
}

fn invalid() -> Error {
    Error::new(ErrorKind::DataCorruption, "Invalid UTF-8 in collation input")
}

/// `Normalizer::Decode`: the code points of `data` into `result`, and what they contain.
pub(super) fn decode(data: &[u8], result: &mut Vec<u32>) -> Result<u32> {
    result.clear();
    let mut flags = 0;
    let mut pos = 0;
    while pos < data.len() {
        let lead = data[pos];
        let (mut codepoint, length) = if lead < 0x80 {
            (u32::from(lead), 1)
        } else if lead & 0xE0 == 0xC0 {
            (u32::from(lead & 0x1F), 2)
        } else if lead & 0xF0 == 0xE0 {
            (u32::from(lead & 0x0F), 3)
        } else if lead & 0xF8 == 0xF0 {
            (u32::from(lead & 0x07), 4)
        } else {
            return Err(invalid());
        };
        if pos + length > data.len() {
            return Err(invalid());
        }
        for &trail in &data[pos + 1..pos + length] {
            if trail & 0xC0 != 0x80 {
                return Err(invalid());
            }
            codepoint = (codepoint << 6) | u32::from(trail & 0x3F);
        }
        if codepoint > 0x10FFFF {
            return Err(invalid());
        }
        if codepoint >= 0x80 {
            // ASCII characters never carry a combining class and never decompose
            flags |= TEXT_HAS_MARKS;
            if is_hangul_syllable(codepoint) {
                flags |= TEXT_HAS_HANGUL;
            }
        }
        result.push(codepoint);
        pos += length;
    }
    Ok(flags)
}

/// `FindRange`: the index of the range of a range table that holds `codepoint`.
fn find_range(codepoint: u32, starts: &[u32], ends: &[u32]) -> Option<usize> {
    let (mut lower, mut upper) = (0, starts.len());
    while lower < upper {
        let middle = (lower + upper) / 2;
        if codepoint < starts[middle] {
            upper = middle;
        } else if codepoint > ends[middle] {
            lower = middle + 1;
        } else {
            return Some(middle);
        }
    }
    None
}

/// `Normalizer::CombiningClass`.
pub(super) fn combining_class(codepoint: u32) -> u8 {
    if codepoint < FIRST_COMBINING_MARK {
        return 0;
    }
    let data = normalization();
    find_range(codepoint, &data.combining_class_start, &data.combining_class_end)
        .map_or(0, |at| data.combining_class_value[at])
}

/// `GetFCD`: the combining classes of the first and last character of the canonical decomposition.
fn fcd(codepoint: u32) -> u16 {
    if codepoint < FIRST_DECOMPOSING_CHARACTER || is_hangul_syllable(codepoint) {
        return 0;
    }
    let data = normalization();
    find_range(codepoint, &data.fcd_start, &data.fcd_end).map_or(0, |at| data.fcd_value[at])
}

/// `GetDecomposition`: the canonical decomposition of a code point, if it has one.
fn decomposition(codepoint: u32) -> Option<&'static [u32]> {
    let data = normalization();
    let at = data.decomposition_codepoint.binary_search(&codepoint).ok()?;
    let offset = data.decomposition_offset[at] as usize;
    Some(&data.decomposition_chars[offset..offset + usize::from(data.decomposition_length[at])])
}

/// `Normalizer::IsFCD`: whether the combining marks in the text are in canonical order.
pub(super) fn is_fcd(text: &[u32]) -> bool {
    let mut previous_trailing = 0u8;
    for &codepoint in text {
        let fcd = fcd(codepoint);
        let leading = (fcd >> 8) as u8;
        if leading != 0 && previous_trailing > leading {
            return false;
        }
        previous_trailing = (fcd & 0xFF) as u8;
    }
    true
}

/// The jamo of a Hangul syllable.
fn push_jamo(codepoint: u32, result: &mut Vec<u32>) {
    let index = codepoint - HANGUL_S_BASE;
    result.push(HANGUL_L_BASE + index / HANGUL_N_COUNT);
    result.push(HANGUL_V_BASE + (index % HANGUL_N_COUNT) / HANGUL_T_COUNT);
    let trailing = index % HANGUL_T_COUNT;
    if trailing != 0 {
        result.push(HANGUL_T_BASE + trailing);
    }
}

/// `Normalizer::DecomposeHangul`: Hangul syllables into jamo, which are always collated separately.
pub(super) fn decompose_hangul(text: &mut Vec<u32>) {
    if !text.iter().any(|&c| is_hangul_syllable(c)) {
        return;
    }
    let mut decomposed = Vec::with_capacity(text.len() + 2);
    for &codepoint in text.iter() {
        if is_hangul_syllable(codepoint) {
            push_jamo(codepoint, &mut decomposed);
        } else {
            decomposed.push(codepoint);
        }
    }
    *text = decomposed;
}

/// `Normalizer::Decompose`: the text in its canonical decomposition (NFD).
pub(super) fn decompose(text: &mut Vec<u32>) {
    let mut decomposed = Vec::with_capacity(text.len() * 2);
    for &codepoint in text.iter() {
        if is_hangul_syllable(codepoint) {
            push_jamo(codepoint, &mut decomposed);
            continue;
        }
        match decomposition(codepoint) {
            Some(chars) => decomposed.extend_from_slice(chars),
            None => decomposed.push(codepoint),
        }
    }
    // put the combining marks in canonical order
    for i in 1..decomposed.len() {
        let current = combining_class(decomposed[i]);
        if current == 0 {
            continue;
        }
        for j in (1..=i).rev() {
            let previous = combining_class(decomposed[j - 1]);
            if previous == 0 || previous <= current {
                break;
            }
            decomposed.swap(j - 1, j);
        }
    }
    *text = decomposed;
}
