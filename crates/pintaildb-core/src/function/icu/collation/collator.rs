// Ported from cpp-baseline/extension/icu/collation/collation_collator.cpp and include/collation_collator.hpp
// @ rust-port-baseline

//! `Collator`: the sort key of a string under a collation, whose bytes compare the way the collation orders the
//! strings. A collation element holds a 32-bit primary weight and 16-bit secondary and tertiary weights, every
//! weight a left-aligned sequence of bytes.

use super::data::{
    CONTEXT_PREFIX, Entry, HAN_BLOCK_SHIFT, INDEX_MASK, Root, TAG_CONTEXTS, TAG_EXPANSION, TAG_SHIFT, TAG_SINGLE,
    TRIE_MASK, TRIE_SHIFT, Table, Tailoring, root, tailoring,
};
use super::index::{INFOS, VARIABLE_TOP_PRIMARY};
use super::normalizer;
use pintaildb_common::Result;

const LEVEL_SEPARATOR_BYTE: u32 = 0x01;
const MERGE_SEPARATOR_BYTE: u32 = 0x02;
const MERGE_SEPARATOR_PRIMARY: u32 = 0x0200_0000;
const PRIMARY_COMPRESSION_LOW_BYTE: u8 = 0x03;
const PRIMARY_COMPRESSION_HIGH_BYTE: u8 = 0xFF;

const COMMON_WEIGHT: u32 = 0x0500;
/// the primary weight of the sentinel element that terminates the levels
const NO_CE_PRIMARY: u32 = 1;
const NO_CE_WEIGHT: u32 = 0x0100;
const NO_CE: u64 = ((NO_CE_PRIMARY as u64) << 32) | ((NO_CE_WEIGHT as u64) << 16) | NO_CE_WEIGHT as u64;

const CASE_MASK: u32 = 0xC000;
const ONLY_TERTIARY_MASK: u32 = 0x3F3F;
const CASE_AND_TERTIARY_MASK: u32 = CASE_MASK | ONLY_TERTIARY_MASK;

// runs of common weights are compressed into a single byte per level
const SEC_COMMON_LOW: u32 = 0x05;
const SEC_COMMON_MIDDLE: u32 = SEC_COMMON_LOW + 0x20;
const SEC_COMMON_HIGH: u32 = SEC_COMMON_LOW + 0x40;
const SEC_COMMON_MAX_COUNT: i32 = 0x21;

const CASE_LOWER_FIRST_COMMON_LOW: u32 = 1;
const CASE_LOWER_FIRST_COMMON_MIDDLE: u32 = 7;
const CASE_LOWER_FIRST_COMMON_HIGH: u32 = 13;
const CASE_LOWER_FIRST_COMMON_MAX_COUNT: i32 = 7;

const CASE_UPPER_FIRST_COMMON_LOW: u32 = 3;
const CASE_UPPER_FIRST_COMMON_MAX_COUNT: i32 = 13;

const TER_ONLY_COMMON_LOW: u32 = 0x05;
const TER_ONLY_COMMON_MIDDLE: u32 = TER_ONLY_COMMON_LOW + 0x60;
const TER_ONLY_COMMON_HIGH: u32 = TER_ONLY_COMMON_LOW + 0xC0;
const TER_ONLY_COMMON_MAX_COUNT: i32 = 0x61;

const TER_LOWER_FIRST_COMMON_LOW: u32 = 0x05;
const TER_LOWER_FIRST_COMMON_MIDDLE: u32 = TER_LOWER_FIRST_COMMON_LOW + 0x20;
const TER_LOWER_FIRST_COMMON_HIGH: u32 = TER_LOWER_FIRST_COMMON_LOW + 0x40;
const TER_LOWER_FIRST_COMMON_MAX_COUNT: i32 = 0x21;

const TER_UPPER_FIRST_COMMON_LOW: u32 = 0x05 + 0x80;
const TER_UPPER_FIRST_COMMON_MIDDLE: u32 = TER_UPPER_FIRST_COMMON_LOW + 0x20;
const TER_UPPER_FIRST_COMMON_HIGH: u32 = TER_UPPER_FIRST_COMMON_LOW + 0x40;
const TER_UPPER_FIRST_COMMON_MAX_COUNT: i32 = 0x21;

const QUAT_COMMON_LOW: u32 = 0x1C;
const QUAT_COMMON_MIDDLE: u32 = QUAT_COMMON_LOW + 0x70;
const QUAT_COMMON_HIGH: u32 = QUAT_COMMON_LOW + 0xE0;
const QUAT_COMMON_MAX_COUNT: i32 = 0x71;
const QUAT_SHIFTED_LIMIT_BYTE: u32 = QUAT_COMMON_LOW - 1;

/// Han characters are ordered by radical/stroke, their primary weights are assigned sequentially from the Han
/// primary range.
const HAN_FIRST_LEAD_BYTE: u32 = 0xFA;
const HAN_THIRD_BYTE_COUNT: u32 = 127;
const HAN_PER_LEAD_BYTE: u32 = HAN_THIRD_BYTE_COUNT * 254;
/// Code points without a mapping get a primary weight computed from the code point.
const UNASSIGNED_IMPLICIT_LEAD_BYTE: u32 = 0xFE;

/// The characters below this limit are collated without decomposing anything; they cannot carry a combining class.
const FAST_LIMIT: u32 = 0x300;

/// `CollationStrength`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strength {
    Primary,
    Secondary,
    Tertiary,
    Quaternary,
    Identical,
}

/// `CaseFirst`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseFirst {
    Default,
    LowerFirst,
    UpperFirst,
}

/// `CollationSettings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub strength: Strength,
    /// a separate case level after the secondary level
    pub case_level: bool,
    pub case_first: CaseFirst,
    /// variable (punctuation, symbol, ...) weights are shifted to the quaternary level
    pub alternate_shifted: bool,
    /// secondary weights compare backwards, as in Canadian French
    pub backward_secondary: bool,
    /// text that is not in canonical order is normalized before it is collated
    pub normalization: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            strength: Strength::Tertiary,
            case_level: false,
            case_first: CaseFirst::Default,
            alternate_shifted: false,
            backward_secondary: false,
            normalization: false,
        }
    }
}

