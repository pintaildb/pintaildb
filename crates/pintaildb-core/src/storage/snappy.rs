//! Snappy decompression, as the C++ baseline's bundled snappy does it (`RawUncompress`,
//! `DecompressBranchless`): while there are at least two rounds of slop on either side, tags are decoded through a
//! table and each one's copy is made as the next is decoded, 32 or 64 bytes at a time; the rest, and the tags the
//! fast loop leaves (long literals, copies with a 4-byte offset, anything that does not look right), one at a time
//! with every bound checked. It writes into a vector's spare capacity, so pages are not zeroed first.

use std::mem::MaybeUninit;

/// Why a stream could not be decompressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnappyError {
    /// the stream's own length is not a varint of at most 32 bits
    Length,
    /// the stream's length is not the one expected
    WrongLength { stream: usize, expected: usize },
    /// a tag runs past the end of the stream or of the output, or copies from before the start
    Corrupt,
}

impl std::fmt::Display for SnappyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnappyError::Length => write!(f, "snappy: corrupt input (bad length)"),
            SnappyError::WrongLength { stream, expected } => {
                write!(f, "snappy: decompressed length {stream} where {expected} was expected")
            }
            SnappyError::Corrupt => write!(f, "snappy: corrupt input"),
        }
    }
}

impl std::error::Error for SnappyError {}

/// The length the stream decompresses to, and the bytes of the stream that say so.
pub fn decompressed_len(input: &[u8]) -> Result<(usize, usize), SnappyError> {
    let mut value = 0u64;
    for (at, &byte) in input.iter().enumerate().take(5) {
        value |= u64::from(byte & 0x7f) << (7 * at);
        if byte & 0x80 == 0 {
            return match u32::try_from(value) {
                Ok(value) => Ok((value as usize, at + 1)),
                Err(_) => Err(SnappyError::Length),
            };
        }
    }
    Err(SnappyError::Length)
}

/// Decompresses `input`, which must come to `expected` bytes, onto the end of `out`.
pub fn decompress_to_vec(input: &[u8], out: &mut Vec<u8>, expected: usize) -> Result<(), SnappyError> {
    let (len, header) = decompressed_len(input)?;
    if len != expected {
        return Err(SnappyError::WrongLength { stream: len, expected });
    }
    out.reserve(len);
    let start = out.len();
    let written = decode(&input[header..], &mut out.spare_capacity_mut()[..len])?;
    debug_assert_eq!(written, len);
    // SAFETY: `decode` wrote every byte of the `len` after `start` (it fails unless the stream filled them, in
    // order), and the vector has room for them (reserved above).
    unsafe { out.set_len(start + len) };
    Ok(())
}

/// Decompresses `input` into `out`, which must hold at least what it comes to; how many bytes that is.
pub fn decompress(input: &[u8], out: &mut [u8]) -> Result<usize, SnappyError> {
    let (len, header) = decompressed_len(input)?;
    let out = out.get_mut(..len).ok_or(SnappyError::Corrupt)?;
    // SAFETY: `[u8]` and `[MaybeUninit<u8>]` have the same layout, and `decode` writes only bytes it read from the
    // input or from `out` before it, which are all initialized here.
    let out = unsafe { &mut *(out as *mut [u8] as *mut [MaybeUninit<u8>]) };
    decode(&input[header..], out)
}

/// The tags of `input` into `out`, which they must fill exactly.
fn decode(input: &[u8], out: &mut [MaybeUninit<u8>]) -> Result<usize, SnappyError> {
    let mut ip = 0;
    let mut op = 0;
    while ip < input.len() {
        (ip, op) = fast(input, ip, out, op);
        if ip >= input.len() {
            break;
        }
        (ip, op) = slow_tag(input, ip, out, op)?;
    }
    match op == out.len() {
        true => Ok(op),
        false => Err(SnappyError::Corrupt),
    }
}

