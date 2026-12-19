//! Lookups of integers in a bitmap of the values of a range: the exact filter a hash join's build keys make for the
//! scan of its probe side, which tests every row the scan reads.

/// A bit for each of `block` whose value `v` has the bit `v - min` set in `bits`, where `0 <= v - min <= span`.
///
/// `bits` has a bit for each of `0..=span + 1`, the one at `span + 1` clear: a value out of the range reads it.
#[inline]
pub fn bitmap_mask<T: Copy + Into<i64>>(bits: &[u64], min: i64, span: u64, block: &[T; 64]) -> u64 {
    let past = span.wrapping_add(1);
    // a value out of the range, which wraps to past it where it is below, reads the bit past the last one, which is
    // never set; in a loop of its own, which runs on vectors
    let offsets: [u32; 64] = std::array::from_fn(|i| (block[i].into().wrapping_sub(min) as u64).min(past) as u32);
    // the value's bit comes out lowest
    let word = |at: u32| bits[(at / 64) as usize] >> (at % 64);
    // four masks of 16 rows, so that a row waits only for every fourth before it; a bit goes in at the top
    let mut masks = [0u64; 4];
    for i in 0..16 {
        for (part, mask) in masks.iter_mut().enumerate() {
            *mask = (*mask >> 1) | (word(offsets[part * 16 + i]) << 63);
        }
    }
    (masks[0] >> 48) | ((masks[1] >> 48) << 16) | ((masks[2] >> 48) << 32) | ((masks[3] >> 48) << 48)
}

/// [`bitmap_mask`] of each 64 of `values`, the last of fewer, into `masks`. Where the processor has AVX2 (the x86
/// builds are for any x86-64, whose SSE2 has no 64-bit comparison), a copy compiled for it takes four values at a time
/// and gathers their words (TPC-H Q3 at one thread: 21.3 ms instead of 25.1).
pub fn bitmap_masks<T: Copy + Into<i64>>(bits: &[u64], min: i64, span: u64, values: &[T], masks: &mut Vec<u64>) {
    assert!(
        (span as u128 + 1) / 64 < bits.len() as u128,
        "a bitmap has a bit for each value of its range and one past it"
    );
    masks.reserve(values.len().div_ceil(64));
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2, the one feature `bitmap_masks_avx2` is compiled for.
        unsafe { bitmap_masks_avx2(bits, min, span, values, masks) };
        return;
    }
    let (blocks, tail) = values.as_chunks::<64>();
    masks.extend(blocks.iter().map(|block| bitmap_mask(bits, min, span, block)));
    tail_mask(bits, min, span, tail, masks);
}

