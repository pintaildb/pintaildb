//! Bytes that the strings of several vectors point into without a copy of them.

use super::{StringBuffer, Vector};
use crate::types::StringT;
use std::sync::{Arc, Mutex, PoisonError};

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

/// The bytes of some strings, end to end, and where each ends.
pub type TextRun = (Vec<u8>, Vec<usize>);

impl Vector {
    /// Writes the strings of `runs`, one run after another from row `at` on, into a flat VARCHAR/BLOB vector that has
    /// these rows, all of them valid. Long strings point into the bytes of their run, which the vector's string buffer
    /// takes as they are.
    ///
    /// `each` is given how many tasks there are, one for each run, and what does the task of a number: it may do them on
    /// threads. The strings of a task it leaves out are empty.
    pub fn write_text_runs<T>(
        &mut self,
        at: usize,
        runs: Vec<TextRun>,
        each: impl FnOnce(usize, &(dyn Fn(usize) + Sync)) -> T,
    ) -> T {
        let buffer = self.string_buffer();
        let count: usize = runs.iter().map(|(_, ends)| ends.len()).sum();
        let runs: Vec<(Arc<Vec<u8>>, Vec<usize>)> =
            runs.into_iter().map(|(bytes, ends)| (Arc::new(bytes), ends)).collect();
        for (bytes, ends) in &runs {
            // (short strings are in the vector itself)
            let mut start = 0;
            let long = bytes.len() > ends.len() * StringT::INLINE_LENGTH
                || ends
                    .iter()
                    .any(|&end| end.saturating_sub(std::mem::replace(&mut start, end)) > StringT::INLINE_LENGTH);
            if long {
                buffer.adopt_owner(Box::new(Share(Arc::clone(bytes))));
            }
        }
        // SAFETY: every string written is empty, inlined or, if longer, points into the bytes of its run, which this
        // vector's own string buffer keeps alive: it took those of each run that has such a string.
        let mut rest = unsafe { &mut self.string_data_mut()[at..at + count] };
        let mut tasks = Vec::with_capacity(runs.len());
        for (bytes, ends) in runs {
            let (strings, after) = rest.split_at_mut(ends.len());
            rest = after;
            tasks.push(Mutex::new(Some((strings, bytes, ends))));
        }
        each(tasks.len(), &|task| {
            let Some((strings, bytes, ends)) = tasks[task].lock().unwrap_or_else(PoisonError::into_inner).take() else {
                return;
            };
            let mut start = 0;
            for (slot, end) in strings.iter_mut().zip(ends) {
                let text = &bytes[start..end];
                *slot = match bytes[start..].first_chunk::<16>() {
                    // one load for any length
                    Some(first) if text.len() <= StringT::INLINE_LENGTH => StringT::inlined_start(first, text.len()),
                    // SAFETY: `text` is valid for its length, and stays where it is while the buffer has a share of its
                    // bytes, as nothing writes to the `Vec` they share.
                    _ => unsafe { StringT::from_raw_parts(text.as_ptr(), text.len()) },
                };
                start = end;
            }
        })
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

    /// Strings written run by run on threads are read once the runs are gone; a run that is left out has empty ones.
    #[test]
    fn strings_of_runs_outlive_the_runs() {
        let run = |texts: &[&str]| -> TextRun {
            let mut end = 0;
            let ends = texts.iter().map(|text| {
                end += text.len();
                end
            });
            (texts.concat().into_bytes(), ends.collect())
        };
        let runs = [
            vec!["first", "", "a string that is not inlined"],
            vec![],
            vec!["short", "exactly 12 b", "13 characters"],
            vec!["another string that is not inlined", "x"],
        ];
        let mut vector = Vector::new(LogicalType::VARCHAR, 16);
        vector.set_str(0, b"one that was there before");
        let texts = runs.iter().map(|texts| run(texts)).collect();
        vector.write_text_runs(1, texts, |tasks, task| {
            std::thread::scope(|scope| {
                (0..tasks).for_each(|n| {
                    scope.spawn(move || task(n));
                });
            });
        });
        vector.write_text_runs(9, vec![run(&["never written, as its task is left out"])], |_, _| ());
        let moved = vector.clone();
        drop(vector);
        let mut seen = Vec::new();
        moved.each_str(10, |_, text| {
            seen.push(String::from_utf8(text.expect("a string").to_vec()).expect("text"))
        });
        let mut expected = vec!["one that was there before"];
        expected.extend(runs.iter().flatten());
        expected.push("");
        assert_eq!(seen, expected);
    }
}
