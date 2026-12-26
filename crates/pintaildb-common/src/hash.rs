// Ported from cpp-baseline/src/common/types/hash.cpp and common/vector_operations/vector_hash.cpp
// @ rust-port-baseline
//
// Hash values must match the C++ baseline bit for bit: they decide hash-table and partition placement,
// and `hash()` exposes them to SQL.

use crate::types::{Interval, ListEntry, LogicalType, PhysicalType, TimeTz};
use crate::vector::{Vector, VectorType};
use crate::{Error, Result};

/// The hash of a NULL value (`HashOp::NULL_HASH`).
pub const NULL_HASH: u64 = 0xbf58_476d_1ce4_e5b9;
/// The hash of a row of an empty STRUCT.
const EMPTY_STRUCT_HASH: u64 = 0x9e37_79b9_7f4a_7c15;
const MULTIPLIER: u64 = 0xd6e8_feb8_6659_fd93;

/// `MurmurHash64`: a 64-bit finalizer with good avalanche behavior.
#[inline]
pub fn murmur64(mut x: u64) -> u64 {
    x ^= x >> 32;
    x = x.wrapping_mul(MULTIPLIER);
    x ^= x >> 32;
    x = x.wrapping_mul(MULTIPLIER);
    x ^= x >> 32;
    x
}

/// Hashes a byte string (`HashBytes`).
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xe17a_1465 ^ (bytes.len() as u64).wrapping_mul(0xc6a4_a793_5bd1_e995);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        h ^= u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
        h = h.wrapping_mul(MULTIPLIER);
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let block = if bytes.len() >= 8 {
            // the last 8 bytes in one load, shifted past those hashed already, rather than a copy of any length
            let last: [u8; 8] = bytes[bytes.len() - 8..].try_into().expect("8 bytes");
            u64::from_le_bytes(last) >> ((8 - rest.len()) * 8)
        } else {
            let mut block = [0u8; 8];
            block[..rest.len()].copy_from_slice(rest);
            u64::from_le_bytes(block)
        };
        h ^= block;
        h = h.wrapping_mul(MULTIPLIER);
    }
    murmur64(h)
}

/// The hash of an inlined string (`Hash<string_t>`), [`hash_bytes`] of its bytes, from its words with no copy of
/// its length; `None` for a longer string, whose bytes [`hash_bytes`] hashes.
#[inline]
pub fn hash_inlined(string: &crate::types::StringT) -> Option<u64> {
    let (first, rest) = string.inlined_words()?;
    let len = string.len() as u64;
    let mut h: u64 = 0xe17a_1465 ^ len.wrapping_mul(0xc6a4_a793_5bd1_e995);
    if len != 0 {
        h ^= first;
        h = h.wrapping_mul(MULTIPLIER);
    }
    if len > 8 {
        h ^= u64::from(rest);
        h = h.wrapping_mul(MULTIPLIER);
    }
    Some(murmur64(h))
}

/// Mixes the hash of another column into a row hash (`CombineHashScalar`).
#[inline]
pub fn combine_hash_scalar(a: u64, b: u64) -> u64 {
    let a = (a ^ (a >> 32)).wrapping_mul(MULTIPLIER);
    a ^ b
}

/// The C++ baseline's `Hash<T>` for a stored value.
pub trait HashValue: Copy {
    fn hash_value(self) -> u64;
}

macro_rules! hash_via_u32 {
    ($($t:ty),*) => {$(
        impl HashValue for $t {
            /// The generic `Hash<T>`: `MurmurHash32(static_cast<uint32_t>(value))`.
            #[inline]
            fn hash_value(self) -> u64 {
                murmur64(u64::from(self as u32))
            }
        }
    )*};
}
hash_via_u32!(i8, i16, i32, u8, u16, u32);

impl HashValue for bool {
    #[inline]
    fn hash_value(self) -> u64 {
        murmur64(u64::from(self))
    }
}

impl HashValue for i64 {
    #[inline]
    fn hash_value(self) -> u64 {
        murmur64(self as u64)
    }
}

impl HashValue for u64 {
    #[inline]
    fn hash_value(self) -> u64 {
        murmur64(self)
    }
}

impl HashValue for i128 {
    #[inline]
    fn hash_value(self) -> u64 {
        murmur64(self as u64) ^ murmur64((self >> 64) as u64)
    }
}

impl HashValue for u128 {
    #[inline]
    fn hash_value(self) -> u64 {
        murmur64(self as u64) ^ murmur64((self >> 64) as u64)
    }
}