/// The tag at `ip`, every bound checked; where the next tag is and how much of `out` is written.
fn slow_tag(
    input: &[u8],
    mut ip: usize,
    out: &mut [MaybeUninit<u8>],
    op: usize,
) -> Result<(usize, usize), SnappyError> {
    let tag = input[ip];
    ip += 1;
    let mut bytes = |count: usize| {
        let bytes = input.get(ip..ip + count).ok_or(SnappyError::Corrupt)?;
        ip += count;
        Ok::<usize, SnappyError>(
            bytes
                .iter()
                .rev()
                .fold(0usize, |value, &byte| (value << 8) | byte as usize),
        )
    };
    let (len, offset) = match tag & 3 {
        0 => {
            let mut len = (tag >> 2) as usize;
            if len >= 60 {
                len = bytes(len - 59)?;
            }
            let len = len + 1;
            let source = input.get(ip..ip + len).ok_or(SnappyError::Corrupt)?;
            let target = out.get_mut(op..op + len).ok_or(SnappyError::Corrupt)?;
            for (to, &from) in target.iter_mut().zip(source) {
                to.write(from);
            }
            return Ok((ip + len, op + len));
        }
        1 => (4 + ((tag >> 2) & 7) as usize, ((tag as usize >> 5) << 8) | bytes(1)?),
        2 => ((tag >> 2) as usize + 1, bytes(2)?),
        _ => ((tag >> 2) as usize + 1, bytes(4)?),
    };
    if offset == 0 || offset > op || len > out.len() - op {
        return Err(SnappyError::Corrupt);
    }
    // a byte at a time, so that a copy of more than its offset repeats what it has just written
    for at in op..op + len {
        // SAFETY: `at - offset` is below `at`, and every byte below `op` and those of this copy before `at` are
        // written: the bytes before `op` by the tags before, in order.
        let byte = unsafe { out[at - offset].assume_init() };
        out[at].write(byte);
    }
    Ok((ip, op + len))
}

/// `kSlopBytes`: how far past where it is the fast loop reads or writes, at most, for one tag.
const SLOP: usize = 64;

/// `LengthMinusOffset`: of each tag, its length less the high bits of its offset shifted up a byte. Long literals and
/// copies with a 4-byte offset are 0xFF, which the fast loop leaves to `slow_tag`; other literals have a spurious
/// offset of 256, which never stops them once 256 bytes are written.
const TABLE: [i16; 256] = {
    let mut table = [0i16; 256];
    let mut tag = 0;
    while tag < 256 {
        let data = (tag >> 2) as i16;
        table[tag] = match tag & 3 {
            3 => 0xFF,
            2 => data + 1,
            1 => (data & 7) + 4 - ((data >> 3) << 8),
            _ if data < 60 => data + 1 - 256,
            _ => 0xFF,
        };
        tag += 1;
    }
    table
};

/// `DecompressBranchless`: the tags from `ip` on, two at a time, while there are more than two rounds of slop left
/// in `input` and in `out`. The copy a tag makes is deferred until the next is decoded. It stops before a tag it
/// leaves to `slow_tag`, and gives where that is and how much of `out` is written.
fn fast(input: &[u8], start: usize, out: &mut [MaybeUninit<u8>], op_start: usize) -> (usize, usize) {
    if input.len() - start <= 2 * (SLOP + 1) || out.len() < 3 * SLOP || op_start >= out.len() - 3 * SLOP {
        return (start, op_start);
    }
    let op_limit = out.len() - 3 * SLOP;
    let base = out.as_mut_ptr().cast::<u8>();
    let input_start = input.as_ptr();
    // SAFETY: at the top of each round of two tags, `ip` is below `input.len() - 2 * SLOP - 1`, and a tag reads at
    // most 1 + SLOP bytes from where it starts, so a round reads inside `input`. `op + deferred_len` is below
    // `out.len() - 3 * SLOP`; a round writes at most two tags of up to SLOP bytes each past that, each copy up to
    // SLOP bytes past where it starts, so inside `out`. A copy reads from `delta` on, which is checked not to be
    // before the start. Bytes past `op` that a wide copy writes, or reads (which `copy` does as bytes, initialized or
    // not), are written over before anything reads them as values: the tags write `out` in order.
    unsafe {
        let ip_limit = input_start.add(input.len() - 2 * SLOP - 1);
        let mut ip = input_start.add(start + 1);
        let mut tag = *ip.sub(1) as usize;
        let mut op = op_start;
        let mut deferred_src: *const u8 = base;
        let mut deferred_len = 0usize;
        'rounds: loop {
            for _ in 0..2 {
                let old_ip = ip;
                let len_minus_offset = TABLE[tag] as isize;
                let tag_type = tag & 3;
                // `AdvanceToNextTagARMOptimized`
                let step = if tag_type == 0 { (tag >> 2) + 1 } else { tag_type };
                tag = *ip.add(step) as usize;
                ip = ip.add(step + 1);
                let next = u32::from(u16::from_le_bytes([*old_ip, *old_ip.add(1)]));
                let len = (len_minus_offset & 0xFF) as usize;
                // `ExtractOffset`: none for literals and copy-4, one byte for copy-1, two for copy-2
                let mask = ((0x0000_FFFF_00FF_0000u64 >> (tag_type * 16)) & 0xFFFF) as u32;
                let extracted = (next & mask) as isize;
                let len_min_offset = len_minus_offset - extracted;
                if len_minus_offset > extracted {
                    if len & 0x80 != 0 {
                        ip = old_ip;
                        break 'rounds;
                    }
                    // a copy-1 or copy-2 of more bytes than its offset: a pattern
                    let delta = (op + deferred_len) as isize + len_min_offset - len as isize;
                    copy64(base.add(op), deferred_src, deferred_len);
                    op += deferred_len;
                    deferred_len = 0;
                    let offset = (len as isize - len_min_offset) as usize;
                    if delta < 0 || !pattern64(base.add(op), offset) {
                        ip = old_ip;
                        break 'rounds;
                    }
                    op += len;
                    continue;
                }
                let delta = (op + deferred_len) as isize + len_min_offset - len as isize;
                if delta < 0 {
                    // a copy from before the start, or a literal whose spurious offset is
                    if tag_type != 0 {
                        ip = old_ip;
                        break 'rounds;
                    }
                    copy64(base.add(op), deferred_src, deferred_len);
                    op += deferred_len;
                    deferred_src = old_ip;
                    deferred_len = len;
                    continue;
                }
                let from: *const u8 = if tag_type != 0 {
                    base.add(delta as usize)
                } else {
                    old_ip
                };
                copy64(base.add(op), deferred_src, deferred_len);
                op += deferred_len;
                deferred_src = from;
                deferred_len = len;
            }
            if !(ip < ip_limit && op + deferred_len < op_limit) {
                break;
            }
        }
        if deferred_len > 0 {
            copy64(base.add(op), deferred_src, deferred_len);
            op += deferred_len;
        }
        // back to the tag not yet decoded
        (ip.offset_from(input_start) as usize - 1, op)
    }
}

