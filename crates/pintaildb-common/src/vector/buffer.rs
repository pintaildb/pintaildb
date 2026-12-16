// Ported from cpp-baseline/src/common/types/vector_buffer.cpp @ rust-port-baseline

use crate::types::{NativeType, StringHeap, StringT};
use parking_lot::Mutex;
use std::fmt;
use std::sync::Arc;

// `DataBuffer` relies on u128 words being 16-byte aligned.
const _: () = assert!(align_of::<u128>() == 16);

/// Zero-initialized storage for a flat vector's values, aligned to 16 bytes so it can be viewed
/// as a slice of any [`NativeType`].
#[derive(Clone, Default)]
pub(crate) struct DataBuffer {
    words: Vec<u128>,
    bytes: usize,
}

impl fmt::Debug for DataBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DataBuffer({} bytes)", self.bytes)
    }
}

impl DataBuffer {
    pub(crate) fn zeroed(bytes: usize) -> Self {
        Self {
            words: vec![0; bytes.div_ceil(16)],
            bytes,
        }
    }

    /// `count` values of `T`, value `i` being `value(i)`, written into new memory without zeroing it first: of a
    /// vector whose every row is about to be written (`gather`).
    pub(crate) fn from_fn<T: NativeType>(count: usize, mut value: impl FnMut(usize) -> T) -> Self {
        let bytes = count * size_of::<T>();
        let len = bytes.div_ceil(16);
        let mut words: Vec<u128> = Vec::with_capacity(len);
        let spare = words.spare_capacity_mut();
        // the bytes of the last word past the values are zero, as every other buffer's
        if let Some(last) = spare[..len].last_mut() {
            last.write(0);
        }
        let out = spare.as_mut_ptr().cast::<T>();
        for i in 0..count {
            // SAFETY: the capacity is `len` words, 16-byte aligned, and `count * size_of::<T>()` bytes fit in them;
            // `T` is POD with alignment <= 16 (`NativeType`), so `out + i` is in bounds and aligned for `T`.
            unsafe { out.add(i).write(value(i)) };
        }
        // SAFETY: the words `0..len` are initialized: bytes `0..bytes` by the values just written, and the rest of
        // the last word by the zero written before them.
        unsafe { words.set_len(len) };
        Self { words, bytes }
    }

    pub(crate) fn as_slice<T: NativeType>(&self) -> &[T] {
        let len = self.bytes.checked_div(size_of::<T>()).unwrap_or(0);
        // SAFETY: `words` is 16-byte aligned (align_of::<u128>() == 16 on all supported
        // targets) and holds at least `bytes` initialized bytes. NativeType guarantees T is POD
        // with alignment <= 16 and that every bit pattern written through `as_mut_slice::<T>`
        // or zeroing is a valid T.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<T>(), len) }
    }

    pub(crate) fn as_mut_slice<T: NativeType>(&mut self) -> &mut [T] {
        let len = self.bytes.checked_div(size_of::<T>()).unwrap_or(0);
        // SAFETY: as for `as_slice`; `&mut self` guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<T>(), len) }
    }

    /// Bytes `from..from + bytes` as a buffer of their own, copied by whole words with no zeroing first, when `from`
    /// starts a word; `None` otherwise.
    pub(crate) fn range(&self, from: usize, bytes: usize) -> Option<Self> {
        if !from.is_multiple_of(16) || from + bytes > self.bytes {
            return None;
        }
        let first = from / 16;
        let words = self.words.get(first..first + bytes.div_ceil(16))?.to_vec();
        Some(Self { words, bytes })
    }

    /// Grows to `bytes`, zero-filling the new space.
    pub(crate) fn grow(&mut self, bytes: usize) {
        if bytes > self.bytes {
            self.words.resize(bytes.div_ceil(16), 0);
            self.bytes = bytes;
        }
    }
}

/// Owns the bytes of a vector's non-inlined strings (`VectorStringBuffer`). Strings copied from
/// other vectors without copying their bytes keep those vectors' buffers alive through
/// `keep_alive` (`StringVector::AddHeapReference`).
#[derive(Debug, Default)]
pub struct StringBuffer {
    heap: StringHeap,
    keep_alive: Mutex<Vec<Arc<StringBuffer>>>,
}

impl StringBuffer {
    /// A buffer that keeps all of `buffers` alive.
    pub(crate) fn of_all(mut buffers: Vec<Arc<StringBuffer>>) -> Self {
        buffers.sort_unstable_by_key(Arc::as_ptr);
        buffers.dedup_by(|a, b| Arc::ptr_eq(a, b));
        Self {
            heap: StringHeap::default(),
            keep_alive: Mutex::new(buffers),
        }
    }

    /// Bytes its strings took so far, for memory accounting.
    pub fn allocated(&self) -> usize {
        self.heap.allocated()
    }

    /// Copies `bytes` into this buffer. The result stays readable while the buffer is alive.
    pub fn add(&self, bytes: &[u8]) -> StringT {
        self.heap.add(bytes)
    }

    /// [`Self::add`] of each of `strings`.
    pub fn add_all<'a>(&self, strings: impl IntoIterator<Item = &'a [u8]>) -> Vec<StringT> {
        self.heap.add_all(strings)
    }

    /// The buffer with its lock held, to add strings one after another ([`StringHeap::writer`]).
    pub(crate) fn writer(&self) -> crate::types::StringHeapWriter<'_> {
        self.heap.writer()
    }

    /// Takes `bytes` into this buffer without copying them ([`StringHeap::adopt`]).
    pub fn adopt(&self, bytes: Vec<u8>) -> *const u8 {
        self.heap.adopt(bytes)
    }

    /// Keeps `owner` alive with this buffer without copying its bytes ([`StringHeap::adopt_owner`]).
    pub fn adopt_owner(&self, owner: crate::types::ByteOwner) -> *const u8 {
        self.heap.adopt_owner(owner)
    }

    /// The bytes this buffer took without copying them, where it has no others of its own
    /// ([`StringHeap::only_adopted`]).
    pub fn only_adopted(&self) -> Option<&[u8]> {
        self.heap.only_adopted()
    }

    /// Keeps `other` alive as long as this buffer, so strings pointing into it stay valid.
    pub(crate) fn add_reference(&self, other: &Arc<StringBuffer>) {
        // A buffer referencing itself would be a reference cycle (a leak).
        if std::ptr::eq(self, Arc::as_ptr(other)) {
            return;
        }
        let mut refs = self.keep_alive.lock();
        if !refs.iter().any(|r| Arc::ptr_eq(r, other)) {
            refs.push(other.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DataBuffer;

    #[test]
    fn a_buffer_from_values_holds_them_and_zeroes_the_rest() {
        for count in [0usize, 1, 2, 3, 5, 16, 17] {
            let buffer = DataBuffer::from_fn::<i32>(count, |i| i as i32 * 3 - 7);
            let values: Vec<i32> = (0..count).map(|i| i as i32 * 3 - 7).collect();
            assert_eq!(buffer.as_slice::<i32>(), values.as_slice());
            // the bytes of the last word past the values read as zero, as a zeroed buffer's
            let mut grown = buffer.clone();
            grown.grow(count.div_ceil(4) * 16);
            assert!(grown.as_slice::<i32>()[count..].iter().all(|&v| v == 0));
        }
        let wide = DataBuffer::from_fn::<u128>(3, |i| u128::MAX - i as u128);
        assert_eq!(wide.as_slice::<u128>(), &[u128::MAX, u128::MAX - 1, u128::MAX - 2]);
    }
}
