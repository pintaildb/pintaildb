// Ported from cpp-baseline/src/include/pintaildb/common/types/string_type.hpp and string_heap.cpp
// @ rust-port-baseline

use parking_lot::Mutex;
use std::cmp::Ordering;
use std::fmt;

/// Bytes 8..16: the tail of an inlined string, or the pointer to a longer string's bytes.
#[derive(Clone, Copy)]
#[repr(C)]
union Tail {
    bytes: [u8; 8],
    ptr: Pointer,
}

/// The pointer to a longer string's bytes, in 8 bytes on every platform, so that all 16 of a [`StringT`] are always
/// initialized.
#[derive(Clone, Copy)]
#[repr(C)]
struct Pointer {
    to: *const u8,
    #[cfg(target_pointer_width = "32")]
    rest: u32,
}

impl Pointer {
    #[inline(always)]
    fn new(to: *const u8) -> Self {
        Self {
            to,
            #[cfg(target_pointer_width = "32")]
            rest: 0,
        }
    }
}

// what reads a string's bytes as words relies on it, also where pointers have 4 bytes
const _: () = assert!(size_of::<StringT>() == 16 && align_of::<StringT>() == 8);

/// `string_t`: the C++ baseline's 16-byte string. Bytes 0..4 hold the length and bytes 4..8 the first
/// four bytes of the string. Strings of up to 12 bytes continue inline in bytes 8..16; longer
/// strings store a pointer there to bytes owned elsewhere, usually a [`StringHeap`] held by
/// the vector the string lives in.
///
/// A `StringT` is a view and does not keep its bytes alive, so reading a non-inlined string is
/// `unsafe`. Use the vector accessors, which tie the bytes to the vector's lifetime.
#[derive(Clone, Copy)]
#[repr(C, align(8))]
pub struct StringT {
    len: u32,
    prefix: [u8; 4],
    tail: Tail,
}

// SAFETY: a StringT is an immutable view. The bytes it points to are never mutated after the
// string is created, and their owner (a vector buffer) is itself Send + Sync.
unsafe impl Send for StringT {}
// SAFETY: see above.
unsafe impl Sync for StringT {}

impl Default for StringT {
    fn default() -> Self {
        Self::inlined(b"")
    }
}

impl StringT {
    pub const INLINE_LENGTH: usize = 12;
    pub const PREFIX_LENGTH: usize = 4;
    pub const MAX_LENGTH: usize = u32::MAX as usize;

    /// An inlined string. Panics if `bytes` is longer than [`Self::INLINE_LENGTH`].
    #[inline]
    pub fn inlined(bytes: &[u8]) -> Self {
        assert!(bytes.len() <= Self::INLINE_LENGTH, "string too long to inline");
        // Zero the padding so equal strings have equal prefixes and bytes.
        let mut inlined = [0u8; 12];
        // in two loads that overlap, of fixed size, rather than a copy of any length
        let len = bytes.len();
        if len >= 8 {
            inlined[..8].copy_from_slice(&bytes[..8]);
            inlined[len - 4..len].copy_from_slice(&bytes[len - 4..]);
        } else if len >= 4 {
            inlined[..4].copy_from_slice(&bytes[..4]);
            inlined[len - 4..len].copy_from_slice(&bytes[len - 4..]);
        } else if len > 0 {
            inlined[0] = bytes[0];
            inlined[len / 2] = bytes[len / 2];
            inlined[len - 1] = bytes[len - 1];
        }
        let mut prefix = [0u8; 4];
        prefix.copy_from_slice(&inlined[..4]);
        let mut tail = [0u8; 8];
        tail.copy_from_slice(&inlined[4..]);
        Self {
            len: bytes.len() as u32,
            prefix,
            tail: Tail { bytes: tail },
        }
    }