/// `TailoredBlocks`: which code point blocks a locale tailors, and where in its sorted code points each block is.
struct TailoredBlocks {
    bitmap: Vec<u64>,
    bounds: Vec<u32>,
}

impl TailoredBlocks {
    const BITMAP_SHIFT: u32 = 6;
    const BITMAP_COUNT: u32 = 0x110000 >> Self::BITMAP_SHIFT;
    const BOUND_SHIFT: u32 = 8;
    const BOUND_COUNT: u32 = 0x110000 >> Self::BOUND_SHIFT;

    fn empty() -> TailoredBlocks {
        TailoredBlocks {
            bitmap: vec![0; (Self::BITMAP_COUNT / 64) as usize],
            bounds: Vec::new(),
        }
    }

    /// `Build`.
    fn build(codepoints: &[u32]) -> TailoredBlocks {
        let mut result = TailoredBlocks::empty();
        result.bounds = Vec::with_capacity(Self::BOUND_COUNT as usize + 1);
        let mut position = 0;
        for block in 0..=Self::BOUND_COUNT {
            while position < codepoints.len() && codepoints[position] < (block << Self::BOUND_SHIFT) {
                position += 1;
            }
            result.bounds.push(position as u32);
        }
        for &codepoint in codepoints {
            let block = codepoint >> Self::BITMAP_SHIFT;
            result.bitmap[(block / 64) as usize] |= 1 << (block % 64);
        }
        result
    }

    fn contains(&self, codepoint: u32) -> bool {
        if codepoint >= 0x110000 {
            return false;
        }
        let block = codepoint >> Self::BITMAP_SHIFT;
        self.bitmap[(block / 64) as usize] & (1 << (block % 64)) != 0
    }

    /// `GetRange`: the part of the tailoring that can hold the code point.
    fn range(&self, codepoint: u32) -> (usize, usize) {
        if codepoint >= 0x110000 {
            return (0, 0);
        }
        let block = (codepoint >> Self::BOUND_SHIFT) as usize;
        (self.bounds[block] as usize, self.bounds[block + 1] as usize)
    }
}

/// `CollationBuffer`: what making a sort key works in, kept across strings so that it does not allocate.
#[derive(Default)]
pub struct CollationBuffer {
    /// the code points of the string
    text: Vec<u32>,
    /// the collation elements of the string
    elements: Vec<u64>,
    /// the sort key, terminated by a null byte
    pub key: Vec<u8>,
    /// the levels of the sort key that are written after the primary level
    levels: [Vec<u8>; 4],
}

fn make_element(primary: u32, secondary: u32, tertiary: u32) -> u64 {
    (u64::from(primary) << 32) | (u64::from(secondary) << 16) | u64::from(tertiary)
}

/// `GetHanIndex`: the position of a Han character in radical/stroke order.
fn han_index(root: &Root, codepoint: u32) -> Option<u32> {
    if codepoint >= 0x110000 {
        return None;
    }
    let block = (codepoint >> HAN_BLOCK_SHIFT) as usize;
    let (mut lower, mut upper) = (
        root.han_block_lower[block] as usize,
        root.han_block_upper[block] as usize,
    );
    while lower < upper {
        let middle = (lower + upper) / 2;
        let start = root.han_range_start[middle];
        if codepoint < start {
            upper = middle;
        } else if codepoint >= start + u32::from(root.han_range_length[middle]) {
            lower = middle + 1;
        } else {
            return Some(root.han_range_index[middle] + (codepoint - start));
        }
    }
    None
}

/// `ImplicitElement`: the collation element of a code point that has no mapping in the table.
fn implicit_element(root: &Root, codepoint: u32) -> u64 {
    let primary = match han_index(root, codepoint) {
        Some(index) => {
            let lead = HAN_FIRST_LEAD_BYTE + index / HAN_PER_LEAD_BYTE;
            let rest = index % HAN_PER_LEAD_BYTE;
            (lead << 24)
                | ((0x02 + rest / HAN_THIRD_BYTE_COUNT) << 16)
                | ((0x02 + 2 * (rest % HAN_THIRD_BYTE_COUNT)) << 8)
        }
        None => {
            let mut value = codepoint + 1;
            let mut primary = 2 + (value % 18) * 14;
            value /= 18;
            primary |= (2 + (value % 254)) << 8;
            value /= 254;
            primary |= (4 + (value % 251)) << 16;
            primary | (UNASSIGNED_IMPLICIT_LEAD_BYTE << 24)
        }
    };
    make_element(primary, COMMON_WEIGHT, COMMON_WEIGHT)
}

/// `LookupValue`: the trie value of a code point in the root table.
fn lookup_value(table: &Table, codepoint: u32) -> u32 {
    if codepoint >= 0x110000 {
        return 0;
    }
    let block = table.trie_stage1[(codepoint >> TRIE_SHIFT) as usize];
    table.trie_stage2[(block + (codepoint & TRIE_MASK)) as usize]
}

/// `LookupTailoringValue`: the trie value of a code point in the part of a tailoring that can hold it.
fn lookup_tailoring_value(tailoring: &Tailoring, codepoint: u32, range: (usize, usize)) -> Option<u32> {
    let (lower, upper) = range;
    tailoring.codepoints[lower..upper]
        .binary_search(&codepoint)
        .ok()
        .map(|at| tailoring.values[lower + at])
}

/// `ElementGenerator`: the collation elements of a string of code points.
struct ElementGenerator<'a> {
    root: &'static Root,
    /// the table the code point that is being processed comes from
    table: &'static Table,
    tailoring: Option<&'static Tailoring>,
    tailored: &'a TailoredBlocks,
    text: &'a mut Vec<u32>,
    /// the positions a discontiguous contraction matched, reused across the characters
    skipped_buffer: Vec<usize>,
    fast_elements: &'a [u64],
    fast_expansions: &'a [u64],
}