impl HashValue for f32 {
    /// `-0.0` hashes like `0.0`, and every NaN like the canonical quiet NaN, so values that
    /// compare equal hash equally.
    #[inline]
    fn hash_value(self) -> u64 {
        let v = if self == 0.0 {
            0.0
        } else if self.is_nan() {
            f32::NAN
        } else {
            self
        };
        murmur64(u64::from(v.to_bits()))
    }
}

impl HashValue for f64 {
    #[inline]
    fn hash_value(self) -> u64 {
        let v = if self == 0.0 {
            0.0
        } else if self.is_nan() {
            f64::NAN
        } else {
            self
        };
        murmur64(v.to_bits())
    }
}

impl HashValue for Interval {
    /// Hashes the normalized form, so equal intervals (`30 days`, `1 month`) hash equally.
    fn hash_value(self) -> u64 {
        let (months, days, micros) = self.normalize();
        days.hash_value() ^ months.hash_value() ^ micros.hash_value()
    }
}

impl HashValue for TimeTz {
    fn hash_value(self) -> u64 {
        self.0.hash_value()
    }
}

/// Hashes rows `0..count` of `input` into a UBIGINT vector (`VectorOperations::Hash`). NULLs
/// hash to [`NULL_HASH`]. A constant input gives a constant result.
pub fn hash_vector(input: &Vector, count: usize) -> Result<Vector> {
    let mut hashes = Vector::new(LogicalType::UBIGINT, count.max(1));
    if matches!(input.physical_type(), PhysicalType::List | PhysicalType::Array) {
        let values = nested_hashes(input, count, None)?;
        hashes.data_mut::<u64>()[..count].copy_from_slice(&values);
        return Ok(hashes);
    }
    if input.physical_type() == PhysicalType::Struct {
        let mut flat = input.clone();
        flat.flatten(count);
        let children = flat.struct_children();
        let Some((first, rest)) = children.split_first() else {
            hashes.data_mut::<u64>()[0] = EMPTY_STRUCT_HASH;
            hashes.set_constant();
            return Ok(hashes);
        };
        hashes = hash_vector(first, count)?;
        for child in rest {
            combine_hash(&mut hashes, child, count)?;
        }
        return Ok(hashes);
    }
    let constant = input.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    hash_rows(input, &mut hashes.data_mut::<u64>()[..rows], |slot, hash| *slot = hash)?;
    if constant {
        hashes.set_constant();
    }
    Ok(hashes)
}

/// Mixes the hashes of `input` into `hashes` row by row (`VectorOperations::CombineHash`).
pub fn combine_hash(hashes: &mut Vector, input: &Vector, count: usize) -> Result<()> {
    if matches!(input.physical_type(), PhysicalType::List | PhysicalType::Array) {
        hashes.flatten(count);
        let current = hashes.data::<u64>()[..count].to_vec();
        let values = nested_hashes(input, count, Some(&current))?;
        hashes.data_mut::<u64>()[..count].copy_from_slice(&values);
        return Ok(());
    }
    if input.physical_type() == PhysicalType::Struct {
        let mut flat = input.clone();
        flat.flatten(count);
        for child in flat.struct_children() {
            combine_hash(hashes, child, count)?;
        }
        return Ok(());
    }
    if hashes.vector_type() == VectorType::Constant && input.vector_type() == VectorType::Constant {
        let other = row_hashes(input, 1)?[0];
        let h = &mut hashes.data_mut::<u64>()[0];
        *h = combine_hash_scalar(*h, other);
        return Ok(());
    }
    hashes.flatten(count);
    hash_rows(input, &mut hashes.data_mut::<u64>()[..count], |slot, hash| {
        *slot = combine_hash_scalar(*slot, hash);
    })
}

