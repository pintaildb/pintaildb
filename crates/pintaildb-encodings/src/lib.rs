//! The encodings of `read_csv(..., encoding = ...)` beyond the reader's own utf-8, latin-1 and utf-16: a port of the
//! C++ baseline's encodings extension (its repository @ 2d1447a:
//! `src/encodings_extension.cpp` and `src/generated_encoded_functions.cpp`).
//!
//! The extension compiles one C++ map per ICU code page (990 of them, from ICU's `.ucm` files) and registers each,
//! with the names Python's codecs use for it, as an `EncodingFunction`. Here the same tables are data:
//! `tools/generate.py` reads them out of the extension's generated maps into `data/tables.zst`, one zstd frame,
//! and `src/generated.rs`, which says where each table is and which names refer to it. A table is unpacked the
//! first time a file is read in it.
//!
//! Decoding is the extension's `GeneratedEncodedFunction::Decode`, over a whole file at once: at each byte, the
//! longest byte sequence the table maps (up to its longest, and no further than the end of the file); a byte it
//! does not map is passed on as it is, so that the reader's UTF-8 check reports it.
//!
//! It is compiled in, as excel is: `pintaildb-database` registers it with the `encodings` feature.

mod generated;

use std::sync::{Arc, OnceLock};

use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::DataChunk;
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use pintaildb_core::execution::csv::{CORE_ENCODINGS, ExternalEncodings, register_external_encodings};
use pintaildb_core::function::udf::{
    TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfOverload, TableUdfRun, TableUdfScan, TableUdfSet,
    UserFunctions,
};

use generated::{NAMES, TABLES, UNPACKED_SIZE};

/// Where a table is in the unpacked `data/tables.zst`, and what `pintaildb_encodings()` says of it.
pub(crate) struct TableInfo {
    offset: usize,
    len: usize,
    /// the longest byte sequence the table maps (`GetLookupBytes`)
    max_input_bytes: usize,
    /// the longest UTF-8 it gives for one (`GetBytesPerIteration`)
    max_output_bytes: usize,
    /// how many byte sequences it maps (`map_size`)
    map_size: usize,
}

static PACKED: &[u8] = include_bytes!("../data/tables.zst");

/// A conversion table, unpacked (`EncodingIndex` over the extension's `map_entry_encoding` array).
struct Table {
    max_input_bytes: usize,
    /// the character of each byte that is one on its own
    single: [Option<char>; 256],
    /// whether a longer sequence starts with the byte
    lead: [bool; 256],
    /// the sequences of 2, 3 and 4 bytes, as big-endian numbers, in order, with their characters
    multi: [Vec<(u32, char)>; 3],
}

impl Table {
    /// Reads a table as `tools/generate.py` wrote it.
    fn parse(info: &TableInfo, bytes: &[u8]) -> Table {
        let mut reader = Varints { bytes, pos: 0 };
        let counts: [usize; 4] = std::array::from_fn(|_| reader.next() as usize);
        let mut table = Table {
            max_input_bytes: info.max_input_bytes,
            single: [None; 256],
            lead: [false; 256],
            multi: [Vec::new(), Vec::new(), Vec::new()],
        };
        for (len, count) in counts.into_iter().enumerate() {
            let (mut key, mut code) = (0u32, 0i64);
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                key += reader.next() as u32;
                let delta = reader.next();
                code += if delta & 1 == 1 {
                    -(delta.div_ceil(2) as i64)
                } else {
                    (delta / 2) as i64
                };
                let character = char::from_u32(code as u32).expect("the tables map to Unicode scalar values");
                entries.push((key, character));
            }
            if len == 0 {
                for (byte, character) in entries {
                    table.single[byte as usize] = Some(character);
                }
            } else {
                for &(key, _) in &entries {
                    table.lead[(key >> (8 * len)) as usize] = true;
                }
                table.multi[len - 1] = entries;
            }
        }
        debug_assert_eq!(reader.pos, bytes.len());
        table
    }

    /// `GeneratedEncodedFunction::Decode`, over all of `data`.
    fn decode(&self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + data.len() / 2);
        let mut utf8 = [0u8; 4];
        let mut pos = 0;
        while pos < data.len() {
            let first = data[pos];
            let mut found = None;
            if self.lead[first as usize] {
                // the longest sequence that matches, no longer than what is left of the file
                let longest = self.max_input_bytes.min(data.len() - pos);
                for len in (2..=longest).rev() {
                    let key = data[pos..pos + len]
                        .iter()
                        .fold(0u32, |key, &b| (key << 8) | u32::from(b));
                    let entries = &self.multi[len - 2];
                    if let Ok(i) = entries.binary_search_by_key(&key, |&(k, _)| k) {
                        found = Some((len, entries[i].1));
                        break;
                    }
                }
            }
            match found.or_else(|| self.single[first as usize].map(|c| (1, c))) {
                Some((len, character)) => {
                    out.extend_from_slice(character.encode_utf8(&mut utf8).as_bytes());
                    pos += len;
                }
                None => {
                    // no mapping for this byte: passed through unchanged
                    out.push(first);
                    pos += 1;
                }
            }
        }
        out
    }
}