impl ElementGenerator<'_> {
    /// `AppendElements`: the elements at `[offset, offset + count)` of the table, without the ignorable ones.
    fn append_elements(&self, offset: u32, count: u32, result: &mut Vec<u64>) {
        for &element in &self.table.ces[offset as usize..(offset + count) as usize] {
            if element != 0 {
                result.push(element);
            }
        }
    }

    /// `MatchPrefix`.
    fn match_prefix(&self, chars_offset: u32, chars_length: u32, position: usize) -> bool {
        let length = chars_length as usize;
        if position < length {
            return false;
        }
        // the context is stored in reverse order, closest character first
        (0..length).all(|i| self.text[position - 1 - i] == self.table.context_chars[chars_offset as usize + i])
    }

    /// `MatchContraction`: how many characters it consumes, and the ones it skips into `skipped_buffer`.
    fn match_contraction(&mut self, chars_offset: u32, chars_length: u32, position: usize) -> Option<usize> {
        let chars = &self.table.context_chars[chars_offset as usize..];
        let text = &*self.text;
        if position + 1 >= text.len() {
            return None;
        }
        // the contraction only matches when the next character continues it, or is a mark that the contraction
        // can reach across
        let next = text[position + 1];
        if next != chars[0] && normalizer::combining_class(next) == 0 {
            return None;
        }
        // a contraction can skip over combining marks that do not block the character it continues with, which
        // is the case when their combining class is lower
        let mut pos = position + 1;
        let mut matched = 0usize;
        let mut discontiguous = false;
        self.skipped_buffer.clear();
        while matched < chars_length as usize && pos < text.len() {
            let combining_class = normalizer::combining_class(text[pos]);
            if text[pos] == chars[matched] {
                if discontiguous && combining_class == 0 {
                    // only combining marks can be moved out of order
                    return None;
                }
                if discontiguous {
                    self.skipped_buffer.push(pos);
                }
                matched += 1;
                pos += 1;
                continue;
            }
            if combining_class == 0 || combining_class >= normalizer::combining_class(chars[matched]) {
                // the character blocks the rest of the contraction
                return None;
            }
            discontiguous = true;
            pos += 1;
        }
        if matched < chars_length as usize {
            return None;
        }
        // everything up to the first skipped character is consumed directly
        Some(if self.skipped_buffer.is_empty() {
            chars_length as usize + 1
        } else {
            1
        })
    }

    /// `MatchContext`: the elements of the first context of the entry that matches at `position`, how many
    /// characters it consumes, and the ones it skips into `skipped`.
    fn match_context(&mut self, entry: Entry, position: usize, skipped: &mut Vec<usize>) -> Option<(u32, u32, usize)> {
        for i in 0..entry.context_count {
            let context = self.table.contexts[(entry.context_offset + i) as usize];
            let consumed = if context.kind == CONTEXT_PREFIX {
                if !self.match_prefix(context.chars_offset, context.chars_length, position) {
                    continue;
                }
                skipped.clear();
                1
            } else {
                let Some(consumed) = self.match_contraction(context.chars_offset, context.chars_length, position)
                else {
                    continue;
                };
                skipped.clone_from(&self.skipped_buffer);
                consumed
            };
            return Some((context.ce_offset, context.ce_count, consumed));
        }
        None
    }

    /// `Generate`: the elements of the text, then the sentinel.
    fn generate(&mut self, result: &mut Vec<u64>) {
        let mut skipped = Vec::new();
        let mut position = 0;
        while position < self.text.len() {
            let codepoint = self.text[position];
            if codepoint < FAST_LIMIT {
                let element = self.fast_elements[codepoint as usize];
                if element != 0 {
                    // the character maps to its elements no matter what surrounds it
                    result.push(element);
                    let expansion = self.fast_expansions[codepoint as usize];
                    if expansion != 0 {
                        result.push(expansion);
                    }
                    position += 1;
                    continue;
                }
            }
            let tailored = match self.tailoring {
                Some(tailoring) if self.tailored.contains(codepoint) => {
                    lookup_tailoring_value(tailoring, codepoint, self.tailored.range(codepoint))
                        .map(|value| (&tailoring.table, value))
                }
                _ => None,
            };
            let value = match tailored {
                Some((table, value)) => {
                    self.table = table;
                    value
                }
                None => {
                    self.table = &self.root.table;
                    lookup_value(&self.root.table, codepoint)
                }
            };
            let tag = value >> TAG_SHIFT;
            let index = (value & INDEX_MASK) as usize;
            let mut consumed = 1;
            if tag == TAG_CONTEXTS {
                let entry = self.table.entries[index];
                if let Some((ce_offset, ce_count, matched)) = self.match_context(entry, position, &mut skipped) {
                    consumed = matched;
                    self.append_elements(ce_offset, ce_count, result);
                    // characters that were skipped by a discontiguous contraction are removed from the text, the
                    // remaining characters keep their relative order
                    for &at in skipped.iter().rev() {
                        self.text.remove(at);
                    }
                } else if entry.ce_count > 0 {
                    self.append_elements(entry.ce_offset, entry.ce_count, result);
                } else {
                    result.push(implicit_element(self.root, codepoint));
                }
            } else if tag == TAG_SINGLE {
                let element = self.table.ces[index];
                if element != 0 {
                    result.push(element);
                }
            } else if tag == TAG_EXPANSION {
                let expansion = self.table.expansions[index];
                self.append_elements(expansion.ce_offset, expansion.ce_count, result);
            } else {
                result.push(implicit_element(self.root, codepoint));
            }
            position += consumed;
        }
        result.push(NO_CE);
    }
}

/// `SortKeyLevel`: one level of the sort key, the levels are concatenated once all elements are processed.
struct SortKeyLevel<'a> {
    bytes: &'a mut Vec<u8>,
}

impl SortKeyLevel<'_> {
    fn new(bytes: &mut Vec<u8>) -> SortKeyLevel<'_> {
        bytes.clear();
        SortKeyLevel { bytes }
    }

    fn append_byte(&mut self, byte: u32) {
        self.bytes.push(byte as u8);
    }

    /// `AppendWeight16`: a 16-bit weight, without its trailing zero byte.
    fn append_weight16(&mut self, weight: u32) {
        self.bytes.push((weight >> 8) as u8);
        if weight & 0xFF != 0 {
            self.bytes.push(weight as u8);
        }
    }

    /// `AppendReverseWeight16`: a 16-bit weight in reverse byte order, for the backwards secondary level.
    fn append_reverse_weight16(&mut self, weight: u32) {
        if weight & 0xFF != 0 {
            self.bytes.push(weight as u8);
        }
        self.bytes.push((weight >> 8) as u8);
    }

    /// `AppendWeight32`: a 32-bit weight, up to its first zero byte.
    fn append_weight32(&mut self, weight: u32) {
        for shift in [24, 16, 8, 0] {
            let byte = (weight >> shift) as u8;
            if byte == 0 {
                break;
            }
            self.bytes.push(byte);
        }
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    /// `AppendTo`: everything but the last byte, which is the terminator of the level.
    fn append_to(&self, result: &mut Vec<u8>) {
        if let Some((_, rest)) = self.bytes.split_last() {
            result.extend_from_slice(rest);
        }
    }
}