    /// A string pointing at `len` bytes at `ptr` (inlined when short enough).
    ///
    /// # Safety
    ///
    /// `ptr` must be valid for reads of `len` bytes for as long as this value, or any copy of
    /// it, is read through [`Self::as_bytes`].
    pub unsafe fn from_raw_parts(ptr: *const u8, len: usize) -> Self {
        assert!(len <= Self::MAX_LENGTH, "string exceeds the maximum string length");
        // SAFETY: the caller guarantees ptr is valid for len bytes.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        if len <= Self::INLINE_LENGTH {
            return Self::inlined(bytes);
        }
        let mut prefix = [0u8; 4];
        prefix.copy_from_slice(&bytes[..Self::PREFIX_LENGTH]);
        Self {
            len: len as u32,
            prefix,
            tail: Tail { ptr: Pointer::new(ptr) },
        }
    }

    /// [`Self::from_raw_parts`] of a string longer than an inlined one whose first bytes are `prefix`, without reading
    /// any of it.
    ///
    /// # Safety
    ///
    /// As for [`Self::from_raw_parts`].
    pub(crate) unsafe fn with_prefix(ptr: *const u8, len: usize, prefix: [u8; 4]) -> Self {
        assert!(
            len > Self::INLINE_LENGTH && len <= Self::MAX_LENGTH,
            "a string of another length"
        );
        Self {
            len: len as u32,
            prefix,
            tail: Tail { ptr: Pointer::new(ptr) },
        }
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_inlined(&self) -> bool {
        self.len() <= Self::INLINE_LENGTH
    }

    /// The first (up to) four bytes, zero-padded. Valid without dereferencing.
    pub fn prefix(&self) -> [u8; 4] {
        self.prefix
    }

    /// Of an inlined string, its bytes 0..8 and 8..12 read as little-endian words, zero past its length (the
    /// padding [`Self::inlined`] zeroes); `None` for a longer string.
    #[inline]
    pub fn inlined_words(&self) -> Option<(u64, u32)> {
        if !self.is_inlined() {
            return None;
        }
        // SAFETY: an inlined string's tail is the `bytes` variant, which `inlined` wrote whole
        let tail = unsafe { self.tail.bytes };
        let [t0, t1, t2, t3, t4, t5, t6, t7] = tail;
        let [p0, p1, p2, p3] = self.prefix;
        Some((
            u64::from_le_bytes([p0, p1, p2, p3, t0, t1, t2, t3]),
            u32::from_le_bytes([t4, t5, t6, t7]),
        ))
    }

    /// `self` with `other` after it, where that is short enough to inline (so both are): their words put together,
    /// with no copy of any length.
    #[inline]
    pub fn inlined_concat(&self, other: &StringT) -> Option<StringT> {
        let len = self.len() + other.len();
        if len > Self::INLINE_LENGTH {
            return None;
        }
        let word = |string: &StringT| {
            let (low, high) = string.inlined_words().expect("a part of an inlined string is as short");
            u128::from(low) | (u128::from(high) << 64)
        };
        // the bytes past a string's length are zero, and 12 bytes leave room for those moved up by at most 12
        Some(Self::inlined_word(word(self) | (word(other) << (8 * self.len())), len))
    }

    /// The first `len` of `bytes` as an inlined string, whatever comes after them: one load and a mask. Panics if
    /// they are more than [`Self::INLINE_LENGTH`] or than there are.
    #[inline]
    pub fn inlined_start<const N: usize>(bytes: &[u8; N], len: usize) -> Self {
        assert!(len <= Self::INLINE_LENGTH.min(N), "string too long to inline");
        let mut word = [0u8; 16];
        let loaded = N.min(16);
        word[..loaded].copy_from_slice(&bytes[..loaded]);
        Self::inlined_word(u128::from_le_bytes(word) & ((1 << (8 * len)) - 1), len)
    }

    /// The inlined string of `len` bytes, the low ones of `word`, whose others are zero.
    #[inline]
    pub(crate) fn inlined_word(word: u128, len: usize) -> Self {
        let [p0, p1, p2, p3, t0, t1, t2, t3, t4, t5, t6, t7, ..] = word.to_le_bytes();
        Self {
            len: len as u32,
            prefix: [p0, p1, p2, p3],
            tail: Tail {
                bytes: [t0, t1, t2, t3, t4, t5, t6, t7],
            },
        }
    }

    /// The string's bytes.
    ///
    /// # Safety
    ///
    /// For a non-inlined string, the buffer it was created from must still be alive.
    pub unsafe fn as_bytes(&self) -> &[u8] {
        if self.is_inlined() {
            // SAFETY: repr(C) places `prefix` at offset 4 and `tail` at offset 8 with no padding,
            // so an inlined string's len <= 12 bytes are contiguous inside `self`. The pointer is taken
            // from all of `self`, not from `prefix`, so that it may read on into `tail`.
            unsafe {
                let bytes = std::ptr::from_ref(self)
                    .cast::<u8>()
                    .add(std::mem::offset_of!(StringT, prefix));
                std::slice::from_raw_parts(bytes, self.len())
            }
        } else {
            // SAFETY: the caller guarantees the pointee is alive; it holds len bytes.
            unsafe { std::slice::from_raw_parts(self.tail.ptr.to, self.len()) }
        }
    }

    /// Byte-wise equality with the prefix fast path (`StringComparisonOperators::Equals`).
    ///
    /// # Safety
    ///
    /// As for [`Self::as_bytes`], for both strings.
    pub unsafe fn equals(&self, other: &StringT) -> bool {
        if self.len != other.len || self.prefix() != other.prefix() {
            return false;
        }
        // inlined strings are their two words: no call for a few bytes
        if let Some(words) = self.inlined_words() {
            return other.inlined_words() == Some(words);
        }
        // SAFETY: forwarded to the caller.
        unsafe { self.as_bytes() == other.as_bytes() }
    }

    /// Lexicographic byte order, shorter strings first on a tie (`memcmp` then length).
    ///
    /// # Safety
    ///
    /// As for [`Self::as_bytes`], for both strings.
    pub unsafe fn compare(&self, other: &StringT) -> Ordering {
        match self.prefix().cmp(&other.prefix()) {
            Ordering::Equal => {}
            unequal if self.len() >= 4 && other.len() >= 4 => return unequal,
            _ => {}
        }
        // SAFETY: forwarded to the caller.
        unsafe { self.as_bytes().cmp(other.as_bytes()) }
    }
}

