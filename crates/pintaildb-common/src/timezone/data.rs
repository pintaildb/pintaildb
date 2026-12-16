// Ported from cpp-baseline/extension/icu/datetime/tz_loader.cpp and include/tz_data.hpp @ rust-port-baseline

//! The time zone database of the ICU extension: the block that `scripts/generate_tz_data.py` writes (IANA release
//! 2026f), compressed with zstd, read once into tables the first time a zone is needed.

use std::sync::OnceLock;

/// `TZ_COMPRESSED`: the block, as `generated/tz_data.cpp` holds it.
static COMPRESSED: &[u8] = include_bytes!("tz_data.zst");
/// `TZ_UNCOMPRESSED_SIZE`.
const UNCOMPRESSED_SIZE: usize = 210_013;

/// `TZRule`: a recurring daylight saving rule, in seconds.
#[derive(Debug, Clone, Copy)]
pub(super) struct Rule {
    pub start_month: i8,
    pub start_day: i8,
    pub start_day_of_week: i8,
    pub start_time: i32,
    pub start_time_mode: i8,
    pub end_month: i8,
    pub end_day: i8,
    pub end_day_of_week: i8,
    pub end_time: i32,
    pub end_time_mode: i8,
    pub dst_savings: i32,
}

/// `TZZoneData`: the transitions of a zone (in seconds since the epoch), the offsets between them, and the rule that
/// follows the last.
#[derive(Debug)]
pub(super) struct ZoneData {
    pub transitions: Vec<i64>,
    /// `TZTypeOffset`: the standard and the daylight saving offset, in seconds; the first is the initial one
    pub type_offsets: Vec<(i32, i32)>,
    /// the index into `type_offsets` that each transition starts
    pub type_map: Vec<u8>,
    /// the zones that share this data, including the one that owns it
    pub links: Vec<u16>,
    /// the index of the rule from `final_year` on, or -1
    pub final_rule: i16,
    pub final_raw: i32,
    pub final_year: i32,
}

/// `TZData`.
#[derive(Debug)]
pub(super) struct TzData {
    /// the names of the zones, in order, with the index of their data
    pub zones: Vec<(String, u16)>,
    pub zone_data: Vec<ZoneData>,
    pub rules: Vec<Rule>,
}

/// Reads little-endian values from the block, refusing to reach past its end.
struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> &'a [u8] {
        let end = self.position.checked_add(count).filter(|end| *end <= self.bytes.len());
        let end = end.expect("The time zone data is corrupt");
        let taken = &self.bytes[self.position..end];
        self.position = end;
        taken
    }

    fn u32s(&mut self, count: usize) -> Vec<u32> {
        self.take(count * 4)
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    }

    fn i32s(&mut self, count: usize) -> Vec<i32> {
        self.u32s(count).into_iter().map(|v| v as i32).collect()
    }

    fn u16s(&mut self, count: usize) -> Vec<u16> {
        self.take(count * 2)
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect()
    }

    fn i64s(&mut self, count: usize) -> Vec<i64> {
        self.take(count * 8)
            .chunks_exact(8)
            .map(|b| i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
            .collect()
    }

    /// `BlockReader::Align`
    fn align(&mut self, alignment: usize) {
        let padding = (alignment - self.position % alignment) % alignment;
        self.take(padding);
    }
}

/// `ReadZone`
fn read_zone(region: &[u8], offset: usize) -> ZoneData {
    let mut reader = Reader {
        bytes: region,
        position: offset,
    };
    let header = reader.i32s(6);
    let (transition_count, type_count, link_count) = (header[0] as usize, header[1] as usize, header[2] as usize);
    let transitions = reader.i64s(transition_count);
    let offsets = reader.i32s(type_count * 2);
    let type_offsets = offsets.chunks_exact(2).map(|o| (o[0], o[1])).collect();
    let links = reader.u16s(link_count);
    let type_map = reader.take(transition_count).to_vec();
    ZoneData {
        transitions,
        type_offsets,
        type_map,
        links,
        final_raw: header[3],
        final_year: header[4],
        final_rule: header[5] as i16,
    }
}

/// `Decompress`
fn decompress() -> TzData {
    let bytes = zstd::bulk::decompress(COMPRESSED, UNCOMPRESSED_SIZE).expect("Failed to decompress the time zone data");
    assert_eq!(
        bytes.len(),
        UNCOMPRESSED_SIZE,
        "Failed to decompress the time zone data"
    );
    let mut reader = Reader {
        bytes: &bytes,
        position: 0,
    };
    let header = reader.u32s(6);
    let [
        zone_count,
        zone_data_count,
        rule_count,
        windows_zone_count,
        pool_size,
        zone_region_size,
    ] = [0, 1, 2, 3, 4, 5].map(|i| header[i] as usize);
    // the zone data comes first, while the block is still aligned for the 64 bit transitions
    let region_start = reader.position;
    reader.take(zone_region_size);
    let region = &bytes[region_start..region_start + zone_region_size];
    let data_offsets = reader.u32s(zone_data_count);
    let name_offsets = reader.u32s(zone_count);
    let rule_values = reader.i32s(rule_count * 11);
    reader.take(windows_zone_count * 3 * 4);
    reader.align(2);
    let data_indexes = reader.u16s(zone_count);
    let pool = reader.take(pool_size);
    let name_at = |offset: u32| {
        let start = offset as usize;
        let end = pool[start..]
            .iter()
            .position(|b| *b == 0)
            .map_or(pool.len(), |n| start + n);
        String::from_utf8_lossy(&pool[start..end]).into_owned()
    };
    let zone_data = data_offsets
        .iter()
        .map(|offset| read_zone(region, *offset as usize))
        .collect();
    let zones = name_offsets
        .iter()
        .zip(&data_indexes)
        .map(|(offset, index)| (name_at(*offset), *index))
        .collect();
    let rules = rule_values
        .chunks_exact(11)
        .map(|v| Rule {
            start_month: v[0] as i8,
            start_day: v[1] as i8,
            start_day_of_week: v[2] as i8,
            start_time: v[3],
            start_time_mode: v[4] as i8,
            end_month: v[5] as i8,
            end_day: v[6] as i8,
            end_day_of_week: v[7] as i8,
            end_time: v[8],
            end_time_mode: v[9] as i8,
            dst_savings: v[10],
        })
        .collect();
    TzData {
        zones,
        zone_data,
        rules,
    }
}

/// `GetTZData`
pub(super) fn tz_data() -> &'static TzData {
    static DATA: OnceLock<TzData> = OnceLock::new();
    DATA.get_or_init(decompress)
}