const PRIMARY_LEVEL_FLAG: u32 = 0x02;
const SECONDARY_LEVEL_FLAG: u32 = 0x04;
const CASE_LEVEL_FLAG: u32 = 0x08;
const TERTIARY_LEVEL_FLAG: u32 = 0x10;
const QUATERNARY_LEVEL_FLAG: u32 = 0x20;

/// `GetLevelMask`: the levels that are written for the settings.
fn level_mask(settings: &Settings) -> u32 {
    let levels = match settings.strength {
        Strength::Primary => 0x02,
        Strength::Secondary => 0x06,
        Strength::Tertiary => 0x16,
        _ => 0x36,
    };
    if settings.case_level {
        levels | CASE_LEVEL_FLAG
    } else {
        levels
    }
}

/// The primary with its lead byte permuted by the script reordering of the locale.
fn reorder(primary: u32, reorder_table: Option<&[u8]>) -> u32 {
    match reorder_table {
        Some(table) => (u32::from(table[(primary >> 24) as usize]) << 24) | (primary & 0x00FF_FFFF),
        None => primary,
    }
}

/// The bytes of a primary after its lead byte, up to the first zero byte.
fn push_primary_rest(primary: u32, result: &mut Vec<u8>) {
    let second = (primary >> 16) as u8;
    if second != 0 {
        result.push(second);
        let third = (primary >> 8) as u8;
        if third != 0 {
            result.push(third);
            let fourth = primary as u8;
            if fourth != 0 {
                result.push(fourth);
            }
        }
    }
}

/// The tertiary weight with caseFirst=upperFirst: the case bits are part of it.
fn upper_first_tertiary(mut tertiary: u32, lower: u32) -> u32 {
    if tertiary <= NO_CE_WEIGHT {
        // separators are unchanged
    } else if lower > 0xFFFF {
        // invert the case bits of primary and secondary elements
        tertiary ^= CASE_MASK;
        if tertiary < (TER_UPPER_FIRST_COMMON_HIGH << 8) {
            tertiary = tertiary.wrapping_sub(0x4000);
        }
    } else {
        // keep the uppercase bits of tertiary elements
        tertiary += 0x4000;
    }
    tertiary
}

/// Writes the pending run of `common` common weights: `middle` for each full run, then the byte that says
/// whether the weight after the run is below or above the common one.
fn flush_common(
    level: &mut SortKeyLevel,
    common: &mut i32,
    max_count: i32,
    middle: u32,
    low: u32,
    high: u32,
    below: bool,
) {
    if *common == 0 {
        return;
    }
    *common -= 1;
    while *common >= max_count {
        level.append_byte(middle);
        *common -= max_count;
    }
    level.append_byte(if below {
        low + *common as u32
    } else {
        high - *common as u32
    });
    *common = 0;
}