impl fmt::Debug for StringT {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_inlined() {
            // SAFETY: inlined strings never dereference a pointer.
            let bytes = unsafe { self.as_bytes() };
            write!(f, "StringT({:?})", String::from_utf8_lossy(bytes))
        } else {
            write!(f, "StringT(len={}, prefix={:?})", self.len, self.prefix())
        }
    }
}

const CHUNK_SIZE: usize = 16 * 1024;

/// One block of a [`StringHeap`], held by the pointer its allocation gave. Strings point into it, so it is written
/// only through that pointer: a `&mut [u8]` over the block would end those pointers (under Stacked Borrows, which
/// Miri checks), though the bytes they read are never written again. Its memory is not zeroed: only bytes written are
/// read, through the strings made of them.
struct Chunk {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
}

impl Chunk {
    fn new(len: usize) -> Self {
        let block = Box::<[u8]>::new_uninit_slice(len);
        let ptr = std::ptr::NonNull::new(Box::into_raw(block).cast::<u8>()).expect("a box is never null");
        Self { ptr, len }
    }

    /// Copies `bytes` to `at` and gives where they now are. (Always inlined, as a length known there makes it a move.)
    #[inline(always)]
    fn write(&mut self, at: usize, bytes: &[u8]) -> *const u8 {
        assert!(at + bytes.len() <= self.len, "a write past the end of the chunk");
        // SAFETY: `at..at + bytes.len()` is within the block (checked above), which this chunk owns and which no
        // string points into yet (bytes are only ever appended after `used`), and `bytes` is not in it.
        unsafe {
            let to = self.ptr.as_ptr().add(at);
            copy_short(bytes, to);
            to.cast_const()
        }
    }
}

/// Copies `bytes` to `to`: those of most strings, 8 to 32 of them, as their first and their last half, which overlap
/// where they are fewer, rather than with a call for a copy of any length.
///
/// # Safety
///
/// `to` is writable for the length of `bytes`, and `bytes` is not there.
#[inline(always)]
unsafe fn copy_short(bytes: &[u8], to: *mut u8) {
    let (from, len) = (bytes.as_ptr(), bytes.len());
    // SAFETY: each read is of bytes `0..N` or `len - N..len` of `bytes`, and each write of the same bytes at `to`,
    // where `N <= len` by the arm; arrays of bytes need no alignment, and the two don't overlap (caller).
    unsafe {
        match len {
            16..=32 => {
                let (first, last) = (
                    from.cast::<[u8; 16]>().read(),
                    from.add(len - 16).cast::<[u8; 16]>().read(),
                );
                to.cast::<[u8; 16]>().write(first);
                to.add(len - 16).cast::<[u8; 16]>().write(last);
            }
            8..=15 => {
                let (first, last) = (
                    from.cast::<[u8; 8]>().read(),
                    from.add(len - 8).cast::<[u8; 8]>().read(),
                );
                to.cast::<[u8; 8]>().write(first);
                to.add(len - 8).cast::<[u8; 8]>().write(last);
            }
            _ => std::ptr::copy_nonoverlapping(from, to, len),
        }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        let block = self.ptr.as_ptr().cast::<std::mem::MaybeUninit<u8>>();
        // SAFETY: `ptr` and `len` are those of the boxed slice `new` leaked, which is freed only here.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(block, self.len)) });
    }
}

