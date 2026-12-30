//! How a column's values lie in [`crate::PtColumn::data`]: one element per row, at `data[row]` (or `data[sel[row]]`).
//!
//! | type                                                       | element                                       |
//! |------------------------------------------------------------|-----------------------------------------------|
//! | BOOLEAN                                                    | `uint8_t`, 0 or 1                             |
//! | TINYINT, SMALLINT, INTEGER, BIGINT                         | `int8_t` .. `int64_t`                         |
//! | UTINYINT .. UBIGINT                                        | `uint8_t` .. `uint64_t`                       |
//! | HUGEINT, UHUGEINT                                          | 128-bit integer, native order, 16-byte aligned |
//! | FLOAT, DOUBLE                                              | `float`, `double`                             |
//! | DECIMAL(w, s)                                              | the unscaled value: `int16_t` for w <= 4, `int32_t` for w <= 9, `int64_t` for w <= 18, else 128-bit |
//! | DATE                                                       | `int32_t` days since 1970-01-01               |
//! | TIME, TIME_NS                                              | `int64_t` microseconds (nanoseconds) since midnight |
//! | TIME_TZ                                                    | `uint64_t`: microseconds << 24 \| (offset in seconds + 57599) |
//! | TIMESTAMP_S/MS/(TZ)/NS                                     | `int64_t` seconds, milliseconds, microseconds, nanoseconds since the epoch |
//! | INTERVAL                                                   | [`Interval`]                                   |
//! | UUID                                                       | 128-bit integer with its top bit flipped (so that it sorts as the text does) |
//! | ENUM                                                       | the index of the value: `uint8_t`, `uint16_t` or `uint32_t` by the number of values |
//! | VARCHAR, CHAR, BLOB, BIT, BIGNUM, GEOMETRY, VARIANT        | [`StringT`], see below                         |
//! | LIST, MAP                                                  | [`ListEntry`]: the rows of the child (`vector_child(v, 0)`) |
//! | ARRAY(n)                                                   | none: row `i` is the child's rows `i * n .. (i + 1) * n` |
//! | STRUCT                                                     | none: the members are children `0..`          |
//! | UNION                                                      | none: child 0 is the `uint8_t` tag, the members are children `1..` |
//!
//! A MAP is a LIST of STRUCT(key, value). A row of a STRUCT that is NULL is NULL in each child too.
//!
//! A string ([`StringT`]) is 16 bytes: its length (`uint32_t`), then up to 12 bytes inline if it is that short,
//! else its first 4 bytes and a pointer to all of it. Strings of a host vector are written only through
//! `vector_set_strings`, which copies them into memory the vector owns.

/// `interval_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

/// `list_entry_t`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListEntry {
    pub offset: u64,
    pub length: u64,
}

/// `string_t`, as raw words: `len`, then 12 bytes that are the string (if `len <= 12`) or its first 4 bytes and a
/// pointer to it.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StringT {
    pub len: u32,
    pub prefix: [u8; 4],
    /// the rest of an inlined string, or the pointer
    pub tail: [u8; 8],
}

/// The longest string kept inline.
pub const STRING_INLINE_LENGTH: usize = 12;

impl StringT {
    /// Whether the string is kept inline.
    pub fn is_inlined(&self) -> bool {
        self.len as usize <= STRING_INLINE_LENGTH
    }

    /// The pointer to a string that is not inline.
    pub fn pointer(&self) -> *const u8 {
        // where pointers have 4 bytes, the first 4
        let mut address = [0; size_of::<usize>()];
        address.copy_from_slice(&self.tail[..size_of::<usize>()]);
        usize::from_ne_bytes(address) as *const u8
    }
}

/// The size of an element of each physical layout.
pub const STRING_SIZE: usize = 16;