/// `WriteSortKey`: the sort key of the elements under any settings.
fn write_sort_key(
    elements: &[u64],
    settings: &Settings,
    reorder_table: Option<&[u8]>,
    result: &mut Vec<u8>,
    levels_buffers: &mut [Vec<u8>; 4],
) {
    let compressible_lead_byte = &root().compressible_lead_byte;
    let levels = level_mask(settings);
    let upper_first = settings.case_first == CaseFirst::UpperFirst;
    // the case bits are only kept in the tertiary weight when caseFirst is set without a case level
    let tertiary_mask = if settings.case_first != CaseFirst::Default && !settings.case_level {
        CASE_AND_TERTIARY_MASK
    } else {
        ONLY_TERTIARY_MASK
    };
    let alternate_shifted = settings.alternate_shifted;
    let backward_secondary = settings.backward_secondary;
    let primary_strength = settings.strength == Strength::Primary;
    // +1 so that primary ignorables test out early
    let variable_top = if alternate_shifted { VARIABLE_TOP_PRIMARY + 1 } else { 0 };

    let [l0, l1, l2, l3] = levels_buffers;
    let mut secondaries = SortKeyLevel::new(l0);
    let mut cases = SortKeyLevel::new(l1);
    let mut tertiaries = SortKeyLevel::new(l2);
    let mut quaternaries = SortKeyLevel::new(l3);

    let mut previous_primary = 0u32; // 0 means no primary compression is in progress
    let mut common_cases = 0i32;
    let mut common_secondaries = 0i32;
    let mut common_tertiaries = 0i32;
    let mut common_quaternaries = 0i32;
    let mut previous_secondary = 0u32;
    let mut secondary_segment_start = 0usize;

    let mut position = 0;
    while position < elements.len() {
        let mut element = elements[position];
        position += 1;
        let mut primary = (element >> 32) as u32;
        if primary < variable_top && primary > MERGE_SEPARATOR_PRIMARY {
            // a variable element, shift it to the quaternary level and ignore the primary ignorables that follow it
            if common_quaternaries != 0 {
                common_quaternaries -= 1;
                while common_quaternaries >= QUAT_COMMON_MAX_COUNT {
                    quaternaries.append_byte(QUAT_COMMON_MIDDLE);
                    common_quaternaries -= QUAT_COMMON_MAX_COUNT;
                }
                quaternaries.append_byte(QUAT_COMMON_LOW + common_quaternaries as u32);
                common_quaternaries = 0;
            }
            loop {
                if levels & QUATERNARY_LEVEL_FLAG != 0 {
                    primary = reorder(primary, reorder_table);
                    if (primary >> 24) >= QUAT_SHIFTED_LIMIT_BYTE {
                        // keep shifted primaries out of the common compression range
                        quaternaries.append_byte(QUAT_SHIFTED_LIMIT_BYTE);
                    }
                    quaternaries.append_weight32(primary);
                }
                loop {
                    element = elements[position];
                    position += 1;
                    primary = (element >> 32) as u32;
                    if primary != 0 {
                        break;
                    }
                }
                if !(primary < variable_top && primary > MERGE_SEPARATOR_PRIMARY) {
                    break;
                }
            }
        }
        if primary > NO_CE_PRIMARY && levels & PRIMARY_LEVEL_FLAG != 0 {
            // the un-reordered primary determines whether the weight can be compressed
            let compressible = compressible_lead_byte[(primary >> 24) as usize] != 0;
            primary = reorder(primary, reorder_table);
            let lead = primary >> 24;
            if !compressible || lead != (previous_primary >> 24) {
                if previous_primary != 0 {
                    if primary < previous_primary {
                        // no compression terminator at the end of the level
                        if lead > MERGE_SEPARATOR_BYTE {
                            result.push(PRIMARY_COMPRESSION_LOW_BYTE);
                        }
                    } else {
                        result.push(PRIMARY_COMPRESSION_HIGH_BYTE);
                    }
                }
                result.push(lead as u8);
                previous_primary = if compressible { primary } else { 0 };
            }
            push_primary_rest(primary, result);
        }

        let lower = element as u32;
        if lower == 0 {
            // completely ignorable
            continue;
        }

        if levels & SECONDARY_LEVEL_FLAG != 0 {
            let secondary = lower >> 16;
            if secondary == 0 {
                // secondary ignorable
            } else if secondary == COMMON_WEIGHT && (!backward_secondary || primary != MERGE_SEPARATOR_PRIMARY) {
                common_secondaries += 1;
            } else if !backward_secondary {
                flush_common(
                    &mut secondaries,
                    &mut common_secondaries,
                    SEC_COMMON_MAX_COUNT,
                    SEC_COMMON_MIDDLE,
                    SEC_COMMON_LOW,
                    SEC_COMMON_HIGH,
                    secondary < COMMON_WEIGHT,
                );
                secondaries.append_weight16(secondary);
            } else {
                if common_secondaries != 0 {
                    common_secondaries -= 1;
                    // the weights are appended in reverse, the level is reversed again below
                    let remainder = common_secondaries % SEC_COMMON_MAX_COUNT;
                    secondaries.append_byte(if previous_secondary < COMMON_WEIGHT {
                        SEC_COMMON_LOW + remainder as u32
                    } else {
                        SEC_COMMON_HIGH - remainder as u32
                    });
                    common_secondaries -= remainder;
                    while common_secondaries > 0 {
                        secondaries.append_byte(SEC_COMMON_MIDDLE);
                        common_secondaries -= SEC_COMMON_MAX_COUNT;
                    }
                }
                if primary > 0 && primary <= MERGE_SEPARATOR_PRIMARY {
                    // backwards secondary weights are compared within segments that are separated by the merge
                    // separator
                    if secondary_segment_start + 1 < secondaries.len() {
                        secondaries.bytes[secondary_segment_start..].reverse();
                    }
                    secondaries.append_byte(if primary == NO_CE_PRIMARY {
                        LEVEL_SEPARATOR_BYTE
                    } else {
                        MERGE_SEPARATOR_BYTE
                    });
                    previous_secondary = 0;
                    secondary_segment_start = secondaries.len();
                } else {
                    secondaries.append_reverse_weight16(secondary);
                    previous_secondary = secondary;
                }
            }
        }

        if levels & CASE_LEVEL_FLAG != 0 {
            let ignorable = if primary_strength {
                primary == 0
            } else {
                lower <= 0xFFFF
            };
            if !ignorable {
                // the case bits and the tertiary lead byte
                let mut value = (lower >> 8) & 0xFF;
                if value & 0xC0 == 0 && value > LEVEL_SEPARATOR_BYTE {
                    common_cases += 1;
                } else {
                    if !upper_first {
                        // lowerFirst: common weights compress to nibbles 1..7..13, mixed is 14, upper is 15
                        if common_cases != 0 && (value > LEVEL_SEPARATOR_BYTE || !cases.is_empty()) {
                            common_cases -= 1;
                            while common_cases >= CASE_LOWER_FIRST_COMMON_MAX_COUNT {
                                cases.append_byte(CASE_LOWER_FIRST_COMMON_MIDDLE << 4);
                                common_cases -= CASE_LOWER_FIRST_COMMON_MAX_COUNT;
                            }
                            let byte = if value <= LEVEL_SEPARATOR_BYTE {
                                CASE_LOWER_FIRST_COMMON_LOW + common_cases as u32
                            } else {
                                CASE_LOWER_FIRST_COMMON_HIGH - common_cases as u32
                            };
                            cases.append_byte(byte << 4);
                            common_cases = 0;
                        }
                        if value > LEVEL_SEPARATOR_BYTE {
                            value = (CASE_LOWER_FIRST_COMMON_HIGH + (value >> 6)) << 4;
                        }
                    } else {
                        // upperFirst: common weights compress to nibbles 3..15, mixed is 2, upper is 1
                        if common_cases != 0 {
                            common_cases -= 1;
                            while common_cases >= CASE_UPPER_FIRST_COMMON_MAX_COUNT {
                                cases.append_byte(CASE_UPPER_FIRST_COMMON_LOW << 4);
                                common_cases -= CASE_UPPER_FIRST_COMMON_MAX_COUNT;
                            }
                            cases.append_byte((CASE_UPPER_FIRST_COMMON_LOW + common_cases as u32) << 4);
                            common_cases = 0;
                        }
                        if value > LEVEL_SEPARATOR_BYTE {
                            value = (CASE_UPPER_FIRST_COMMON_LOW - (value >> 6)) << 4;
                        }
                    }
                    cases.append_byte(value);
                }
            }
        }

        if levels & TERTIARY_LEVEL_FLAG != 0 {
            let mut tertiary = lower & tertiary_mask;
            if tertiary == COMMON_WEIGHT {
                common_tertiaries += 1;
            } else if tertiary_mask & 0x8000 == 0 {
                // tertiary weights without case bits, lead bytes 06..3F move to C6..FF
                flush_common(
                    &mut tertiaries,
                    &mut common_tertiaries,
                    TER_ONLY_COMMON_MAX_COUNT,
                    TER_ONLY_COMMON_MIDDLE,
                    TER_ONLY_COMMON_LOW,
                    TER_ONLY_COMMON_HIGH,
                    tertiary < COMMON_WEIGHT,
                );
                if tertiary > COMMON_WEIGHT {
                    tertiary += 0xC000;
                }
                tertiaries.append_weight16(tertiary);
            } else if !upper_first {
                // tertiary weights with caseFirst=lowerFirst, lead bytes 06..BF move to 46..FF
                flush_common(
                    &mut tertiaries,
                    &mut common_tertiaries,
                    TER_LOWER_FIRST_COMMON_MAX_COUNT,
                    TER_LOWER_FIRST_COMMON_MIDDLE,
                    TER_LOWER_FIRST_COMMON_LOW,
                    TER_LOWER_FIRST_COMMON_HIGH,
                    tertiary < COMMON_WEIGHT,
                );
                if tertiary > COMMON_WEIGHT {
                    tertiary += 0x4000;
                }
                tertiaries.append_weight16(tertiary);
            } else {
                // tertiary weights with caseFirst=upperFirst
                tertiary = upper_first_tertiary(tertiary, lower);
                flush_common(
                    &mut tertiaries,
                    &mut common_tertiaries,
                    TER_UPPER_FIRST_COMMON_MAX_COUNT,
                    TER_UPPER_FIRST_COMMON_MIDDLE,
                    TER_UPPER_FIRST_COMMON_LOW,
                    TER_UPPER_FIRST_COMMON_HIGH,
                    tertiary < (TER_UPPER_FIRST_COMMON_LOW << 8),
                );
                tertiaries.append_weight16(tertiary);
            }
        }

        if levels & QUATERNARY_LEVEL_FLAG != 0 {
            let mut quaternary = lower & 0xFFFF;
            if quaternary & 0xC0 == 0 && quaternary > NO_CE_WEIGHT {
                common_quaternaries += 1;
            } else if quaternary == NO_CE_WEIGHT && !alternate_shifted && quaternaries.is_empty() {
                // with alternate=non-ignorable and only common weights nothing needs to be written
                quaternaries.append_byte(LEVEL_SEPARATOR_BYTE);
            } else {
                quaternary = if quaternary == NO_CE_WEIGHT {
                    LEVEL_SEPARATOR_BYTE
                } else {
                    0xFC + ((quaternary >> 6) & 3)
                };
                flush_common(
                    &mut quaternaries,
                    &mut common_quaternaries,
                    QUAT_COMMON_MAX_COUNT,
                    QUAT_COMMON_MIDDLE,
                    QUAT_COMMON_LOW,
                    QUAT_COMMON_HIGH,
                    quaternary < QUAT_COMMON_LOW,
                );
                quaternaries.append_byte(quaternary);
            }
        }

        if (lower >> 24) == LEVEL_SEPARATOR_BYTE {
            // the sentinel element that terminates the levels
            break;
        }
    }

    if levels & SECONDARY_LEVEL_FLAG != 0 {
        result.push(LEVEL_SEPARATOR_BYTE as u8);
        secondaries.append_to(result);
    }
    if levels & CASE_LEVEL_FLAG != 0 {
        result.push(LEVEL_SEPARATOR_BYTE as u8);
        // the nibbles are written as pairs, except for separator bytes
        let mut pending = 0u8;
        for i in 0..cases.len().saturating_sub(1) {
            let value = cases.bytes[i];
            if pending == 0 {
                pending = value;
            } else {
                result.push(pending | (value >> 4));
                pending = 0;
            }
        }
        if pending != 0 {
            result.push(pending);
        }
    }
    if levels & TERTIARY_LEVEL_FLAG != 0 {
        result.push(LEVEL_SEPARATOR_BYTE as u8);
        tertiaries.append_to(result);
    }
    if levels & QUATERNARY_LEVEL_FLAG != 0 {
        result.push(LEVEL_SEPARATOR_BYTE as u8);
        quaternaries.append_to(result);
    }
}

