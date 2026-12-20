// Ported from cpp-baseline/src/common/types/vector_buffer.cpp @ rust-port-baseline

use crate::types::{NativeType, StringHeap, StringT};
use parking_lot::Mutex;
use std::fmt;
use std::mem::MaybeUninit;
use std::sync::Arc;

// `DataBuffer` relies on u128 words being 16-byte aligned.
const _: () = assert!(align_of::<u128>() == 16);

/// What a zeroed buffer that nothing has written yet reads: the widest values of a standard vector.
static ZEROS: [u128; 2048] = [0; 2048];

/// Zero-initialized storage for a flat vector's values, aligned to 16 bytes so it can be viewed
/// as a slice of any [`NativeType`]. It takes memory when it is first written, so that values which fill it
/// ([`Self::overwrite`]) are written into new memory that nothing zeroed before them. Its words may be those of a larger buffer it is a [`Self::range`] of, read where
/// they are: they are copied, its own only, before anything writes to them.
pub(crate) struct DataBuffer {
    words: Words,
    /// the first word of the bytes, every slice of them is made from: the `as_mut_ptr` of [`Words::Own`]'s vector,
    /// taken again whenever the vector is made or moves, a word of the [`Words::Of`] buffer's, or [`ZEROS`], which
    /// nothing writes
    start: *mut u128,
    bytes: usize,
}

/// The words of a [`DataBuffer`].
enum Words {
    /// its own, `bytes.div_ceil(16)` of them at least
    Own(Vec<u128>),
    /// none yet: it reads as zeros, those of [`ZEROS`], which has at least its bytes
    Zeros,
    /// those of a buffer with its own words, which nothing writes while this one holds it, from the word given on
    Of(Arc<DataBuffer>, usize),
}

// SAFETY: `start` points into the vector the buffer owns, into `ZEROS`, which is never written (`as_mut_slice` gives
// the buffer words of its own first), or into the words of the `Arc<DataBuffer>` it holds, which
// nothing writes while it is shared (writing takes `&mut`, which `Arc::make_mut` gets only by copying a shared
// buffer); so the buffer is as safe to send and share as the `Vec<u128>` and `Arc<DataBuffer>` it holds.
unsafe impl Send for DataBuffer {}
// SAFETY: as for `Send`: shared, the buffer is only read.
unsafe impl Sync for DataBuffer {}

impl Clone for DataBuffer {
    fn clone(&self) -> Self {
        match &self.words {
            Words::Own(words) => Self::own(words.clone(), self.bytes),
            Words::Zeros => Self::zeroed(self.bytes),
            Words::Of(whole, first) => Self {
                words: Words::Of(Arc::clone(whole), *first),
                start: self.start,
                bytes: self.bytes,
            },
        }
    }
}

impl Default for DataBuffer {
    fn default() -> Self {
        Self::own(Vec::new(), 0)
    }
}

impl fmt::Debug for DataBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DataBuffer({} bytes)", self.bytes)
    }
}

impl DataBuffer {
    /// A buffer of `words`, which hold at least `bytes` initialized bytes.
    fn own(mut words: Vec<u128>, bytes: usize) -> Self {
        debug_assert!(words.len() * 16 >= bytes);
        Self {
            start: words.as_mut_ptr(),
            words: Words::Own(words),
            bytes,
        }
    }

    pub(crate) fn zeroed(bytes: usize) -> Self {
        if bytes == 0 || bytes > size_of_val(&ZEROS) {
            return Self::own(vec![0; bytes.div_ceil(16)], bytes);
        }
        Self {
            words: Words::Zeros,
            start: ZEROS.as_ptr().cast_mut(),
            bytes,
        }
    }