/// `MemCopy64`: the `size` (at most 64) bytes at `src` to `dst`, as 32 bytes, or 64 where `size` is more; the
/// ranges may overlap past `size`.
///
/// # Safety
/// `[src, src + 64)` and `[dst, dst + 64)` are inside one allocation or `src` inside the input.
#[inline(always)]
unsafe fn copy64(dst: *mut u8, src: *const u8, size: usize) {
    // SAFETY: as the caller ensures; `copy` allows the ranges to overlap, and copies bytes as they are.
    unsafe {
        std::ptr::copy(src, dst, 32);
        if size > 32 {
            std::ptr::copy(src.add(32), dst.add(32), 32);
        }
    }
}

/// `Copy64BytesWithPatternExtension`: 64 bytes at `dst` that repeat the `offset` bytes before it; `false` for an
/// offset of 0.
///
/// # Safety
/// `[dst - offset, dst + 64)` is inside `out`, and the `offset` bytes before `dst` are written.
#[inline(always)]
unsafe fn pattern64(dst: *mut u8, offset: usize) -> bool {
    /// the multiple of each offset below 16 that is at least 16
    const SIZES: [usize; 16] = {
        let mut sizes = [0usize; 16];
        let mut at = 1;
        while at < 16 {
            sizes[at] = (16 / at + 1) * at;
            at += 1;
        }
        sizes
    };
    // SAFETY: as the caller ensures. The first 16 bytes are made a byte at a time, each from one written before it;
    // then 16 bytes at a time from a whole number of patterns back, at least 16, so never overlapping.
    unsafe {
        if offset < 16 {
            if offset == 0 {
                return false;
            }
            for at in 0..16 {
                *dst.add(at) = *dst.add(at).sub(offset);
            }
            let size = SIZES[offset];
            for at in 1..4 {
                std::ptr::copy_nonoverlapping(dst.add(at * 16).sub(size), dst.add(at * 16), 16);
            }
            return true;
        }
        for at in 0..4 {
            std::ptr::copy_nonoverlapping(dst.add(at * 16).sub(offset), dst.add(at * 16), 16);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes of a few kinds: runs, repeats near and far, text, noise.
    fn sample(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            match next() % 6 {
                0 => out.extend(std::iter::repeat_n((next() % 256) as u8, (next() % 100) as usize)),
                1 if !out.is_empty() => {
                    let offset = 1 + (next() as usize % out.len().min(70_000));
                    for _ in 0..(next() % 80) {
                        out.push(out[out.len() - offset]);
                    }
                }
                2 => out.extend(format!("item_{} ", next() % 1000).bytes()),
                3 => out.extend((0..next() % 40).map(|_| next() as u8)),
                4 => out.extend((next() % 1_000_000).to_le_bytes()),
                _ => out.extend(b"long string number "),
            }
        }
        out.truncate(len);
        out
    }

    #[test]
    fn decompresses_what_snap_compresses() {
        for seed in 0..200u64 {
            let len = [0, 1, 5, 63, 64, 200, 1000, 4096, 70_000, 300_000][seed as usize % 10];
            let data = sample(seed, len);
            let compressed = snap::raw::Encoder::new().compress_vec(&data).unwrap();
            let mut out = vec![7u8; 3];
            decompress_to_vec(&compressed, &mut out, len).unwrap();
            assert_eq!(&out[..3], &[7, 7, 7]);
            assert_eq!(&out[3..], &data[..], "seed {seed}");
            let mut flat = vec![0u8; len + 10];
            assert_eq!(decompress(&compressed, &mut flat), Ok(len));
            assert_eq!(&flat[..len], &data[..]);
        }
    }

    #[test]
    fn every_tag_kind() {
        // a literal of 61.. bytes needs extra length bytes; copy-4 needs an offset of 65536 or more
        let mut data = sample(9, 70_000);
        data.extend_from_within(..5000);
        data.extend((0..300u32).map(|i| (i % 3) as u8));
        let mut stream = Vec::new();
        let mut header = data.len();
        loop {
            let byte = (header & 0x7f) as u8;
            header >>= 7;
            stream.push(byte | if header > 0 { 0x80 } else { 0 });
            if header == 0 {
                break;
            }
        }
        // 70000 bytes as literals of 60000 and 10000 (three and two length bytes)
        for (start, len) in [(0usize, 60_000usize), (60_000, 10_000)] {
            let n = len - 1;
            if n < 1 << 16 {
                stream.push(61 << 2);
                stream.extend_from_slice(&(n as u16).to_le_bytes());
            } else {
                stream.push(62 << 2);
                stream.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
            }
            stream.extend_from_slice(&data[start..start + len]);
        }
        // 5000 bytes from 70000 back, copy-4 of 64 at a time
        let mut left = 5000;
        while left > 0 {
            let len = left.min(64);
            stream.push((((len - 1) << 2) | 3) as u8);
            stream.extend_from_slice(&70_000u32.to_le_bytes());
            left -= len;
        }
        // 300 bytes: a literal of 3, then copies of offset 3 (patterns), copy-1
        stream.push(2 << 2);
        stream.extend_from_slice(&[0, 1, 2]);
        let mut left = 297;
        while left > 0 {
            let len = left.clamp(4, 11);
            stream.push((((len - 4) << 2) | 1) as u8);
            stream.push(3);
            left -= len;
        }
        let mut out = Vec::new();
        decompress_to_vec(&stream, &mut out, data.len()).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn refuses_what_is_wrong() {
        let data = sample(3, 20_000);
        let compressed = snap::raw::Encoder::new().compress_vec(&data).unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            decompress_to_vec(&compressed, &mut out, 19_999),
            Err(SnappyError::WrongLength { .. })
        ));
        assert_eq!(decompress_to_vec(&[0xff; 6], &mut out, 0), Err(SnappyError::Length));
        // cut short, or a byte changed: an error or other bytes, never a panic or a read past the stream
        for cut in [1, 2, 10, compressed.len() / 2, compressed.len() - 1] {
            let mut out = Vec::new();
            assert!(decompress_to_vec(&compressed[..cut], &mut out, data.len()).is_err());
        }
        let mut state = 99u64;
        for _ in 0..2000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mut broken = compressed.clone();
            let at = 1 + (state >> 33) as usize % (broken.len() - 1);
            broken[at] ^= (state >> 20) as u8 | 1;
            let mut out = Vec::new();
            let mine = decompress_to_vec(&broken, &mut out, data.len());
            let theirs = snap::raw::Decoder::new().decompress_vec(&broken);
            if let (Ok(()), Ok(theirs)) = (&mine, &theirs) {
                assert_eq!(&out, theirs);
            }
        }
    }
}