/// Hashes LIST/ARRAY rows (`ListLoopHash`, `ArrayLoopHash`). Without `existing` this is the first
/// hash of the row; with it, the elements are combined into the existing hashes.
///
/// - LIST, first hash: NULL or empty gives [`NULL_HASH`]; otherwise the first element's hash,
///   combined with each following element's.
/// - LIST, combining: every element is combined in; NULL or empty lists change nothing.
/// - ARRAY: elements are combined into 0 (first hash) or the existing hash; a NULL array gives
///   [`NULL_HASH`] (first hash) or changes nothing (combining).
fn nested_hashes(input: &Vector, count: usize, existing: Option<&[u64]>) -> Result<Vec<u64>> {
    let mut flat = input.clone();
    flat.flatten(count);
    let is_list = flat.physical_type() == PhysicalType::List;
    let (child, child_count) = if is_list {
        (flat.list_child(), flat.list_size())
    } else {
        let size = flat.logical_type().array_size().expect("ARRAY has a size") as usize;
        (flat.array_child(), count * size)
    };
    let child_hashes = if child_count > 0 {
        let mut h = hash_vector(child, child_count)?;
        h.flatten(child_count);
        h.data::<u64>()[..child_count].to_vec()
    } else {
        Vec::new()
    };
    let array_size = flat.logical_type().array_size().unwrap_or(0) as usize;
    let mut out = Vec::with_capacity(count);
    for row in 0..count {
        let valid = flat.is_valid(row);
        let range = if is_list {
            let e = flat.data::<ListEntry>()[row];
            e.offset as usize..(e.offset + e.length) as usize
        } else {
            row * array_size..(row + 1) * array_size
        };
        let h = match existing {
            None if !valid || (is_list && range.is_empty()) => NULL_HASH,
            None if is_list => child_hashes[range.clone()]
                .iter()
                .skip(1)
                .fold(child_hashes[range.start], |h, &c| combine_hash_scalar(h, c)),
            None => child_hashes[range].iter().fold(0, |h, &c| combine_hash_scalar(h, c)),
            Some(current) if !valid => current[row],
            Some(current) => child_hashes[range]
                .iter()
                .fold(current[row], |h, &c| combine_hash_scalar(h, c)),
        };
        out.push(h);
    }
    Ok(out)
}

/// The hash of each of the first `rows` rows of a non-nested vector.
fn row_hashes(input: &Vector, rows: usize) -> Result<Vec<u64>> {
    let mut out = vec![0; rows];
    hash_rows(input, &mut out, |slot, hash| *slot = hash)?;
    Ok(out)
}