    /// Writes the first `count` values of `T`, those `write` puts into the [`Slots`] it is given, in order. Where it
    /// puts fewer, or fails, the values it left out are as they were; memory is zeroed for those only.
    #[inline(always)]
    pub(crate) fn overwrite<T: NativeType, E>(
        &mut self,
        count: usize,
        write: impl FnOnce(&mut Slots<'_, T>) -> Result<(), E>,
    ) -> Result<(), E> {
        let fits = self.bytes / size_of::<T>();
        assert!(count <= fits, "{count} values in a buffer for {fits}");
        if !matches!(self.words, Words::Zeros) {
            let values = &mut self.as_mut_slice::<T>()[..count];
            // SAFETY: a `MaybeUninit<T>` has the layout of a `T`, and `Slots` only ever writes values to them, so the
            // buffer's words stay initialized.
            let values = unsafe { &mut *(std::ptr::from_mut(values) as *mut [MaybeUninit<T>]) };
            return write(&mut Slots { values, put: 0 });
        }
        let len = self.bytes.div_ceil(16);
        let mut words: Vec<u128> = Vec::with_capacity(len);
        let out = words.spare_capacity_mut().as_mut_ptr();
        // SAFETY: the capacity is `len` words, 16-byte aligned, which hold `self.bytes` bytes and so `count` values of
        // `T`, whose alignment is 16 at most (`NativeType`); nothing else refers to them while the slice does.
        let values = unsafe { std::slice::from_raw_parts_mut(out.cast::<MaybeUninit<T>>(), count) };
        let mut slots = Slots { values, put: 0 };
        // (on an error the new memory goes, and the buffer reads as zeros still)
        write(&mut slots)?;
        let written = slots.put * size_of::<T>();
        // SAFETY: `written <= self.bytes <= len * 16`: the bytes zeroed are within the capacity. With them all `len`
        // words are initialized, the bytes before them being those of the values that were put.
        unsafe {
            std::ptr::write_bytes(out.cast::<u8>().add(written), 0, len * 16 - written);
            words.set_len(len);
        }
        *self = Self::own(words, self.bytes);
        Ok(())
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
        Self::own(words, bytes)
    }

    pub(crate) fn as_slice<T: NativeType>(&self) -> &[T] {
        let len = self.bytes.checked_div(size_of::<T>()).unwrap_or(0);
        // SAFETY: `start` is 16-byte aligned (align_of::<u128>() == 16 on all supported targets) and at least
        // `bytes` initialized bytes follow it: of the vector this buffer owns, or of its whole buffer's, past the
        // word it starts at (`range` checks they are within). Nothing writes them while `&self` borrows this buffer,
        // or while a range holds the whole one. NativeType guarantees T is POD with alignment <= 16 and that every
        // bit pattern written through `as_mut_slice::<T>` or zeroing is a valid T.
        unsafe { std::slice::from_raw_parts(self.start.cast_const().cast::<T>(), len) }
    }

    pub(crate) fn as_mut_slice<T: NativeType>(&mut self) -> &mut [T] {
        let len = self.bytes.checked_div(size_of::<T>()).unwrap_or(0);
        self.unshare();
        // SAFETY: as for `as_slice`; the words are this buffer's own vector's, which `start` was taken from with
        // `as_mut_ptr`, and `&mut self` guarantees exclusive access to them.
        unsafe { std::slice::from_raw_parts_mut(self.start.cast::<T>(), len) }
    }

    /// Makes the words this buffer's own: those of a range copied, with the bytes of the last one past the values
    /// zero, as every other buffer's; new ones, zeroed, if it has none yet.
    fn unshare(&mut self) {
        if let Words::Zeros = self.words {
            *self = Self::own(vec![0; self.bytes.div_ceil(16)], self.bytes);
        } else if let Words::Of(..) = self.words {
            let mut words = self.as_slice::<u128>().to_vec();
            let tail = self.bytes % 16;
            if tail != 0 {
                let mut last = [0u8; 16];
                last[..tail].copy_from_slice(&self.as_slice::<u8>()[self.bytes - tail..]);
                words.push(u128::from_ne_bytes(last));
            }
            *self = Self::own(words, self.bytes);
        }
    }

    /// Bytes `from..from + bytes` of `this` as a buffer that reads them where they are, with no copy, when `from`
    /// starts a word; `None` otherwise. They are copied once something writes to it ([`Self::as_mut_slice`]), and
    /// `this`, shared, is copied before anything writes to it.
    pub(crate) fn range(this: &Arc<Self>, from: usize, bytes: usize) -> Option<Self> {
        if !from.is_multiple_of(16) || from + bytes > this.bytes {
            return None;
        }
        let (whole, first) = match &this.words {
            Words::Own(_) | Words::Zeros => (Arc::clone(this), from / 16),
            Words::Of(whole, first) => (Arc::clone(whole), first + from / 16),
        };
        // SAFETY: the word `first` is within the whole buffer's words: `from + bytes` bytes are within `this`, whose
        // own are within the whole buffer's from the word it starts at.
        let start = unsafe { whole.start.add(first) };
        Some(Self {
            words: Words::Of(whole, first),
            start,
            bytes,
        })
    }

    /// All of `this` as [`Self::range`] gives a part of it: where the bytes are is in the buffer returned, not behind
    /// a pointer.
    pub(crate) fn view(this: &Arc<Self>) -> Self {
        Self::range(this, 0, this.bytes).expect("a buffer is within itself")
    }

    /// Makes room for `bytes` in all, for [`Self::append_with`].
    pub(crate) fn reserve(&mut self, bytes: usize) {
        self.unshare();
        if let Words::Own(words) = &mut self.words {
            words.reserve_exact(bytes.div_ceil(16).saturating_sub(words.len()));
            self.start = words.as_mut_ptr();
        }
    }

    /// Whether `bytes` in all fit without new memory.
    pub(crate) fn has_room(&self, bytes: usize) -> bool {
        matches!(&self.words, Words::Own(words) if words.capacity() >= bytes.div_ceil(16))
    }

    /// Adds `count` values of `T` after those there, value `i` of them being `value(i)`: written into the room past
    /// them without zeroing it first. The bytes are part of the buffer only once all are written.
    pub(crate) fn append_with<T: NativeType>(&mut self, count: usize, mut value: impl FnMut(usize) -> T) {
        // SAFETY: each value `0..count` is written, in place and once.
        unsafe {
            self.append_raw::<T>(count, |out| {
                for i in 0..count {
                    out.add(i).write(value(i));
                }
            });
        }
    }

    /// [`Self::append_with`] of the values of a slice.
    pub(crate) fn append_slice<T: NativeType>(&mut self, values: &[T]) {
        // SAFETY: all `values.len()` values are written; they are borrowed, so not in the memory this buffer, which is
        // borrowed mutably, owns.
        unsafe {
            self.append_raw::<T>(values.len(), |out| {
                std::ptr::copy_nonoverlapping(values.as_ptr(), out, values.len());
            });
        }
    }

    /// # Safety
    /// `write` initializes the `count` values from the pointer it is given on, and writes nothing else.
    unsafe fn append_raw<T: NativeType>(&mut self, count: usize, write: impl FnOnce(*mut T)) {
        let bytes = self.bytes + count * size_of::<T>();
        assert!(self.bytes.is_multiple_of(size_of::<T>()), "values of another size");
        self.reserve(bytes);
        let Words::Own(words) = &mut self.words else {
            unreachable!("made its own by `reserve`");
        };
        let (had, len) = (self.bytes.div_ceil(16), bytes.div_ceil(16));
        words.truncate(had);
        // the bytes of the last word past the values are zero, as every other buffer's; a word that had values has
        // them zero already
        if len > had {
            words.spare_capacity_mut()[len - had - 1].write(0);
        }
        // SAFETY: the capacity is at least `len` words (`reserve`), so `count` values from byte `self.bytes` on are in
        // bounds, and aligned for `T`: the words are 16-byte aligned, and `self.bytes` is a multiple of its size,
        // which its alignment divides. The words `0..len` are then initialized: those before `had` were, the values
        // are by `write`, as the caller promises, and the rest of the last word is zero.
        unsafe {
            write(words.as_mut_ptr().cast::<T>().add(self.bytes / size_of::<T>()));
            words.set_len(len);
        }
        self.start = words.as_mut_ptr();
        self.bytes = bytes;
    }

    /// Grows to `bytes`, zero-filling the new space.
    pub(crate) fn grow(&mut self, bytes: usize) {
        if bytes > self.bytes {
            if let Words::Zeros = self.words {
                *self = Self::zeroed(bytes);
                return;
            }
            self.unshare();
            if let Words::Own(words) = &mut self.words {
                words.resize(bytes.div_ceil(16), 0);
                self.start = words.as_mut_ptr();
            }
            self.bytes = bytes;
        }
    }
}

/// The places of the values [`DataBuffer::overwrite`] writes, filled one after another: what they held is not read,
/// as it may be memory that was never written.
pub(crate) struct Slots<'a, T> {
    values: &'a mut [MaybeUninit<T>],
    /// how many have their value
    put: usize,
}