/// The LEB128 varints of a table.
struct Varints<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Varints<'_> {
    fn next(&mut self) -> u64 {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = self.bytes[self.pos];
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }
}

/// The tables unpacked so far, by their index in [`TABLES`].
fn tables() -> &'static [OnceLock<Arc<Table>>] {
    static TABLE_CACHE: OnceLock<Vec<OnceLock<Arc<Table>>>> = OnceLock::new();
    TABLE_CACHE.get_or_init(|| TABLES.iter().map(|_| OnceLock::new()).collect())
}

/// The table of index `index`, unpacking it the first time.
fn table(index: usize) -> Arc<Table> {
    tables()[index]
        .get_or_init(|| {
            let unpacked = zstd::bulk::decompress(PACKED, UNPACKED_SIZE).expect("data/tables.zst unpacks");
            let info = &TABLES[index];
            Arc::new(Table::parse(info, &unpacked[info.offset..info.offset + info.len]))
        })
        .clone()
}

/// The index in [`TABLES`] of the encoding `name`, in any case (`case_insensitive_map_t` of `EncodingFunctionSet`).
fn find(name: &str) -> Option<usize> {
    fn lower(text: &str) -> impl Iterator<Item = u8> + '_ {
        text.bytes().map(|b| b.to_ascii_lowercase())
    }
    NAMES
        .binary_search_by(|(entry, _)| lower(entry).cmp(lower(name)))
        .ok()
        .map(|i| usize::from(NAMES[i].1))
}

/// The encodings of the extension, for the CSV reader.
struct Encodings;

impl ExternalEncodings for Encodings {
    fn decode(&self, name: &str, data: &[u8]) -> Option<Vec<u8>> {
        find(name).map(|index| table(index).decode(data))
    }
}

/// A row of `pintaildb_encodings()`: name, max_input_bytes, max_output_bytes, map_size.
type Row = (&'static str, i64, i64, i64);

/// `pintaildb_encodings()`: every encoding name `read_csv(encoding := ...)` takes.
struct EncodingsFunction;

impl TableUdf for EncodingsFunction {
    fn bind(&self, _input: TableUdfBindInput) -> Result<TableUdfBinding> {
        // `PintailDBEncodingsInit`: the reader's own and the extension's, sorted by name as it is registered
        let mut rows: Vec<Row> = CORE_ENCODINGS
            .iter()
            .map(|&(name, input, output)| (name, input as i64, output as i64, 0))
            .chain(NAMES.iter().map(|&(name, index)| {
                let info = &TABLES[usize::from(index)];
                (
                    name,
                    info.max_input_bytes as i64,
                    info.max_output_bytes as i64,
                    info.map_size as i64,
                )
            }))
            .collect();
        rows.sort_unstable_by_key(|row| row.0);
        Ok(TableUdfBinding {
            names: ["name", "max_input_bytes", "max_output_bytes", "map_size"]
                .map(String::from)
                .to_vec(),
            types: vec![
                LogicalType::VARCHAR,
                LogicalType::BIGINT,
                LogicalType::BIGINT,
                LogicalType::BIGINT,
            ],
            cardinality: Some((rows.len() as u64, true)),
            scan: Arc::new(EncodingsScan(Arc::new(rows))),
        })
    }
}

struct EncodingsScan(Arc<Vec<Row>>);

impl TableUdfScan for EncodingsScan {
    fn init(&self, _column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        Ok(Box::new(EncodingsRun {
            rows: self.0.clone(),
            offset: 0,
        }))
    }
}

struct EncodingsRun {
    rows: Arc<Vec<Row>>,
    offset: usize,
}

impl TableUdfRun for EncodingsRun {
    /// `PintailDBEncodingsFunction`
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        let rows = &self.rows[self.offset..(self.offset + STANDARD_VECTOR_SIZE).min(self.rows.len())];
        self.offset += rows.len();
        output.column_mut(0).set_strs(rows.iter().map(|row| row.0.as_bytes()));
        let numbers: [fn(&Row) -> i64; 3] = [|row| row.1, |row| row.2, |row| row.3];
        for (column, number) in numbers.into_iter().enumerate() {
            let data = output.column_mut(column + 1).data_mut::<i64>();
            for (slot, row) in data.iter_mut().zip(rows) {
                *slot = number(row);
            }
        }
        output.set_len(rows.len());
        Ok(())
    }
}