/// Puts the hash of each of the first `out.len()` rows of a non-nested vector in its place in `out` with `put`: in
/// place of what is there, or combined with it, in the one pass over the rows.
fn hash_rows(input: &Vector, out: &mut [u64], put: impl Fn(&mut u64, u64)) -> Result<()> {
    let rows = out.len();
    if let Some((sel, child, cache)) = input.dictionary_hashes()
        && (cache.get().is_some() || cache.worth_filling(rows))
    {
        let hashes = match cache.get() {
            Some(hashes) => hashes,
            None => {
                let computed = row_hashes(child, cache.rows())?;
                cache.get_or_init(|| computed)
            }
        };
        match sel.indices() {
            Some(indices) => {
                for (slot, &index) in out.iter_mut().zip(&indices[..rows]) {
                    put(slot, hashes[index as usize]);
                }
            }
            None => {
                for (i, slot) in out.iter_mut().enumerate() {
                    put(slot, hashes[sel.get(i)]);
                }
            }
        }
        return Ok(());
    }
    let u = input.to_unified(rows);
    macro_rules! hash_values {
        ($t:ty) => {{
            let data = u.data::<$t>();
            // without NULLs, the values or their indices read as slices, not each row through the selection
            if u.validity.all_valid() {
                match (&u.sel, u.sel.indices()) {
                    (crate::vector::SelectionVector::Identity, _) => {
                        for (slot, value) in out.iter_mut().zip(&data[..rows]) {
                            put(slot, value.hash_value());
                        }
                        return Ok(());
                    }
                    (_, Some(indices)) => {
                        for (slot, &index) in out.iter_mut().zip(&indices[..rows]) {
                            put(slot, data[index as usize].hash_value());
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
            for (i, slot) in out.iter_mut().enumerate() {
                let idx = u.sel.get(i);
                let hash = if u.validity.is_valid(idx) {
                    data[idx].hash_value()
                } else {
                    NULL_HASH
                };
                put(slot, hash);
            }
        }};
    }
    match input.physical_type() {
        PhysicalType::Bool => hash_values!(bool),
        PhysicalType::Int8 => hash_values!(i8),
        PhysicalType::Int16 => hash_values!(i16),
        PhysicalType::Int32 => hash_values!(i32),
        PhysicalType::Int64 => hash_values!(i64),
        PhysicalType::Int128 => hash_values!(i128),
        PhysicalType::UInt8 => hash_values!(u8),
        PhysicalType::UInt16 => hash_values!(u16),
        PhysicalType::UInt32 => hash_values!(u32),
        PhysicalType::UInt64 => hash_values!(u64),
        PhysicalType::UInt128 => hash_values!(u128),
        PhysicalType::Float => hash_values!(f32),
        PhysicalType::Double => hash_values!(f64),
        PhysicalType::Interval => hash_values!(Interval),
        PhysicalType::Varchar => {
            // a window's strings, then the bytes of those not inlined, are asked for before any is hashed, so that
            // their reads from memory overlap: rows of a join's build side are anywhere in it. Strings read one after
            // another need no asking, only the bytes they point to.
            const WINDOW: usize = 32;
            let strings = u.data::<crate::types::StringT>();
            let in_order = matches!(u.sel, crate::vector::SelectionVector::Identity);
            for (n, window) in out.chunks_mut(WINDOW).enumerate() {
                let start = n * WINDOW;
                let end = start + window.len();
                if !in_order {
                    for i in start..end {
                        crate::prefetch(&strings[u.sel.get(i)]);
                    }
                }
                for i in start..end {
                    let string = &strings[u.sel.get(i)];
                    if !string.is_inlined() && u.is_valid(i) {
                        // SAFETY: the format keeps the vector's string buffer alive, and only the address is taken
                        crate::prefetch(unsafe { string.as_bytes() });
                    }
                }
                for (i, slot) in (start..end).zip(window) {
                    let hash = if u.is_valid(i) {
                        hash_inlined(&strings[u.sel.get(i)]).unwrap_or_else(|| hash_bytes(u.str_at(i)))
                    } else {
                        NULL_HASH
                    };
                    put(slot, hash);
                }
            }
        }
        other => {
            return Err(Error::not_implemented(format!(
                "hashing {other} vectors ({}) is not supported yet",
                input.logical_type()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Date;
    use crate::value::Value;

    /// `HashBytes` as written, its last bytes copied into a zeroed word.
    fn hash_bytes_copied(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xe17a_1465 ^ (bytes.len() as u64).wrapping_mul(0xc6a4_a793_5bd1_e995);
        for chunk in bytes.chunks(8) {
            let mut block = [0u8; 8];
            block[..chunk.len()].copy_from_slice(chunk);
            h ^= u64::from_le_bytes(block);
            h = h.wrapping_mul(MULTIPLIER);
        }
        murmur64(h)
    }

    /// The last bytes of a string read in one load, and an inlined string hashed from its words, hash as the bytes
    /// copied do, whatever the length; a longer string has no hash of its words.
    #[test]
    fn strings_hash_as_their_bytes() {
        let source: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(37).wrapping_add(11)).collect();
        for len in 0..=40 {
            for start in [0, 3] {
                let bytes = &source[start..(start + len).min(source.len())];
                let expected = hash_bytes_copied(bytes);
                assert_eq!(hash_bytes(bytes), expected, "{} bytes", bytes.len());
                // SAFETY: `bytes` outlives the string
                let string = unsafe { crate::types::StringT::from_raw_parts(bytes.as_ptr(), bytes.len()) };
                match bytes.len() <= crate::types::StringT::INLINE_LENGTH {
                    true => assert_eq!(hash_inlined(&string), Some(expected), "{} bytes inlined", bytes.len()),
                    false => assert_eq!(hash_inlined(&string), None),
                }
            }
        }
    }

    /// Expected values come from `SELECT hash(x)` in the C++ baseline.
    #[test]
    fn scalar_hashes_match_pintaildb() {
        assert_eq!(42i32.hash_value(), 7_199_933_130_570_745_587);
        assert_eq!(42i64.hash_value(), 7_199_933_130_570_745_587);
        assert_eq!((-1i8).hash_value(), 4_739_667_815_145_166_545);
        assert_eq!(true.hash_value(), 4_717_996_019_076_358_352);
        assert_eq!(hash_bytes(b"hello"), 8_628_213_525_773_890_682);
        assert_eq!(hash_bytes(b""), 5_104_928_228_550_385_088);
        assert_eq!(hash_bytes(b"exactly12chr"), 11_925_296_942_996_445_559);
        assert_eq!(hash_bytes(b"a longer string value!"), 10_220_128_699_376_362_924);
        assert_eq!(1.5f64.hash_value(), 1_706_605_666_616_485_939);
        assert_eq!((-0.0f64).hash_value(), 0);
        assert_eq!(0.0f64.hash_value(), 0);
        assert_eq!(1.5f32.hash_value(), 877_323_241_837_685_928);
        assert_eq!(42i128.hash_value(), 7_199_933_130_570_745_587);
        assert_eq!((-42i128).hash_value(), 10_453_212_082_686_659_020);
        assert_eq!(42u128.hash_value(), 7_199_933_130_570_745_587);
        assert_eq!(Interval::new(0, 1, 0).hash_value(), 4_717_996_019_076_358_352);
        assert_eq!(
            Interval::new(0, 0, 24 * 3_600_000_000).hash_value(),
            4_717_996_019_076_358_352
        );
        assert_eq!(Date(8035).0.hash_value(), 10_463_151_129_187_366_419);
        assert_eq!(42u64.hash_value(), 7_199_933_130_570_745_587);
        assert_eq!(f64::NAN.hash_value(), (-f64::NAN).hash_value());
        assert_eq!(NULL_HASH, 13_787_848_793_156_543_929);
        let tz = TimeTz::new(crate::types::Time::from_hms(10, 11, 12, 0), 5 * 3600 + 30 * 60);
        assert_eq!(tz.hash_value(), 4_612_889_634_841_790_229);
    }

    #[test]
    fn vector_hashes() {
        let mut v = Vector::new(LogicalType::INTEGER, 3);
        v.set_value(0, &Value::integer(42)).unwrap();
        v.set_null(1, true);
        v.set_value(2, &Value::integer(42)).unwrap();
        let h = hash_vector(&v, 3).unwrap();
        assert_eq!(
            h.data::<u64>()[..3],
            [7_199_933_130_570_745_587, NULL_HASH, 7_199_933_130_570_745_587]
        );

        // hash(42::INTEGER, 'hello') in the C++ baseline.
        let mut combined = Vector::constant(&Value::integer(42));
        combined = hash_vector(&combined, 1).unwrap();
        combine_hash(&mut combined, &Vector::constant(&Value::varchar("hello")), 1).unwrap();
        assert_eq!(combined.vector_type(), VectorType::Constant);
        assert_eq!(combined.data::<u64>()[0], 17_001_236_256_828_606_196);

        // A flat column combined with a constant one.
        let mut flat = hash_vector(&v, 3).unwrap();
        combine_hash(&mut flat, &Vector::constant(&Value::varchar("hello")), 3).unwrap();
        assert_eq!(flat.data::<u64>()[0], 17_001_236_256_828_606_196);
    }

    #[test]
    fn cached_dictionary_hashes_match() {
        let words = [
            "a string longer than twelve bytes",
            "short",
            "",
            "another long string, not inlined",
        ];
        let mut child = Vector::new(LogicalType::VARCHAR, 5);
        for (i, word) in words.iter().enumerate() {
            child.set_value(i, &Value::varchar(*word)).unwrap();
        }
        child.set_null(4, true);
        let sel = crate::vector::SelectionVector::from_vec(vec![3, 0, 4, 0, 2, 1]);
        let mut plain = child.clone();
        plain.slice(&sel, 6);
        let expected = hash_vector(&plain, 6).unwrap().data::<u64>()[..6].to_vec();
        let cache = crate::vector::DictionaryHashes::new(5);
        let mut cached = plain.clone();
        cached.set_dictionary_hashes(cache.clone());
        // the first rows asked for are fewer than half the child's: hashed without the cache
        let first = hash_vector(&cached.range(0, 1), 1).unwrap();
        assert_eq!(first.data::<u64>()[0], expected[0]);
        assert!(cache.get().is_none());
        for _ in 0..2 {
            assert_eq!(hash_vector(&cached, 6).unwrap().data::<u64>()[..6], expected[..]);
            assert!(cache.get().is_some());
        }
        // a slice keeps the cache
        let mut sliced = cached.clone();
        sliced.slice(&crate::vector::SelectionVector::from_vec(vec![2, 5]), 2);
        assert!(sliced.dictionary_hashes().is_some());
        let mut hashes = hash_vector(&Vector::constant(&Value::integer(7)), 2).unwrap();
        combine_hash(&mut hashes, &sliced, 2).unwrap();
        let mut plain_hashes = hash_vector(&Vector::constant(&Value::integer(7)), 2).unwrap();
        let mut plain_sliced = plain.clone();
        plain_sliced.flatten(6);
        plain_sliced.slice(&crate::vector::SelectionVector::from_vec(vec![2, 5]), 2);
        combine_hash(&mut plain_hashes, &plain_sliced, 2).unwrap();
        assert_eq!(hashes.data::<u64>()[..2], plain_hashes.data::<u64>()[..2]);
    }

    #[test]
    fn functions_are_worked_out_by_entry_only_where_entries_repeat() {
        use crate::vector::DictionaryHashes;
        // each of 1000 entries for one row: never, however many rows have been asked for
        let distinct = DictionaryHashes::with_uses(1000, 1000);
        assert!((0..10).all(|_| !distinct.worth_deriving(200)));
        // for two rows, or not known for how many: once half as many rows are asked for as there are entries
        for repeated in [DictionaryHashes::with_uses(1000, 2000), DictionaryHashes::new(1000)] {
            assert!(!repeated.worth_deriving(200));
            assert!(!repeated.worth_deriving(200));
            assert!(repeated.worth_deriving(200));
        }
    }

    #[test]
    fn struct_hash_combines_children() {
        let s = Value::struct_value(vec![
            ("a".into(), Value::integer(42)),
            ("b".into(), Value::varchar("hello")),
        ]);
        let v = Vector::constant(&s);
        let h = hash_vector(&v, 1).unwrap();
        assert_eq!(h.get_value(0), Value::ubigint(17_001_236_256_828_606_196));
    }

    #[test]
    fn list_and_array_hashes_match_pintaildb() {
        let int_list = |v: &[Option<i32>]| {
            Value::list(
                LogicalType::INTEGER,
                v.iter()
                    .map(|x| x.map_or(Value::null(LogicalType::INTEGER), Value::integer))
                    .collect(),
            )
            .unwrap()
        };
        let first = |v: &Value| hash_vector(&Vector::constant(v), 1).unwrap().get_value(0);
        let h = |x: u64| Value::ubigint(x);
        assert_eq!(
            first(&int_list(&[Some(1), Some(2), Some(3)])),
            h(12_722_334_483_198_565_868)
        );
        assert_eq!(first(&int_list(&[])), h(NULL_HASH));
        assert_eq!(
            first(&Value::null(LogicalType::list(LogicalType::INTEGER))),
            h(NULL_HASH)
        );
        assert_eq!(first(&int_list(&[None])), h(NULL_HASH));
        let strings = Value::list(LogicalType::VARCHAR, vec![Value::varchar("a"), Value::varchar("b")]).unwrap();
        assert_eq!(first(&strings), h(9_526_344_952_663_840_354));
        let nested = Value::list(
            LogicalType::list(LogicalType::INTEGER),
            vec![int_list(&[Some(1)]), int_list(&[Some(2), Some(3)])],
        )
        .unwrap();
        assert_eq!(first(&nested), h(3_168_151_700_479_660_323));
        let arr_ty = LogicalType::array(LogicalType::INTEGER, 2);
        let arr = Value::new(
            arr_ty.clone(),
            crate::value::ValueData::List(vec![Value::integer(1), Value::integer(2)]),
        )
        .unwrap();
        assert_eq!(first(&arr), h(6_530_802_887_144_669_425));
        assert_eq!(first(&Value::null(arr_ty.clone())), h(NULL_HASH));
        let map = Value::new(
            LogicalType::map(LogicalType::VARCHAR, LogicalType::INTEGER),
            crate::value::ValueData::List(vec![Value::struct_value(vec![
                ("key".into(), Value::varchar("k")),
                ("value".into(), Value::integer(1)),
            ])]),
        )
        .unwrap();
        assert_eq!(first(&map), h(18_278_746_375_224_283_290));
        let s = Value::struct_value(vec![("a".into(), int_list(&[Some(1), Some(2)]))]);
        assert_eq!(first(&s), h(6_530_802_887_144_669_425));

        // hash(42, x): combining into an existing hash.
        let combined = |v: &Value| {
            let mut hashes = hash_vector(&Vector::constant(&Value::integer(42)), 1).unwrap();
            combine_hash(&mut hashes, &Vector::constant(v), 1).unwrap();
            hashes.get_value(0)
        };
        assert_eq!(combined(&int_list(&[Some(1), Some(2)])), h(2_330_544_478_907_178_959));
        assert_eq!(combined(&int_list(&[])), h(7_199_933_130_570_745_587));
        assert_eq!(combined(&arr), h(2_330_544_478_907_178_959));
        assert_eq!(combined(&Value::null(arr_ty)), h(7_199_933_130_570_745_587));
    }
}