/// The secondary and tertiary weights of an element for the settings almost every collation uses
/// (`WriteSimpleSortKey`, `GetFastSortKey`).
fn simple_lower_levels(
    lower: u32,
    upper_first: bool,
    secondaries: &mut SortKeyLevel,
    tertiaries: &mut SortKeyLevel,
    common_secondaries: &mut i32,
    common_tertiaries: &mut i32,
) {
    let secondary = lower >> 16;
    if secondary == COMMON_WEIGHT {
        *common_secondaries += 1;
    } else if secondary != 0 {
        flush_common(
            secondaries,
            common_secondaries,
            SEC_COMMON_MAX_COUNT,
            SEC_COMMON_MIDDLE,
            SEC_COMMON_LOW,
            SEC_COMMON_HIGH,
            secondary < COMMON_WEIGHT,
        );
        secondaries.append_weight16(secondary);
    }

    let mut tertiary = lower
        & if upper_first {
            CASE_AND_TERTIARY_MASK
        } else {
            ONLY_TERTIARY_MASK
        };
    if tertiary == COMMON_WEIGHT {
        *common_tertiaries += 1;
    } else if !upper_first {
        flush_common(
            tertiaries,
            common_tertiaries,
            TER_ONLY_COMMON_MAX_COUNT,
            TER_ONLY_COMMON_MIDDLE,
            TER_ONLY_COMMON_LOW,
            TER_ONLY_COMMON_HIGH,
            tertiary < COMMON_WEIGHT,
        );
        if tertiary > COMMON_WEIGHT {
            tertiary += 0xC000;
        }
        tertiaries.append_weight16(tertiary);
    } else {
        // with caseFirst=upper the case bits are part of the tertiary weight
        tertiary = upper_first_tertiary(tertiary, lower);
        flush_common(
            tertiaries,
            common_tertiaries,
            TER_UPPER_FIRST_COMMON_MAX_COUNT,
            TER_UPPER_FIRST_COMMON_MIDDLE,
            TER_UPPER_FIRST_COMMON_LOW,
            TER_UPPER_FIRST_COMMON_HIGH,
            tertiary < (TER_UPPER_FIRST_COMMON_LOW << 8),
        );
        tertiaries.append_weight16(tertiary);
    }
}

