// Ported from cpp-baseline/extension/icu/collation/collation_loader.cpp and include/collation_data.hpp @ rust-port-baseline

//! The collation tables: the units of `collation_data.bin`, each compressed with zstd against one shared
//! dictionary, read into tables the first time a collation needs them.

use super::index::{DICTIONARY_SIZE, UNITS};
use std::sync::OnceLock;

/// `collation_dictionary` followed by `collation_unit_0`, `collation_unit_1`, ...
static DATA: &[u8] = include_bytes!("collation_data.bin");

/// `CollationTag`: what the trie value of a code point stands for.
pub(super) const TAG_SINGLE: u32 = 1;
pub(super) const TAG_EXPANSION: u32 = 2;
pub(super) const TAG_CONTEXTS: u32 = 3;
pub(super) const TAG_SHIFT: u32 = 30;
pub(super) const INDEX_MASK: u32 = (1 << TAG_SHIFT) - 1;
pub(super) const TRIE_SHIFT: u32 = 6;
pub(super) const TRIE_MASK: u32 = (1 << TRIE_SHIFT) - 1;
pub(super) const HAN_BLOCK_SHIFT: u32 = 8;
/// `COLLATION_CONTEXT_PREFIX`: the context precedes the character, stored in reverse order.
pub(super) const CONTEXT_PREFIX: u32 = 1;

const ROOT_UNIT: usize = 0;
const NORMALIZATION_UNIT: usize = 1;
const ROOT_ARRAY_COUNT: usize = 13;
const NORMALIZATION_ARRAY_COUNT: usize = 10;
const TAILORING_ARRAY_COUNT: usize = 8;

/// `CollationUnit`: where a unit is in [`DATA`].
pub(super) struct CollationUnit {
    pub offset: usize,
    pub compressed_size: usize,
    pub size: usize,
}

/// `CollationInfo`: a collation by name, its tables and its settings.
pub(super) struct CollationInfo {
    pub name: &'static str,
    pub unit: u32,
    pub strength: u8,
    pub case_level: bool,
    pub case_first: u8,
    pub alternate_shifted: bool,
    pub backward_secondary: bool,
    pub normalization: bool,
}

/// `CollationExpansion`.
#[derive(Clone, Copy)]
pub(super) struct Expansion {
    pub ce_offset: u32,
    pub ce_count: u32,
}

/// `CollationEntry`: the elements to use when no context matches, and the contexts.
#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub ce_offset: u32,
    pub ce_count: u32,
    pub context_offset: u32,
    pub context_count: u32,
}

/// `CollationContext`.
#[derive(Clone, Copy)]
pub(super) struct Context {
    pub chars_offset: u32,
    pub chars_length: u32,
    pub kind: u32,
    pub ce_offset: u32,
    pub ce_count: u32,
}

/// `CollationTable`; a tailoring has no trie.
#[derive(Default)]
pub(super) struct Table {
    pub trie_stage1: Vec<u32>,
    pub trie_stage2: Vec<u32>,
    pub ces: Vec<u64>,
    pub expansions: Vec<Expansion>,
    pub entries: Vec<Entry>,
    pub contexts: Vec<Context>,
    pub context_chars: Vec<u32>,
}

/// `CollationRoot`.
pub(super) struct Root {
    pub table: Table,
    /// whether the primary weights of a lead byte are compressed in a sort key
    pub compressible_lead_byte: Vec<u8>,
    /// Han characters in radical/stroke order, as runs of code points indexed by block
    pub han_block_lower: Vec<u32>,
    pub han_block_upper: Vec<u32>,
    pub han_range_start: Vec<u32>,
    pub han_range_index: Vec<u32>,
    pub han_range_length: Vec<u16>,
}

/// `CollationTailoring`.
pub(super) struct Tailoring {
    pub table: Table,
    /// sorted
    pub codepoints: Vec<u32>,
    /// the trie value of each code point
    pub values: Vec<u32>,
    /// the permutation of the primary lead bytes for `[reorder ...]`
    pub reorder_table: Option<Vec<u8>>,
}

/// `CollationNormalization`.
pub(super) struct Normalization {
    pub decomposition_chars: Vec<u32>,
    pub decomposition_codepoint: Vec<u32>,
    pub decomposition_offset: Vec<u32>,
    pub decomposition_length: Vec<u8>,
    pub combining_class_start: Vec<u32>,
    pub combining_class_end: Vec<u32>,
    pub combining_class_value: Vec<u8>,
    pub fcd_start: Vec<u32>,
    pub fcd_end: Vec<u32>,
    pub fcd_value: Vec<u16>,
}

/// `UnitCache::Load`: a unit, decompressed.
fn load(unit: usize) -> Vec<u8> {
    let entry = &UNITS[unit];
    let dictionary = &DATA[..DICTIONARY_SIZE];
    let compressed = &DATA[entry.offset..entry.offset + entry.compressed_size];
    let data = zstd::bulk::Decompressor::with_dictionary(dictionary)
        .and_then(|mut decompressor| decompressor.decompress(compressed, entry.size))
        .expect("Failed to decompress the collation data");
    assert_eq!(data.len(), entry.size, "Failed to decompress the collation data");
    data
}

/// `UnitReader`: the arrays of a unit, after a header with the length of each, padded to 8 bytes.
struct UnitReader {
    data: Vec<u8>,
    array: usize,
    position: usize,
}