/// `LoadInternal`: the encodings, for the CSV reader of every database, and `pintaildb_encodings()` on the
/// functions of a database.
pub fn register(functions: &UserFunctions) -> Result<()> {
    register_external_encodings(Box::new(Encodings));
    functions.register_table(TableUdfSet {
        name: "pintaildb_encodings".to_string(),
        functions: vec![Arc::new(TableUdfOverload {
            name: "pintaildb_encodings".to_string(),
            arguments: Vec::new(),
            named_parameters: Vec::new(),
            projection_pushdown: false,
            function: Arc::new(EncodingsFunction),
        })],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_ascii_and_sorted_without_case() {
        assert!(NAMES.iter().all(|(name, _)| name.is_ascii()));
        assert!(
            NAMES
                .windows(2)
                .all(|pair| pair[0].0.to_ascii_lowercase() < pair[1].0.to_ascii_lowercase())
        );
        assert_eq!(find("SHIFT_JIS"), find("shift_jis"));
        assert!(find("utf-8").is_none());
    }

    #[test]
    fn every_table_unpacks_with_its_size() {
        let unpacked = zstd::bulk::decompress(PACKED, UNPACKED_SIZE).unwrap();
        assert_eq!(unpacked.len(), UNPACKED_SIZE);
        for info in TABLES {
            let table = Table::parse(info, &unpacked[info.offset..info.offset + info.len]);
            let size = table.single.iter().flatten().count() + table.multi.iter().map(Vec::len).sum::<usize>();
            assert_eq!(size, info.map_size);
        }
    }

    /// With `PINTAILDB_ENCODINGS_MANIFEST` set to a file of lines "name<TAB>input<TAB>expected output", each input
    /// decodes to exactly the expected output (written by a reference decoder over the extension's own C++ maps).
    #[test]
    fn decodes_as_the_manifest_says() {
        let Ok(manifest) = std::env::var("PINTAILDB_ENCODINGS_MANIFEST") else {
            return;
        };
        let manifest = std::fs::read_to_string(manifest).unwrap();
        let mut checked = 0;
        for line in manifest.lines() {
            let [name, input, expected] = line.split('\t').collect::<Vec<_>>()[..] else {
                panic!("bad manifest line {line}");
            };
            let index = find(name).unwrap_or_else(|| panic!("no encoding {name}"));
            let decoded = table(index).decode(&std::fs::read(input).unwrap());
            assert!(
                decoded == std::fs::read(expected).unwrap(),
                "{name} decodes {input} differently"
            );
            checked += 1;
        }
        assert!(checked > 0);
        eprintln!("{checked} files decode as expected");
    }

    #[test]
    fn decodes_the_longest_sequence_and_passes_unmapped_bytes() {
        let shift_jis = table(find("shift_jis").unwrap());
        // 宮崎 in Shift-JIS, then ASCII
        assert_eq!(shift_jis.decode(b"\x8b\x7b\x8d\xe8,a"), "宮崎,a".as_bytes());
        // a lead byte at the end of the file, with nothing after it
        let cp1252 = table(find("windows-1252").unwrap());
        assert_eq!(cp1252.decode(b"\x80x"), "€x".as_bytes());
    }
}