/// `WriteSimpleSortKey`: the levels of a sort key for tertiary strength, no case level and no shifting. The case
/// ordering and the script reordering only change how a weight is written.
fn write_simple_sort_key(
    elements: &[u64],
    upper_first: bool,
    reorder_table: Option<&[u8]>,
    result: &mut Vec<u8>,
    levels: &mut [Vec<u8>; 4],
) {
    let compressible_lead_byte = &root().compressible_lead_byte;
    let [l0, _, l2, _] = levels;
    let mut secondaries = SortKeyLevel::new(l0);
    let mut tertiaries = SortKeyLevel::new(l2);
    let mut previous_primary = 0u32;
    let mut common_secondaries = 0;
    let mut common_tertiaries = 0;

    for &element in elements {
        let mut primary = (element >> 32) as u32;
        if primary > NO_CE_PRIMARY {
            // the un-reordered primary determines whether the weight can be compressed
            let compressible = compressible_lead_byte[(primary >> 24) as usize] != 0;
            primary = reorder(primary, reorder_table);
            let lead = primary >> 24;
            if !compressible || lead != (previous_primary >> 24) {
                if previous_primary != 0 {
                    if primary < previous_primary {
                        // no compression terminator at the end of a merged segment
                        if lead > MERGE_SEPARATOR_BYTE {
                            result.push(PRIMARY_COMPRESSION_LOW_BYTE);
                        }
                    } else {
                        result.push(PRIMARY_COMPRESSION_HIGH_BYTE);
                    }
                }
                result.push(lead as u8);
                previous_primary = if compressible { primary } else { 0 };
            }
            push_primary_rest(primary, result);
        }

        let lower = element as u32;
        if lower == 0 {
            continue;
        }
        simple_lower_levels(
            lower,
            upper_first,
            &mut secondaries,
            &mut tertiaries,
            &mut common_secondaries,
            &mut common_tertiaries,
        );
        if (lower >> 24) == LEVEL_SEPARATOR_BYTE {
            break;
        }
    }

    result.push(LEVEL_SEPARATOR_BYTE as u8);
    secondaries.append_to(result);
    result.push(LEVEL_SEPARATOR_BYTE as u8);
    tertiaries.append_to(result);
}

/// A character of at most two UTF-8 bytes below [`FAST_LIMIT`] at `position`, and its length.
fn fast_codepoint(data: &[u8], position: usize) -> Option<(u32, usize)> {
    let byte = data[position];
    if byte < 0x80 {
        return Some((u32::from(byte), 1));
    }
    if byte & 0xE0 == 0xC0 && position + 1 < data.len() {
        let trail = data[position + 1];
        if trail & 0xC0 != 0x80 {
            return None;
        }
        let codepoint = (u32::from(byte & 0x1F) << 6) | u32::from(trail & 0x3F);
        return (codepoint < FAST_LIMIT).then_some((codepoint, 2));
    }
    None
}

/// `Collator`: a collation's tables and settings, immutable once built.
pub struct Collator {
    settings: Settings,
    /// the tailoring of the collation, `None` when it uses the root collation
    tailoring: Option<&'static Tailoring>,
    /// the elements of every character below [`FAST_LIMIT`]: the first is 0 when the character needs the general
    /// path, the second is 0 when it has only one
    fast_elements: Vec<u64>,
    fast_expansions: Vec<u64>,
    /// the code point blocks the locale tailors
    tailored: TailoredBlocks,
    /// whether the levels are written the way the root collation writes them
    simple_settings: bool,
}

/// `FindCollation`: a collation by its lowercase name.
fn find_collation(collation: &str) -> Option<&'static super::data::CollationInfo> {
    INFOS
        .binary_search_by(|info| info.name.cmp(collation))
        .ok()
        .map(|at| &INFOS[at])
}

impl Collator {
    /// `Collator(CollationSettings)`: the root collation with these settings.
    pub fn with_settings(settings: Settings) -> Collator {
        Collator::build(settings, None)
    }

    /// `Collator(const string &)`: the collation of a name such as "de" or "fr_ca", or the root collation when
    /// the locale is unknown.
    pub fn new(collation: &str) -> Collator {
        match find_collation(&collation.to_lowercase()) {
            Some(info) => {
                // the tables of the collation are decompressed here, the sort keys only read them
                let settings = Settings {
                    strength: match info.strength {
                        0 => Strength::Primary,
                        1 => Strength::Secondary,
                        2 => Strength::Tertiary,
                        3 => Strength::Quaternary,
                        _ => Strength::Identical,
                    },
                    case_level: info.case_level,
                    case_first: match info.case_first {
                        1 => CaseFirst::LowerFirst,
                        2 => CaseFirst::UpperFirst,
                        _ => CaseFirst::Default,
                    },
                    alternate_shifted: info.alternate_shifted,
                    backward_secondary: info.backward_secondary,
                    normalization: info.normalization,
                };
                Collator::build(settings, Some(tailoring(info.unit)))
            }
            None => Collator::build(Settings::default(), None),
        }
    }

    /// `HasCollation`.
    pub fn has_collation(collation: &str) -> bool {
        find_collation(&collation.to_lowercase()).is_some()
    }

    /// `GetCollations`: the names of all collations, sorted.
    pub fn collations() -> impl Iterator<Item = &'static str> {
        INFOS.iter().map(|info| info.name)
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// `BuildFastPath`: the characters that map to one or two elements without depending on their neighbours are
    /// collated without decomposing the string or searching the tables.
    fn build(settings: Settings, tailoring: Option<&'static Tailoring>) -> Collator {
        let root = root();
        let tailored = match tailoring {
            Some(tailoring) => TailoredBlocks::build(&tailoring.codepoints),
            None => TailoredBlocks::empty(),
        };
        let mut fast_elements = vec![0u64; FAST_LIMIT as usize];
        let mut fast_expansions = vec![0u64; FAST_LIMIT as usize];
        for codepoint in 0..FAST_LIMIT {
            let mut value = lookup_value(&root.table, codepoint);
            let mut table = &root.table;
            if let Some(tailoring) = tailoring
                && tailored.contains(codepoint)
                && let Some(tailored_value) = lookup_tailoring_value(tailoring, codepoint, tailored.range(codepoint))
            {
                value = tailored_value;
                table = &tailoring.table;
            }
            let tag = value >> TAG_SHIFT;
            let index = (value & INDEX_MASK) as usize;
            if tag == TAG_SINGLE {
                fast_elements[codepoint as usize] = table.ces[index];
            } else if tag == TAG_EXPANSION && table.expansions[index].ce_count == 2 {
                let offset = table.expansions[index].ce_offset as usize;
                fast_elements[codepoint as usize] = table.ces[offset];
                fast_expansions[codepoint as usize] = table.ces[offset + 1];
            }
        }
        // the script reordering only remaps the lead byte of a primary weight, which the fast path handles; the
        // other settings change how the levels are written
        let simple_settings = settings.strength == Strength::Tertiary
            && !settings.case_level
            && settings.case_first != CaseFirst::LowerFirst
            && !settings.alternate_shifted
            && !settings.backward_secondary;
        Collator {
            settings,
            tailoring,
            fast_elements,
            fast_expansions,
            tailored,
            simple_settings,
        }
    }

