//! Bytes that the strings of several vectors point into without a copy of them.

use super::{StringBuffer, Vector};
use crate::types::StringT;
use std::sync::Arc;

/// The bytes of many strings, which every vector that has some of them keeps alive ([`Vector::write_shared_strs`]).
#[derive(Debug, Clone)]
pub struct SharedStrs {
    bytes: Arc<Vec<u8>>,
    /// keeps `bytes` alive for the vectors
    buffer: Arc<StringBuffer>,
}

/// A share of the bytes of a [`SharedStrs`], as its buffer keeps it.
struct Share(Arc<Vec<u8>>);

impl AsRef<[u8]> for Share {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// A string that goes into a vector.
#[derive(Debug, Clone, Copy)]
pub enum SharedStr {
    Null,
    /// the first bytes of the array, as many as given, at most 12
    Short([u8; 12], usize),
    /// `len` of the shared bytes from `start` on, which begin with `prefix`: given here, so that making the string reads
    /// none of them
    At {
        start: usize,
        len: usize,
        prefix: [u8; 4],
    },
}

impl SharedStrs {
    pub fn new(bytes: Vec<u8>) -> Self {
        let bytes = Arc::new(bytes);
        let buffer = StringBuffer::default();
        buffer.adopt_owner(Box::new(Share(Arc::clone(&bytes))));
        Self {
            bytes,
            buffer: Arc::new(buffer),
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl Vector {
    /// Writes rows `0..rows` of a flat VARCHAR/BLOB vector whose rows are all valid, as [`Self::write_strs`], the long
    /// strings pointing into `from`, which the vector keeps alive as a whole.
    pub fn write_shared_strs(&mut self, from: &SharedStrs, rows: usize, mut string: impl FnMut(usize) -> SharedStr) {
        self.keep_buffer_alive(&from.buffer);
        let mut nulls = Vec::new();
        {
            // SAFETY: every string written is inlined or points into the bytes of `from`, whose buffer this vector's
            // own string buffer now keeps alive.
            let strings = unsafe { self.string_data_mut() };
            for (row, slot) in strings[..rows].iter_mut().enumerate() {
                match string(row) {
                    SharedStr::Null => nulls.push(row),
                    SharedStr::Short(bytes, len) => *slot = StringT::inlined(&bytes[..len]),
                    SharedStr::At { start, len, prefix } => {
                        let bytes = &from.bytes[start..][..len];
                        *slot = match len <= StringT::INLINE_LENGTH {
                            true => StringT::inlined(bytes),
                            false => {
                                debug_assert_eq!(bytes[..4], prefix);
                                // SAFETY: `bytes` are valid for `len` bytes, more than an inlined string has, and stay
                                // where they are while `from.buffer` lives, as nothing writes to the `Vec` it shares.
                                unsafe { StringT::with_prefix(bytes.as_ptr(), len, prefix) }
                            }
                        };
                    }
                }
            }
        }
        for row in nulls {
            self.set_null(row, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LogicalType;

    /// Vectors have the strings that point into shared bytes, also once those that made them are gone.
    #[test]
    fn shared_strings_outlive_what_shared_them() {
        let text = b"a first long string, then another one";
        let shared = SharedStrs::new(text.to_vec());
        assert_eq!(shared.bytes(), text);
        let of = |start: usize, len: usize| SharedStr::At {
            start,
            len,
            prefix: text[start..start + 4].try_into().expect("4 bytes"),
        };
        let strings = [
            of(0, 19),
            SharedStr::Null,
            of(21, 16),
            SharedStr::Short(*b"short\0\0\0\0\0\0\0", 5),
            of(2, 5),
        ];
        let mut vectors = [
            Vector::new(LogicalType::VARCHAR, 8),
            Vector::new(LogicalType::VARCHAR, 8),
        ];
        for vector in &mut vectors {
            vector.write_shared_strs(&shared, strings.len(), |row| strings[row]);
        }
        drop(shared);
        let [first, second] = vectors;
        drop(first);
        let moved = std::thread::spawn(move || {
            let mut seen = Vec::new();
            second.each_str(5, |_, text| seen.push(text.map(<[u8]>::to_vec)));
            seen
        });
        let expected: [Option<&[u8]>; 5] = [
            Some(&text[..19]),
            None,
            Some(&text[21..]),
            Some(b"short"),
            Some(&text[2..7]),
        ];
        let seen = moved.join().expect("the strings");
        assert_eq!(seen.iter().map(Option::as_deref).collect::<Vec<_>>(), expected);
    }
}