// SAFETY: a chunk owns its block as a `Box<[u8]>` would; the heap writes to it only under its lock, and strings
// read only the bytes written before they were made.
unsafe impl Send for Chunk {}
// SAFETY: as for `Send`: shared access only reads bytes that are no longer written.
unsafe impl Sync for Chunk {}

/// What owns bytes a [`StringHeap`] keeps alive as they are ([`StringHeap::adopt_owner`]).
pub type ByteOwner = Box<dyn AsRef<[u8]> + Send + Sync>;

#[derive(Default)]
struct Arena {
    chunks: Vec<Chunk>,
    used: usize,
    /// buffers of bytes the heap took as they are ([`StringHeap::adopt`])
    adopted: Vec<Vec<u8>>,
    /// owners of bytes the heap keeps alive as they are, and how many bytes each holds ([`StringHeap::adopt_owner`])
    owners: Vec<(ByteOwner, usize)>,
    /// the bytes of `chunks`, `adopted` and `owners` ([`StringHeap::allocated`]), kept as they are added, as memory
    /// accounting asks for it with every chunk of rows
    allocated: usize,
}

impl Arena {
    /// Takes `len` bytes of the last chunk, or of a new one where they don't fit, and gives where they start.
    #[inline]
    fn reserve(&mut self, len: usize) -> usize {
        let fits = self.chunks.last().is_some_and(|c| c.len - self.used >= len);
        if !fits {
            let size = len.max(CHUNK_SIZE);
            self.chunks.push(Chunk::new(size));
            self.allocated += size;
            self.used = 0;
        }
        let start = self.used;
        self.used += len;
        start
    }
}

/// An append-only arena for string bytes (`StringHeap`). Bytes never move once added, so
/// strings that point into the heap stay valid until it is dropped.
#[derive(Default)]
pub struct StringHeap {
    arena: Mutex<Arena>,
}

impl fmt::Debug for StringHeap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let arena = self.arena.lock();
        write!(f, "StringHeap({} chunks)", arena.chunks.len())
    }
}

/// A [`StringHeap`] with its lock held ([`StringHeap::writer`]).
pub struct StringHeapWriter<'a> {
    arena: parking_lot::MutexGuard<'a, Arena>,
}

impl StringHeapWriter<'_> {
    /// [`StringHeap::add`].
    #[inline]
    pub fn add(&mut self, bytes: &[u8]) -> StringT {
        if bytes.len() <= StringT::INLINE_LENGTH {
            return StringT::inlined(bytes);
        }
        StringHeap::add_to(&mut self.arena, bytes)
    }

    /// [`Self::add`] of the `len` bytes that `write` makes where they stay, zeros before; more than an inlined string has.
    #[inline]
    pub fn add_with(&mut self, len: usize, write: impl FnOnce(&mut [u8])) -> StringT {
        assert!(len > StringT::INLINE_LENGTH, "a string to inline");
        let arena = &mut *self.arena;
        let start = arena.reserve(len);
        let chunk = arena.chunks.last_mut().expect("chunk was just ensured");
        assert!(start + len <= chunk.len, "a write past the end of the chunk");
        // SAFETY: `start..start + len` is within the block (checked above), which the chunk owns and never moves or frees
        // before the heap, and which no string points into yet, so the slice, of bytes just written, is the only way to
        // them; it ends before the string is made.
        unsafe {
            let to = chunk.ptr.as_ptr().add(start);
            to.write_bytes(0, len);
            write(std::slice::from_raw_parts_mut(to, len));
            StringT::from_raw_parts(to.cast_const(), len)
        }
    }

    /// [`Self::add`] of the `N` bytes of `bytes`, more than an inlined string has. They are copied eight at a time, which
    /// the compiler makes into stores of the registers that `bytes` was made in: a wider copy would first wait for
    /// `bytes` to be in memory.
    #[inline]
    pub fn add_array<const N: usize>(&mut self, bytes: [u8; N]) -> StringT {
        const { assert!(N > StringT::INLINE_LENGTH, "a string to inline") };
        let arena = &mut *self.arena;
        let start = arena.reserve(N);
        let chunk = arena.chunks.last_mut().expect("chunk was just ensured");
        let (words, rest) = bytes.as_chunks::<8>();
        for (i, word) in words.iter().enumerate() {
            chunk.write(start + i * 8, word);
        }
        chunk.write(start + words.len() * 8, rest);
        let ptr = chunk.write(start, &[]);
        // SAFETY: the `N` bytes from `ptr` on were just written, in a boxed chunk that is never moved or freed before the
        // heap.
        unsafe { StringT::with_prefix(ptr, N, [bytes[0], bytes[1], bytes[2], bytes[3]]) }
    }

    /// [`Self::add`] of `first` with `second` after it.
    #[inline]
    pub fn add_both(&mut self, first: &[u8], second: &[u8]) -> StringT {
        let len = first.len() + second.len();
        if len <= StringT::INLINE_LENGTH {
            let mut bytes = [0; StringT::INLINE_LENGTH];
            bytes[..first.len()].copy_from_slice(first);
            bytes[first.len()..len].copy_from_slice(second);
            return StringT::inlined(&bytes[..len]);
        }
        StringHeap::add_parts(&mut self.arena, [first, second])
    }
}