impl<T: NativeType> Slots<'_, T> {
    /// Puts the next `count` values, value `i` of them being `value(i)`. After an error none of them counts as put.
    #[inline(always)]
    pub(crate) fn put<E>(&mut self, count: usize, mut value: impl FnMut(usize) -> Result<T, E>) -> Result<(), E> {
        for (i, slot) in self.values[self.put..][..count].iter_mut().enumerate() {
            slot.write(value(i)?);
        }
        self.put += count;
        Ok(())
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
    use std::sync::Arc;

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

    /// A zeroed buffer has no memory of its own until it is written, reads as zeros until then, and what is put into it
    /// is followed by zeros, or by the values that were there.
    #[test]
    fn a_zeroed_buffer_takes_memory_when_written() {
        let zeros = DataBuffer::zeroed(10 * 4);
        assert!(std::ptr::eq(zeros.start, super::ZEROS.as_ptr()));
        assert_eq!(zeros.as_slice::<i32>(), &[0; 10]);
        let mut written = zeros.clone();
        written.as_mut_slice::<i32>()[9] = 7;
        assert_eq!(written.as_slice::<i32>()[8..], [0, 7]);
        assert_eq!(zeros.as_slice::<i32>(), &[0; 10]);
        let put = |buffer: &mut DataBuffer, fails: bool| {
            buffer.overwrite::<i32, ()>(5, |slots| {
                slots.put(2, |i| Ok(i as i32 + 1))?;
                slots.put(1, |_| if fails { Err(()) } else { Ok(3) })
            })
        };
        let mut filled = zeros.clone();
        assert_eq!(put(&mut filled, true), Err(()));
        assert_eq!(filled.as_slice::<i32>(), &[0; 10]);
        assert_eq!(put(&mut filled, false), Ok(()));
        assert_eq!(filled.as_slice::<i32>(), &[1, 2, 3, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(put(&mut written, false), Ok(()));
        assert_eq!(written.as_slice::<i32>(), &[1, 2, 3, 0, 0, 0, 0, 0, 0, 7]);
        // grown, appended to and read in part
        let mut grown = zeros.clone();
        grown.grow(12 * 4);
        assert_eq!(grown.as_slice::<i32>(), &[0; 12]);
        grown.append_slice::<i32>(&[5]);
        assert_eq!(grown.as_slice::<i32>()[10..], [0, 0, 5]);
        let mut part = DataBuffer::range(&Arc::new(zeros), 16, 8).expect("a range that starts a word");
        part.as_mut_slice::<i32>()[1] = 4;
        assert_eq!(part.as_slice::<i32>(), &[0, 4]);
        // more than there are zeros to share
        let mut large = DataBuffer::zeroed(size_of_val(&super::ZEROS) + 4);
        assert!(large.as_slice::<i32>().iter().all(|&v| v == 0));
        assert_eq!(put(&mut large, false), Ok(()));
        assert_eq!(large.as_slice::<i32>()[..4], [1, 2, 3, 0]);
    }

    /// A range reads its buffer's words where they are until it is written, and then neither sees the other's writes;
    /// a range that grows reads zeros past its values, not the values that came after them.
    #[test]
    fn a_range_shares_words_until_written() {
        let whole = Arc::new(DataBuffer::from_fn::<i32>(40, |i| i as i32 + 1));
        let mut part = DataBuffer::range(&whole, 16, 6 * 4).expect("a range that starts a word");
        assert_eq!(part.as_slice::<i32>(), &[5, 6, 7, 8, 9, 10]);
        assert!(std::ptr::eq(
            part.as_slice::<i32>().as_ptr(),
            whole.as_slice::<i32>()[4..].as_ptr()
        ));
        let shared = Arc::new(part.clone());
        let mut inner = DataBuffer::range(&shared, 16, 2 * 4).expect("a range of a range");
        assert_eq!(inner.as_slice::<i32>(), &[9, 10]);
        part.as_mut_slice::<i32>()[0] = -5;
        assert_eq!(part.as_slice::<i32>(), &[-5, 6, 7, 8, 9, 10]);
        assert_eq!(whole.as_slice::<i32>()[4], 5);
        assert_eq!(inner.as_slice::<i32>(), &[9, 10]);
        let copy = inner.clone();
        inner.grow(4 * 4);
        assert_eq!(inner.as_slice::<i32>(), &[9, 10, 0, 0]);
        assert_eq!(copy.as_slice::<i32>(), &[9, 10]);
        drop((shared, copy));
        assert!(DataBuffer::range(&whole, 4, 4).is_none());
        assert!(DataBuffer::range(&whole, 16, 40 * 4).is_none());
        let mut whole = Arc::unwrap_or_clone(whole);
        whole.as_mut_slice::<i32>()[0] = 100;
        assert_eq!(whole.as_slice::<i32>()[..2], [100, 2]);
        let mut grown = whole.clone();
        grown.grow(64 * 4);
        assert_eq!(grown.as_slice::<i32>()[38..42], [39, 40, 0, 0]);
        assert_eq!(whole.as_slice::<i32>().len(), 40);
    }
}