/// The mask of the fewer than 64 values left, if any.
fn tail_mask<T: Copy + Into<i64>>(bits: &[u64], min: i64, span: u64, tail: &[T], masks: &mut Vec<u64>) {
    if tail.is_empty() {
        return;
    }
    let past = span + 1;
    masks.push(tail.iter().enumerate().fold(0, |mask, (i, &value)| {
        let at = (value.into().wrapping_sub(min) as u64).min(past);
        mask | ((bits[(at / 64) as usize] >> (at % 64)) & 1) << i
    }));
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2")]
fn bitmap_masks_avx2<T: Copy + Into<i64>>(bits: &[u64], min: i64, span: u64, values: &[T], masks: &mut Vec<u64>) {
    use std::arch::x86_64::*;
    let low = _mm256_set1_epi64x(min);
    // below 2^63: the bitmap has a bit for each value up to it
    let last = _mm256_set1_epi64x(span as i64);
    let zero = _mm256_setzero_si256();
    let in_word = _mm256_set1_epi64x(63);
    let (blocks, tail) = values.as_chunks::<64>();
    for block in blocks {
        let mut mask = 0u64;
        for (n, four) in block.as_chunks::<4>().0.iter().enumerate() {
            let value = _mm256_set_epi64x(four[3].into(), four[2].into(), four[1].into(), four[0].into());
            // where the value is below `min`, or past `min` by more than `span`, its offset is out of `0..=span`: a
            // difference that wraps is so too, as only a value of the range is the offset it wraps to past `min`
            let at = _mm256_sub_epi64(value, low);
            let out = _mm256_or_si256(_mm256_cmpgt_epi64(at, last), _mm256_cmpgt_epi64(zero, at));
            let at = _mm256_andnot_si256(out, at);
            // SAFETY: each offset is in `0..=span` (those out of it made 0 above), so its word, `offset / 64`, is
            // below `bits.len()`, as `bitmap_masks` asserts; the gather reads only those four words, of 8 bytes each,
            // from the start of `bits`, which stays borrowed for the read.
            let words = unsafe { _mm256_i64gather_epi64::<8>(bits.as_ptr().cast::<i64>(), _mm256_srli_epi64::<6>(at)) };
            let bit = _mm256_andnot_si256(out, _mm256_srlv_epi64(words, _mm256_and_si256(at, in_word)));
            // the value's bit to the top of its lane, which the sign mask takes
            let four = _mm256_movemask_pd(_mm256_castsi256_pd(_mm256_slli_epi64::<63>(bit)));
            mask |= (four as u64) << (n * 4);
        }
        masks.push(mask);
    }
    tail_mask(bits, min, span, tail, masks);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bits of `keys` from `min` to `max`, with the one past `max`.
    fn bitmap(keys: &[i64], min: i64, max: i64) -> Vec<u64> {
        let mut bits = vec![0u64; ((max - min + 1) / 64 + 1) as usize];
        for &key in keys {
            let at = (key - min) as u64;
            bits[(at / 64) as usize] |= 1 << (at % 64);
        }
        bits
    }

    fn expected<T: Copy + Into<i64>>(keys: &[i64], values: &[T]) -> Vec<u64> {
        let mut masks = vec![0u64; values.len().div_ceil(64)];
        for (i, &value) in values.iter().enumerate() {
            if keys.contains(&value.into()) {
                masks[i / 64] |= 1 << (i % 64);
            }
        }
        masks
    }

    #[test]
    fn masks_of_values_in_and_out_of_the_range() {
        let keys: Vec<i64> = (100..1_000)
            .filter(|k| k % 7 == 0 || k % 11 == 3)
            .chain([99, 1_000])
            .collect();
        let (min, max) = (99, 1_000);
        let bits = bitmap(&keys, min, max);
        let mut values: Vec<i64> = (-200..1_300).collect();
        values.extend([i64::MIN, i64::MAX, i64::MIN + 99, i64::MAX - 5, 98, 1_001, 1_064]);
        for len in [0, 1, 63, 64, 65, 200, values.len()] {
            let mut masks = Vec::new();
            bitmap_masks(&bits, min, (max - min) as u64, &values[..len], &mut masks);
            assert_eq!(masks, expected(&keys, &values[..len]), "{len} values");
        }
        let narrow: Vec<i32> = (-200..1_300).chain([i32::MIN, i32::MAX]).collect();
        let mut masks = Vec::new();
        bitmap_masks(&bits, min, (max - min) as u64, &narrow, &mut masks);
        assert_eq!(masks, expected(&keys, &narrow));
    }

    #[test]
    fn a_range_whose_bits_fill_their_words() {
        // 64 values and the one past them: the bit past the last starts a word of its own
        let keys: Vec<i64> = (0..64).filter(|k| k % 3 == 0).collect();
        let bits = bitmap(&keys, 0, 63);
        assert_eq!(bits.len(), 2);
        let values: Vec<i64> = (-70..140).collect();
        let mut masks = Vec::new();
        bitmap_masks(&bits, 0, 63, &values, &mut masks);
        assert_eq!(masks, expected(&keys, &values));
    }
}