impl StringHeap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Copies `bytes` into the heap (unless short enough to inline) and returns a string for it.
    /// The result may only be read while this heap is alive.
    pub fn add(&self, bytes: &[u8]) -> StringT {
        if bytes.len() <= StringT::INLINE_LENGTH {
            return StringT::inlined(bytes);
        }
        Self::add_to(&mut self.arena.lock(), bytes)
    }

    /// [`Self::add`] of each of `strings`, under one lock (taken once they are all known, as working them out may
    /// use this heap).
    pub fn add_all<'a>(&self, strings: impl IntoIterator<Item = &'a [u8]>) -> Vec<StringT> {
        let strings: Vec<&[u8]> = strings.into_iter().collect();
        let mut arena = self.arena.lock();
        strings
            .into_iter()
            .map(|bytes| {
                if bytes.len() <= StringT::INLINE_LENGTH {
                    StringT::inlined(bytes)
                } else {
                    Self::add_to(&mut arena, bytes)
                }
            })
            .collect()
    }

    /// The heap with its lock held, to add strings one after another. Nothing else may use the heap until it is
    /// dropped.
    pub fn writer(&self) -> StringHeapWriter<'_> {
        StringHeapWriter {
            arena: self.arena.lock(),
        }
    }

    /// Copies `bytes`, longer than an inlined string, into `arena`.
    fn add_to(arena: &mut Arena, bytes: &[u8]) -> StringT {
        Self::add_parts(arena, [bytes])
    }

    /// Copies `parts` one after another, together longer than an inlined string, into `arena` as one string.
    #[inline]
    fn add_parts<const N: usize>(arena: &mut Arena, parts: [&[u8]; N]) -> StringT {
        let len = parts.iter().map(|part| part.len()).sum::<usize>();
        let mut at = arena.reserve(len);
        let chunk = arena.chunks.last_mut().expect("chunk was just ensured");
        let ptr = chunk.write(at, &[]);
        for part in parts {
            chunk.write(at, part);
            at += part.len();
        }
        // SAFETY: `ptr` is where the first part went and the others follow it without a gap, `len` bytes in all, in a
        // boxed chunk that is never moved or freed before the heap.
        unsafe { StringT::from_raw_parts(ptr, len) }
    }

    /// Takes `bytes` into the heap as they are, without copying them, and gives where they now are: strings may
    /// point into them while the heap is alive.
    pub fn adopt(&self, bytes: Vec<u8>) -> *const u8 {
        // the bytes of a vector stay where they are when the vector moves
        let ptr = bytes.as_ptr();
        let mut arena = self.arena.lock();
        arena.allocated += bytes.capacity();
        arena.adopted.push(bytes);
        ptr
    }

    /// Keeps `owner` alive with the heap, without copying its bytes, and gives where they are: strings may point
    /// into them while the heap is alive. For bytes another library made and shares, such as an Arrow buffer.
    pub fn adopt_owner(&self, owner: ByteOwner) -> *const u8 {
        // the bytes of an owner that is only read stay where they are when the owner moves
        let bytes = (*owner).as_ref();
        let (ptr, len) = (bytes.as_ptr(), bytes.len());
        let mut arena = self.arena.lock();
        arena.allocated += len;
        arena.owners.push((owner, len));
        ptr
    }

    /// The bytes the heap took as they are ([`Self::adopt`]), where those are all it has.
    pub fn only_adopted(&self) -> Option<&[u8]> {
        let arena = self.arena.lock();
        let [bytes] = arena.adopted.as_slice() else {
            return None;
        };
        if !arena.chunks.is_empty() || !arena.owners.is_empty() {
            return None;
        }
        // SAFETY: the bytes are a vector's, initialized up to its length. The heap never changes, moves or frees the
        // memory of what it adopted until it is dropped, which the borrow of `self` rules out meanwhile: what is
        // adopted later only moves the vector itself.
        Some(unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) })
    }

    /// Bytes allocated so far, for memory accounting.
    pub fn allocated(&self) -> usize {
        self.arena.lock().allocated
    }
}