impl UnitReader {
    fn new(data: Vec<u8>, array_count: usize) -> UnitReader {
        let header = array_count * 4;
        let position = header + (8 - header % 8) % 8;
        UnitReader {
            data,
            array: 0,
            position,
        }
    }

    /// The bytes of the next array of `width`-byte elements.
    fn next(&mut self, width: usize) -> &[u8] {
        let at = self.array * 4;
        let count = u32::from_le_bytes(self.data[at..at + 4].try_into().expect("four bytes")) as usize;
        self.array += 1;
        let start = self.position;
        self.position += count * width;
        assert!(self.position <= self.data.len(), "Collation data is corrupt");
        &self.data[start..self.position]
    }

    fn u8s(&mut self) -> Vec<u8> {
        self.next(1).to_vec()
    }

    fn u16s(&mut self) -> Vec<u16> {
        self.next(2)
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect()
    }

    fn u32s(&mut self) -> Vec<u32> {
        self.next(4)
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")))
            .collect()
    }

    fn u64s(&mut self) -> Vec<u64> {
        self.next(8)
            .chunks_exact(8)
            .map(|b| u64::from_le_bytes(b.try_into().expect("eight bytes")))
            .collect()
    }

    /// An array of structs of `N` 32-bit fields.
    fn structs<const N: usize, T>(&mut self, make: impl Fn([u32; N]) -> T) -> Vec<T> {
        self.next(4 * N)
            .chunks_exact(4 * N)
            .map(|b| {
                let mut fields = [0u32; N];
                for (i, field) in fields.iter_mut().enumerate() {
                    *field = u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().expect("four bytes"));
                }
                make(fields)
            })
            .collect()
    }

    fn expansions(&mut self) -> Vec<Expansion> {
        self.structs(|[ce_offset, ce_count]| Expansion { ce_offset, ce_count })
    }

    fn entries(&mut self) -> Vec<Entry> {
        self.structs(|[ce_offset, ce_count, context_offset, context_count]| Entry {
            ce_offset,
            ce_count,
            context_offset,
            context_count,
        })
    }

    fn contexts(&mut self) -> Vec<Context> {
        self.structs(|[chars_offset, chars_length, kind, ce_offset, ce_count]| Context {
            chars_offset,
            chars_length,
            kind,
            ce_offset,
            ce_count,
        })
    }
}

/// `GetCollationRoot`: read once.
pub(super) fn root() -> &'static Root {
    static ROOT: OnceLock<Root> = OnceLock::new();
    ROOT.get_or_init(|| {
        let mut reader = UnitReader::new(load(ROOT_UNIT), ROOT_ARRAY_COUNT);
        let ces = reader.u64s();
        let trie_stage1 = reader.u32s();
        let trie_stage2 = reader.u32s();
        let expansions = reader.expansions();
        let entries = reader.entries();
        let contexts = reader.contexts();
        let context_chars = reader.u32s();
        Root {
            table: Table {
                trie_stage1,
                trie_stage2,
                ces,
                expansions,
                entries,
                contexts,
                context_chars,
            },
            han_block_lower: reader.u32s(),
            han_block_upper: reader.u32s(),
            han_range_start: reader.u32s(),
            han_range_index: reader.u32s(),
            han_range_length: reader.u16s(),
            compressible_lead_byte: reader.u8s(),
        }
    })
}

/// `GetCollationNormalization`: read once.
pub(super) fn normalization() -> &'static Normalization {
    static NORMALIZATION: OnceLock<Normalization> = OnceLock::new();
    NORMALIZATION.get_or_init(|| {
        let mut reader = UnitReader::new(load(NORMALIZATION_UNIT), NORMALIZATION_ARRAY_COUNT);
        Normalization {
            decomposition_chars: reader.u32s(),
            decomposition_codepoint: reader.u32s(),
            decomposition_offset: reader.u32s(),
            combining_class_start: reader.u32s(),
            combining_class_end: reader.u32s(),
            fcd_start: reader.u32s(),
            fcd_end: reader.u32s(),
            fcd_value: reader.u16s(),
            decomposition_length: reader.u8s(),
            combining_class_value: reader.u8s(),
        }
    })
}

/// `GetCollationTailoring`: each unit read once.
pub(super) fn tailoring(unit: u32) -> &'static Tailoring {
    static TAILORINGS: [OnceLock<Tailoring>; UNITS.len()] = [const { OnceLock::new() }; UNITS.len()];
    TAILORINGS[unit as usize].get_or_init(|| {
        let mut reader = UnitReader::new(load(unit as usize), TAILORING_ARRAY_COUNT);
        let ces = reader.u64s();
        let expansions = reader.expansions();
        let entries = reader.entries();
        let contexts = reader.contexts();
        let context_chars = reader.u32s();
        let codepoints = reader.u32s();
        let values = reader.u32s();
        let reorder = reader.u8s();
        Tailoring {
            table: Table {
                ces,
                expansions,
                entries,
                contexts,
                context_chars,
                ..Table::default()
            },
            codepoints,
            values,
            reorder_table: (!reorder.is_empty()).then_some(reorder),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::index::INFOS;
    use super::*;

    #[test]
    fn every_unit_loads() {
        let root = root();
        assert_eq!(root.compressible_lead_byte.len(), 256);
        assert_eq!(root.table.trie_stage1.len(), 0x110000 >> TRIE_SHIFT);
        assert!(!normalization().decomposition_codepoint.is_empty());
        for info in &INFOS {
            let tailoring = tailoring(info.unit);
            assert_eq!(tailoring.codepoints.len(), tailoring.values.len());
        }
    }
}