    fn reorder_table(&self) -> Option<&'static [u8]> {
        self.tailoring.and_then(|t| t.reorder_table.as_deref())
    }

    /// `GetFastElements`: the elements of a string of simple characters, for the settings the fast path does not
    /// write sort keys for; `false` when a character needs the general path.
    fn fast_elements(&self, data: &[u8], elements: &mut Vec<u64>) -> bool {
        elements.clear();
        let mut position = 0;
        while position < data.len() {
            let Some((codepoint, length)) = fast_codepoint(data, position) else {
                return false;
            };
            position += length;
            let element = self.fast_elements[codepoint as usize];
            if element == 0 {
                return false;
            }
            elements.push(element);
            let expansion = self.fast_expansions[codepoint as usize];
            if expansion != 0 {
                elements.push(expansion);
            }
        }
        elements.push(NO_CE);
        true
    }

    /// `GetFastSortKey`: the sort key of a string of simple characters; `false` when a character needs the
    /// general path.
    fn fast_sort_key(&self, data: &[u8], upper_first: bool, buffer: &mut CollationBuffer) -> bool {
        let compressible_lead_byte = &root().compressible_lead_byte;
        let reorder_table = self.reorder_table();
        let CollationBuffer {
            key: result, levels, ..
        } = buffer;
        result.clear();
        let [l0, _, l2, _] = levels;
        let mut secondaries = SortKeyLevel::new(l0);
        let mut tertiaries = SortKeyLevel::new(l2);
        let mut common_secondaries = 0;
        let mut common_tertiaries = 0;
        let mut previous_primary = 0u32;

        let mut position = 0;
        loop {
            // the sentinel element after the last character terminates the levels
            let mut element = NO_CE;
            let mut expansion = 0u64;
            if position < data.len() {
                let Some((codepoint, length)) = fast_codepoint(data, position) else {
                    return false;
                };
                position += length;
                element = self.fast_elements[codepoint as usize];
                if element == 0 {
                    // the character needs the general path, a contraction may start with it
                    return false;
                }
                expansion = self.fast_expansions[codepoint as usize];
            }

            loop {
                let mut primary = (element >> 32) as u32;
                if primary > NO_CE_PRIMARY {
                    // the un-reordered primary determines whether the weight can be compressed
                    let compressible = compressible_lead_byte[(primary >> 24) as usize] != 0;
                    primary = reorder(primary, reorder_table);
                    let lead = primary >> 24;
                    if !compressible || lead != (previous_primary >> 24) {
                        if previous_primary != 0 {
                            result.push(if primary < previous_primary {
                                PRIMARY_COMPRESSION_LOW_BYTE
                            } else {
                                PRIMARY_COMPRESSION_HIGH_BYTE
                            });
                        }
                        result.push(lead as u8);
                        previous_primary = if compressible { primary } else { 0 };
                    }
                    push_primary_rest(primary, result);
                }
                simple_lower_levels(
                    element as u32,
                    upper_first,
                    &mut secondaries,
                    &mut tertiaries,
                    &mut common_secondaries,
                    &mut common_tertiaries,
                );
                if expansion == 0 {
                    break;
                }
                element = expansion;
                expansion = 0;
            }

            if position >= data.len() && (element >> 32) as u32 == NO_CE_PRIMARY {
                break;
            }
        }

        result.push(LEVEL_SEPARATOR_BYTE as u8);
        secondaries.append_to(result);
        result.push(LEVEL_SEPARATOR_BYTE as u8);
        tertiaries.append_to(result);
        true
    }

    /// `GetSortKey`: the sort key of a UTF-8 string into `buffer.key`, terminated by a null byte.
    pub fn sort_key(&self, data: &[u8], buffer: &mut CollationBuffer) -> Result<()> {
        let upper_first = self.settings.case_first == CaseFirst::UpperFirst;
        if self.simple_settings {
            if self.fast_sort_key(data, upper_first, buffer) {
                buffer.key.push(0);
                return Ok(());
            }
        } else if self.fast_elements(data, &mut buffer.elements) {
            // the characters are simple but the settings are not, so only the sort key is written the long way
            buffer.key.clear();
            write_sort_key(
                &buffer.elements,
                &self.settings,
                self.reorder_table(),
                &mut buffer.key,
                &mut buffer.levels,
            );
            buffer.key.push(0);
            return Ok(());
        }
        let flags = normalizer::decode(data, &mut buffer.text)?;
        if self.settings.normalization && flags & normalizer::TEXT_HAS_MARKS != 0 && !normalizer::is_fcd(&buffer.text) {
            normalizer::decompose(&mut buffer.text);
        } else if flags & normalizer::TEXT_HAS_HANGUL != 0 {
            normalizer::decompose_hangul(&mut buffer.text);
        }
        buffer.elements.clear();
        let root = root();
        let mut generator = ElementGenerator {
            root,
            table: &root.table,
            tailoring: self.tailoring,
            tailored: &self.tailored,
            text: &mut buffer.text,
            skipped_buffer: Vec::new(),
            fast_elements: &self.fast_elements,
            fast_expansions: &self.fast_expansions,
        };
        generator.generate(&mut buffer.elements);

        buffer.key.clear();
        if !self.simple_settings {
            write_sort_key(
                &buffer.elements,
                &self.settings,
                self.reorder_table(),
                &mut buffer.key,
                &mut buffer.levels,
            );
        } else {
            write_simple_sort_key(
                &buffer.elements,
                upper_first,
                self.reorder_table(),
                &mut buffer.key,
                &mut buffer.levels,
            );
        }
        buffer.key.push(0);
        Ok(())
    }
}