/// A needle of `N` bytes (1 to 12, none of them 0) that inlined strings are searched for at once, each string's
/// 16 bytes compared with every byte of the needle together ([`InlinedNeedle::find`]): what `contains` and
/// `LIKE '%...%'` ask of the strings of a vector.
#[derive(Debug, Clone, Copy)]
pub struct InlinedNeedle<const N: usize> {
    bytes: [u8; N],
}

impl<const N: usize> InlinedNeedle<N> {
    /// `None` for a needle of no byte, of more than an inlined string holds, or with a 0, which the padding of an
    /// inlined string would match.
    pub fn new(bytes: [u8; N]) -> Option<Self> {
        (N > 0 && N <= StringT::INLINE_LENGTH && !bytes.contains(&0)).then_some(Self { bytes })
    }

    /// Whether `string` holds the needle; `None` for a string that is not inlined, whose bytes are elsewhere.
    #[inline(always)]
    pub fn find(&self, string: &StringT) -> Option<bool> {
        if !string.is_inlined() {
            return None;
        }
        Some(self.find_inlined(string))
    }

    /// The bytes of an inlined string, past its length, compared at once with each byte of the needle: a place
    /// where the needle starts has its first byte there, its second at the next, and so on. The padding past the
    /// string is 0, which no byte of the needle is, and what lies past the 16 bytes is taken as 0 too.
    #[cfg(all(target_arch = "aarch64", not(miri)))]
    #[inline(always)]
    fn find_inlined(&self, string: &StringT) -> bool {
        use std::arch::aarch64::*;
        const TEXT: [u8; 16] = [0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255];
        // SAFETY: `StringT` is `repr(C)` of 16 bytes without padding (a `u32`, 4 bytes and an 8-byte union), all of
        // them initialized, which one 16-byte load reads; NEON is part of every aarch64 target. The other calls work
        // on registers only.
        unsafe {
            let text = vld1q_u8((string as *const StringT).cast::<u8>());
            let zero = vdupq_n_u8(0);
            let at = |k: usize| vceqq_u8(text, vdupq_n_u8(self.bytes[k]));
            // the comparison with byte `k` of the needle, moved down `k` places, so that place `p` says whether the
            // string has byte `k` at `p + k`
            macro_rules! shifted {
                ($($k:literal)*) => {{
                    let mut found = vandq_u8(at(0), vld1q_u8(TEXT.as_ptr()));
                    $(if N > $k { found = vandq_u8(found, vextq_u8::<$k>(at($k), zero)); })*
                    found
                }};
            }
            let found = shifted!(1 2 3 4 5 6 7 8 9 10 11);
            vmaxvq_u8(found) != 0
        }
    }

    /// [`Self::find_inlined`] as bit operations on the string's 16 bytes as one number, where NEON isn't.
    #[cfg(not(all(target_arch = "aarch64", not(miri))))]
    #[inline(always)]
    fn find_inlined(&self, string: &StringT) -> bool {
        const LOW: u128 = u128::from_le_bytes([0x7f; 16]);
        let (low, high) = string.inlined_words().expect("an inlined string");
        let word = u128::from(low) | (u128::from(high) << 64);
        let mut found = !0u128;
        for (k, &byte) in self.bytes.iter().enumerate() {
            let differ = word ^ (u128::from(byte) * u128::from_le_bytes([1; 16]));
            // the top bit of each byte that is 0, and of no other
            let equal = !(((differ & LOW) + LOW) | differ | LOW);
            found &= equal >> (8 * k);
        }
        found != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_cpp() {
        assert_eq!(size_of::<StringT>(), 16);
        assert_eq!(std::mem::offset_of!(StringT, prefix), 4);
        assert_eq!(std::mem::offset_of!(StringT, tail), 8);
    }

    #[test]
    fn inline_and_heap_strings() {
        let heap = StringHeap::new();
        let short = heap.add(b"hello");
        let long = heap.add(b"a much longer string value");
        assert!(short.is_inlined() && !long.is_inlined());
        // SAFETY: heap is alive.
        unsafe {
            assert_eq!(short.as_bytes(), b"hello");
            assert_eq!(long.as_bytes(), b"a much longer string value");
            assert_eq!(long.prefix(), *b"a mu");
        }
        assert_eq!(StringT::inlined(b"ab").prefix(), [b'a', b'b', 0, 0]);
    }

    /// Strings of every length around those copied in halves keep their bytes, and those of their neighbours.
    #[test]
    fn strings_written_one_after_another() {
        let text: Vec<u8> = (0..80).map(|i| b'0' + i).collect();
        let heap = StringHeap::new();
        let mut writer = heap.writer();
        // enough of them for several chunks of the heap
        let strings: Vec<(usize, StringT)> = (0..20)
            .flat_map(|_| 0..=70)
            .map(|len| (len, writer.add(&text[len / 8..len / 8 + len])))
            .collect();
        drop(writer);
        for (len, string) in strings {
            // SAFETY: heap is alive.
            assert_eq!(unsafe { string.as_bytes() }, &text[len / 8..len / 8 + len]);
        }
        for len in 0..=40 {
            let mut to = [0xEE; 48];
            // SAFETY: `to` has 48 bytes, `len` of them from 4 on, and is not `text`.
            unsafe { copy_short(&text[..len], to.as_mut_ptr().add(4)) };
            assert_eq!(&to[4..4 + len], &text[..len]);
            assert!(to[..4].iter().chain(&to[4 + len..]).all(|&b| b == 0xEE), "{len}");
        }
    }

    /// Two strings put together are the string of their bytes, inlined or in the heap, from inlined strings and not.
    #[test]
    fn strings_put_together() {
        let text: Vec<u8> = (0..60).map(|i| b'0' + i).collect();
        let heap = StringHeap::new();
        let mut writer = heap.writer();
        for a in 0..=30 {
            for b in 0..=30 {
                let (first, second) = (&text[..a], &text[a..a + b]);
                let both = writer.add_both(first, second);
                // SAFETY: heap is alive.
                assert_eq!(unsafe { both.as_bytes() }, &text[..a + b], "{a} and {b}");
                let joined = writer.add(first).inlined_concat(&writer.add(second));
                assert_eq!(joined.is_some(), a + b <= StringT::INLINE_LENGTH);
                if let Some(joined) = joined {
                    assert_eq!(joined.inlined_words(), StringT::inlined(&text[..a + b]).inlined_words());
                    assert_eq!(joined.len(), a + b);
                }
            }
        }
    }

    /// An inlined string of each length holds its bytes and zeros after them, so equal strings are equal as bits.
    #[test]
    fn inlined_strings_of_every_length() {
        let text = b"abcdefghijkl";
        for len in 0..=StringT::INLINE_LENGTH {
            let string = StringT::inlined(&text[..len]);
            // SAFETY: an inlined string holds its own bytes.
            assert_eq!(unsafe { string.as_bytes() }, &text[..len]);
            // of the start of an array of any size, as of those bytes alone
            assert_eq!(
                StringT::inlined_start(text, len).inlined_words(),
                string.inlined_words()
            );
            let long = [*text, *text].concat();
            let long: &[u8; 24] = long.as_slice().try_into().unwrap();
            assert_eq!(
                StringT::inlined_start(long, len).inlined_words(),
                string.inlined_words()
            );
            if let Some(len) = Some(len).filter(|&len| len <= 5) {
                assert_eq!(
                    StringT::inlined_start(b"abcde", len).inlined_words(),
                    string.inlined_words()
                );
            }
            let mut padded = [0u8; 12];
            padded[..len].copy_from_slice(&text[..len]);
            assert_eq!(string.prefix(), padded[..4]);
            // SAFETY: an inlined string's tail is its bytes 4..12.
            assert_eq!(unsafe { string.tail.bytes }, padded[4..]);
        }
    }

    #[test]
    fn heap_survives_many_chunks() {
        let heap = StringHeap::new();
        let strings: Vec<(StringT, String)> = (0..5000)
            .map(|i| {
                let s = format!("string number {i:06} with padding");
                (heap.add(s.as_bytes()), s)
            })
            .collect();
        for (st, s) in &strings {
            // SAFETY: heap is alive.
            assert_eq!(unsafe { st.as_bytes() }, s.as_bytes());
        }
        let big = vec![b'x'; CHUNK_SIZE * 2];
        let big_string = heap.add(&big);
        // SAFETY: heap is alive.
        assert_eq!(unsafe { big_string.as_bytes() }, &big[..]);
    }

    #[test]
    fn comparisons() {
        let heap = StringHeap::new();
        let cases: [&[u8]; 7] = [b"", b"a", b"ab", b"abc", b"abcdefghijklmnop", b"abcdefghijklmnoq", b"b"];
        for a in cases {
            for b in cases {
                let (sa, sb) = (heap.add(a), heap.add(b));
                // SAFETY: heap is alive.
                unsafe {
                    assert_eq!(sa.compare(&sb), a.cmp(b), "{a:?} vs {b:?}");
                    assert_eq!(sa.equals(&sb), a == b);
                }
            }
        }
    }

    #[test]
    fn adopted_bytes_stay_readable_while_the_heap_takes_more() {
        let heap = StringHeap::new();
        assert!(heap.only_adopted().is_none());
        heap.adopt(b"bytes the heap takes as they are".to_vec());
        let bytes = heap.only_adopted().expect("nothing else is in the heap");
        // more than one of them: the list of what was adopted grows and moves
        for n in 0..20u8 {
            heap.adopt(vec![n; 64]);
        }
        assert!(heap.only_adopted().is_none());
        assert_eq!(bytes, b"bytes the heap takes as they are");
    }

    #[test]
    fn inlined_needles_are_found_where_the_bytes_are() {
        fn check<const N: usize>(texts: &[Vec<u8>], needles: &[Vec<u8>]) {
            for needle in needles.iter().filter(|needle| needle.len() == N) {
                let bytes: [u8; N] = needle.as_slice().try_into().unwrap();
                let Some(finder) = InlinedNeedle::new(bytes) else {
                    assert!(N == 0 || N > 12 || needle.contains(&0));
                    continue;
                };
                for text in texts {
                    let string = StringT::inlined(text);
                    let expected = text.windows(N).any(|window| window == needle.as_slice());
                    assert_eq!(finder.find(&string), Some(expected), "{text:?} {needle:?}");
                }
            }
        }
        let mut texts: Vec<Vec<u8>> = vec![Vec::new()];
        for len in 1..=12u8 {
            texts.push((0..len).map(|i| b'0' + (i * 7 + len) % 10).collect());
            texts.push((0..len).map(|i| if i + 1 == len { 12 } else { b'7' }).collect());
            texts.push((0..len).map(|i| [b'7', len, 0x80, b'a'][(i % 4) as usize]).collect());
        }
        let mut needles: Vec<Vec<u8>> = Vec::new();
        for text in &texts {
            for from in 0..text.len() {
                for to in from + 1..=text.len() {
                    needles.push(text[from..to].to_vec());
                }
            }
        }
        needles.extend([
            vec![b'7', b'7'],
            vec![5],
            vec![12],
            vec![0],
            vec![b'x', 0],
            vec![0x80, b'a', b'7'],
        ]);
        check::<1>(&texts, &needles);
        check::<2>(&texts, &needles);
        check::<3>(&texts, &needles);
        check::<4>(&texts, &needles);
        check::<7>(&texts, &needles);
        check::<12>(&texts, &needles);
        // a string past what is inlined is not searched here
        let long = b"0123456789abcdef";
        // SAFETY: `long` lives as long as `string`, which only says it is not inlined
        let string = unsafe { StringT::from_raw_parts(long.as_ptr(), long.len()) };
        assert_eq!(InlinedNeedle::new([b'1']).unwrap().find(&string), None);
    }
}
