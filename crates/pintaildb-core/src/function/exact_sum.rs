//! A sum of DOUBLEs that doesn't depend on the order its values are added in, nor on how they are split between sums that
//! are then combined: `sum` and `avg` of DOUBLE give the same digits however many threads read the rows.
//!
//! The binary places of all doubles are cut into steps of [`STEP`] bits, the same for every sum. A value is added as
//! integers, its part of each step to that step's total, which is exact. A sum keeps the [`STEPS`] steps down from the
//! highest one any of its values reaches; what values have below is left out, and as each value is cut at the same places
//! whatever came before it, the same is left out in any order. That is at most 2^-63 of the largest value for each value,
//! far less than an addition of doubles rounds off. A cut rounds to the nearest multiple of the step, of two as near the
//! even one, which is what an addition of doubles does: so [`ExactSum::add_all`] can cut many values at once. (Demmel and Nguyen, "Parallel Reproducible Summation", do this with
//! totals that are doubles.)

/// The bits of a step.
const STEP: u32 = 32;
/// How many steps a sum keeps: a value has parts in three at most.
const STEPS: usize = 3;
/// The place of the lowest bit of a subnormal double, so that there are [`STEPS`] - 1 steps below the first value's.
const LOWEST: u32 = 2 * STEP;
/// The exponent of that place: the lowest bit of a sum's place `p` is worth 2^(p + UNIT).
const UNIT: i32 = -1074 - LOWEST as i32;
/// Totals stay below this, with what is above in the carries.
const CARRY: i64 = 1 << 62;

/// How many values [`ExactSum::add_all`] adds at once.
const BLOCK: usize = 1024;

/// How many sums [`ExactSum::add_all`] adds up side by side.
const LANES: usize = 8;

/// In the highest step of [`ExactSum::to_steps`]: some values weren't finite.
const NOT_FINITE: u8 = 1 << 7;

const NAN: u8 = 1;
const INFINITY: u8 = 2;
const NEGATIVE_INFINITY: u8 = 4;

/// See the module. The default is the sum of no values, 0.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExactSum {
    /// the totals of the steps, from the lowest
    totals: [i64; STEPS],
    /// how many [`CARRY`]s each total has besides: enough for 2^45 values
    carries: [i16; STEPS],
    /// the highest step, by its number; 0 before the first value that isn't zero
    top: u8,
    /// which values were added that aren't finite
    special: u8,
}

/// Two sums are equal that give the same result.
impl PartialEq for ExactSum {
    fn eq(&self, other: &Self) -> bool {
        self.value().to_bits() == other.value().to_bits()
    }
}

impl ExactSum {
    /// The sum of `value` alone, such as one that was rounded before.
    pub fn of(value: f64) -> Self {
        let mut sum = Self::default();
        sum.add(value);
        sum
    }

    #[inline(always)]
    pub fn add(&mut self, value: f64) {
        // nearly always the steps it keeps are high enough: then the value is cut at those, as in `add_block`, and how far
        // the bits of the sum with a rounder are from the rounder's is the multiple of the unit
        let Cuts { below, rounders } = &CUTS[usize::from(self.top) % CUTS.len()];
        if value.abs() < *below {
            let mut left = value;
            let mut carry = 0;
            for step in (0..STEPS).rev() {
                let rounded = left + rounders[step];
                left -= rounded - rounders[step];
                self.totals[step] += (rounded.to_bits() as i64).wrapping_sub(rounders[step].to_bits() as i64);
                carry |= carry_bits(self.totals[step]);
            }
            if carry < 0 {
                self.carry();
            }
            return;
        }
        self.add_apart(value);
    }

    /// [`Self::add`] with integers, of any value.
    #[inline(never)]
    fn add_apart(&mut self, value: f64) {
        let bits = value.to_bits();
        let exponent = (bits >> 52) as u32 & 0x7ff;
        if exponent == 0x7ff {
            return self.add_special(value);
        }
        let mantissa = (bits & ((1 << 52) - 1)) | u64::from(exponent != 0) << 52;
        let place = exponent.max(1) - 1 + LOWEST;
        let top = top_of(exponent);
        let sign = bits as i64 >> 63;
        let signed = (mantissa as i64 ^ sign) - sign;
        // the value in bits of the lowest step, 96 bits at most: the lower 64 and what is above them
        let shift = place + 2 * STEP - top * STEP;
        let (lower, above) = ((signed as u64) << shift, signed >> (64 - shift));
        let (low, rest) = cut((lower >> STEP) as i64, lower as i32, 0);
        let (middle, high) = cut(above + (rest >> STEP), rest as i32, low);
        let parts = [low, middle, high];
        if top == u32::from(self.top) {
            let [low, middle, high] = &mut self.totals;
            *low += parts[0];
            *middle += parts[1];
            *high += parts[2];
            // one test for the three
            if carry_bits(*low) | carry_bits(*middle) | carry_bits(*high) < 0 {
                self.carry();
            }
        } else if mantissa != 0 {
            self.add_parts(top as u8, parts, [0; STEPS]);
        }
    }

    /// [`Self::add`] of each of `values`, faster than one after the other.
    pub fn add_all(&mut self, values: &[f64]) {
        for block in values.chunks(BLOCK) {
            if !self.add_block(block) {
                block.iter().for_each(|&value| self.add(value));
            }
        }
    }

    /// [`Self::add`] of each of the values that are not `None`, as fast as [`Self::add_all`]; how many they are.
    #[inline]
    pub fn add_some(&mut self, values: impl Iterator<Item = Option<f64>>) -> u64 {
        let mut block = [0f64; BLOCK];
        let (mut filled, mut added) = (0, 0);
        for value in values {
            // (written in any case, without a branch, and kept when it counts)
            block[filled] = value.unwrap_or_default();
            filled += usize::from(value.is_some());
            if filled == BLOCK {
                self.add_all(&block);
                added += filled as u64;
                filled = 0;
            }
        }
        self.add_all(&block[..filled]);
        added + filled as u64
    }

    /// [`Self::add`] of each of `values` whose bit in `validity` is set (64 to a word, the first lowest), as fast as
    /// [`Self::add_all`]; how many they are.
    pub fn add_valid(&mut self, values: &[f64], validity: &[u64]) -> u64 {
        /// Of 64 values, up to how many are taken one by one.
        const FEW: u32 = 16;
        let mut block = [0f64; BLOCK];
        let (mut filled, mut added) = (0, 0);
        for (values, &word) in values.chunks(64).zip(validity) {
            let word = word & (u64::MAX >> (64 - values.len()));
            let valid = word.count_ones();
            if valid == 0 {
                continue;
            }
            added += u64::from(valid);
            if filled + values.len() > BLOCK {
                self.add_all(&block[..filled]);
                filled = 0;
            }
            let out = &mut block[filled..filled + values.len()];
            if valid as usize == values.len() {
                out.copy_from_slice(values);
                filled += values.len();
            } else if valid <= FEW {
                let mut left = word;
                for slot in &mut out[..valid as usize] {
                    *slot = values[left.trailing_zeros() as usize];
                    left &= left - 1;
                }
                filled += valid as usize;
            } else {
                // a zero in place of each of the others: it adds nothing, whatever the sum, not even a sign
                for (byte, (out, values)) in out.chunks_mut(8).zip(values.chunks(8)).enumerate() {
                    let valid = (word >> (byte * 8)) as u8;
                    for (at, (out, &value)) in out.iter_mut().zip(values).enumerate() {
                        *out = if valid & (1 << at) != 0 { value } else { 0.0 };
                    }
                }
                filled += values.len();
            }
        }
        self.add_all(&block[..filled]);
        added
    }

    /// Adds `values`, up to [`BLOCK`] of them, unless some are too large, too small or not finite: then it adds none and
    /// says no.
    fn add_block(&mut self, values: &[f64]) -> bool {
        let (chunks, rest) = values.as_chunks::<LANES>();
        let mut largest = [0f64; LANES];
        for chunk in chunks {
            for (largest, value) in largest.iter_mut().zip(chunk) {
                let size = value.abs();
                *largest = if size > *largest { size } else { *largest };
            }
        }
        let largest = largest
            .iter()
            .chain(rest)
            .fold(0f64, |most, value| most.max(value.abs()));
        let top = top_of((largest.to_bits() >> 52) as u32).max(u32::from(self.top));
        // away from the ends, so that the steps and what their multiples are found with are normal doubles: the unit of the
        // lowest step of top 5 is 2^-1042
        if !(6..=60).contains(&top) {
            return false;
        }
        let units = [0, 1, 2].map(|step| power((top + step - 2) as i32 * STEP as i32 + UNIT));
        // a double this large has no bits below its unit, so adding a value to it rounds the value to that
        let rounders = units.map(|unit| unit * 1.5 * (1u64 << 52) as f64);
        let cut = |value: f64| {
            let high = (value + rounders[2]) - rounders[2];
            let rest = value - high;
            let middle = (rest + rounders[1]) - rounders[1];
            let rest = rest - middle;
            [(rest + rounders[0]) - rounders[0], middle, high]
        };
        let mut sums = sums_of_steps(chunks, rounders).map(|lanes| lanes.iter().sum::<f64>());
        for &value in rest {
            for (sum, part) in sums.iter_mut().zip(cut(value)) {
                *sum += part;
            }
        }
        // (a NaN is not the largest, but makes its sums NaN)
        if sums.iter().any(|sum| sum.is_nan()) {
            return false;
        }
        let mut totals = [0; STEPS];
        for step in 0..STEPS {
            totals[step] = (sums[step] / units[step]) as i64;
        }
        self.add_parts(top as u8, totals, [0; STEPS]);
        true
    }

    pub fn combine(&mut self, other: &Self) {
        self.special |= other.special;
        if other.top == self.top {
            let mut carry = 0;
            for step in 0..STEPS {
                self.totals[step] += other.totals[step];
                self.carries[step] += other.carries[step];
                carry |= carry_bits(self.totals[step]);
            }
            if carry < 0 {
                self.carry();
            }
        } else if other.top != 0 {
            self.add_parts(other.top, other.totals, other.carries);
        }
    }

    #[cold]
    #[inline(never)]
    fn add_special(&mut self, value: f64) {
        self.special |= match value {
            _ if value.is_nan() => NAN,
            _ if value > 0.0 => INFINITY,
            _ => NEGATIVE_INFINITY,
        };
    }

    /// Adds totals whose highest step is `top`. Those of steps below the ones kept are left out.
    #[inline(never)]
    fn add_parts(&mut self, top: u8, totals: [i64; STEPS], carries: [i16; STEPS]) {
        if top > self.top {
            let up = usize::from(top - self.top);
            let (old, old_carries) = (self.totals, self.carries);
            for step in 0..STEPS {
                self.totals[step] = old.get(step + up).copied().unwrap_or(0);
                self.carries[step] = old_carries.get(step + up).copied().unwrap_or(0);
            }
            self.top = top;
        }
        let down = usize::from(self.top - top);
        for step in down..STEPS {
            self.totals[step - down] += totals[step];
            self.carries[step - down] += carries[step];
        }
        self.carry();
    }

    /// Takes totals that reached [`CARRY`] below it.
    #[inline(never)]
    fn carry(&mut self) {
        for step in 0..STEPS {
            let total = self.totals[step];
            if past_carry(total) {
                let sign = total.signum();
                self.totals[step] -= sign * CARRY;
                self.carries[step] += sign as i16;
            }
        }
    }

    /// The highest step it keeps, by its number: 0 before the first value that isn't zero.
    #[inline]
    pub fn top(&self) -> u8 {
        self.top
    }

    /// The [`Self::top`] of `value` alone, 0 for zero and what isn't finite. Taking a value out of a sum, by adding its
    /// negative, gives the sum of the others as long as one of these has the same top as the sum: without it the sum
    /// would have kept lower steps.
    #[inline]
    pub fn top_of(value: f64) -> u8 {
        if value == 0.0 || !value.is_finite() {
            return 0;
        }
        top_of((value.to_bits() >> 52) as u32 & 0x7ff) as u8
    }

    /// The sum as four words; those of the default are 0.
    #[inline]
    pub fn to_words(self) -> [u64; 4] {
        let [a, b, c] = self.carries.map(|carries| u64::from(carries as u16));
        let rest = a | b << 16 | c << 32 | u64::from(self.top) << 48 | u64::from(self.special) << 56;
        let [low, middle, high] = self.totals.map(|total| total as u64);
        [low, middle, high, rest]
    }

    /// The sum [`Self::to_words`] made `words` of.
    #[inline]
    pub fn from_words([low, middle, high, rest]: [u64; 4]) -> Self {
        Self {
            totals: [low, middle, high].map(|total| total as i64),
            carries: [rest, rest >> 16, rest >> 32].map(|carries| carries as i16),
            top: (rest >> 48) as u8,
            special: (rest >> 56) as u8,
        }
    }

    /// The totals of the steps, from the lowest, and the highest step: with [`Self::value`] all there is to a sum, equal
    /// for any order of its values. Of a sum of values that aren't all finite, the step has [`NOT_FINITE`] added.
    pub fn to_steps(self) -> ([i128; STEPS], u8) {
        let mut steps = [0; STEPS];
        for (step, total) in steps.iter_mut().enumerate() {
            *total = i128::from(self.carries[step]) * i128::from(CARRY) + i128::from(self.totals[step]);
        }
        (steps, self.top | if self.special == 0 { 0 } else { NOT_FINITE })
    }

    /// The whole sum, not rounded: the sum of `totals[i] * 2^(exponent + 32 * i)`, each total below 2^78 in size. `None`
    /// if some values weren't finite.
    pub fn to_parts(self) -> Option<([i128; STEPS], i32)> {
        let (totals, top) = self.to_steps();
        let exponent = (i32::from(top) - 2) * STEP as i32 + UNIT;
        (self.special == 0).then_some((totals, exponent))
    }

    /// The sum of this [`Self::value`] and [`Self::to_steps`]; `None` if no sum has them.
    pub fn from_steps(value: f64, steps: [i128; STEPS], top: u8) -> Option<Self> {
        let special = match value {
            _ if top & NOT_FINITE == 0 => 0,
            _ if value.is_nan() => NAN,
            f64::INFINITY => INFINITY,
            f64::NEG_INFINITY => NEGATIVE_INFINITY,
            _ => return None,
        };
        let top = top & !NOT_FINITE;
        if u32::from(top) > top_of(0x7fe) || (top == 0 && steps != [0; STEPS]) {
            return None;
        }
        let mut sum = Self {
            top,
            special,
            ..Self::default()
        };
        for (step, total) in steps.into_iter().enumerate() {
            // (whole carries, rounded down, and what is left, as divisions of 128 bits are slow)
            sum.carries[step] = i16::try_from(total >> CARRY.trailing_zeros()).ok()?;
            sum.totals[step] = total as i64 & (CARRY - 1);
        }
        Some(sum)
    }

    /// The sum, rounded once to the nearest double.
    pub fn value(&self) -> f64 {
        match self.special {
            0 => {}
            INFINITY => return f64::INFINITY,
            NEGATIVE_INFINITY => return f64::NEG_INFINITY,
            _ => return f64::NAN,
        }
        // the totals as one number of 192 bits, its words from the lowest, by adding each to its place
        let mut words = [0u64; 3];
        for step in 0..STEPS {
            let total = i128::from(self.carries[step]) * i128::from(CARRY) + i128::from(self.totals[step]);
            let at = step as u32 * STEP;
            let (word, shift) = ((at / 64) as usize, at % 64);
            let low = total << shift;
            // (a total has 78 bits at most, so none are shifted out)
            let extended = [low as u64, (low >> 64) as u64, (low >> 127) as u64];
            let mut over = false;
            for at in word..3 {
                let (sum, first) = words[at].overflowing_add(extended[at - word]);
                let (sum, second) = sum.overflowing_add(u64::from(over));
                (words[at], over) = (sum, first || second);
            }
        }
        let negative = words[2] >> 63 == 1;
        if negative {
            let mut over = true;
            for word in &mut words {
                let (negated, carried) = (!*word).overflowing_add(u64::from(over));
                (*word, over) = (negated, carried);
            }
        }
        let place = (u32::from(self.top) * STEP) as i32 - 2 * STEP as i32 + UNIT;
        let magnitude = round(words, place);
        if negative { -magnitude } else { magnitude }
    }
}

/// What cuts a value at the steps of a sum by adding it to doubles.
#[derive(Clone, Copy)]
struct Cuts {
    /// the values with a higher top than the sum are at least this large; 0 where values can't be cut like this
    below: f64,
    /// for each step a double so large that it has no bits below the unit of the step
    rounders: [f64; STEPS],
}

/// By the top of the sum.
static CUTS: [Cuts; 128] = {
    let mut cuts = [Cuts {
        below: 0.0,
        rounders: [0.0; STEPS],
    }; 128];
    // (away from the ends, so that the rounders are normal doubles)
    let mut top = 5;
    while top <= 60 {
        let mut step = 0;
        while step < STEPS {
            let unit = (top + step) as i32 * STEP as i32 - 2 * STEP as i32 + UNIT;
            // 1.5 * 2^52 units
            cuts[top].rounders[step] = f64::from_bits(((unit + 52 + 1023) as u64) << 52 | 1 << 51);
            step += 1;
        }
        let exponent = STEP as u64 * (top as u64 + 1) - LOWEST as u64 - 53 + 1;
        cuts[top].below = f64::from_bits(exponent << 52);
        top += 1;
    }
    cuts
};

/// The highest step a double of this biased exponent has a part in: that of the bit above its highest one, as a value of
/// half a step or more may round up to it.
#[inline(always)]
fn top_of(exponent: u32) -> u32 {
    (exponent.max(1) - 1 + LOWEST + 53) / STEP
}

/// Cuts `above * 2^STEP + low`, whose lowest [`STEP`] bits are those of `low`, into the nearest multiple of 2^[`STEP`],
/// returned second, in those, and what is left. Half way between two, `below`, what the value has in the step below, says
/// which is nearer, or it is the even one. Without branches, as in columns of some sizes of values every other one is half
/// way.
#[inline(always)]
fn cut(above: i64, low: i32, below: i64) -> (i64, i64) {
    let multiple = above + i64::from(low < 0);
    let down = (low == i32::MIN) & ((below < 0) | ((below == 0) & (multiple & 1 == 1)));
    (i64::from(low) + (i64::from(down) << STEP), multiple - i64::from(down))
}

/// 2^`exponent`, for a normal double.
fn power(exponent: i32) -> f64 {
    f64::from_bits(((exponent + 1023) as u64) << 52)
}

/// Whether a total is at [`CARRY`] or past it, on either side.
fn past_carry(total: i64) -> bool {
    carry_bits(total) < 0
}

/// Below 0 for a total that is [`past_carry`]: `-CARRY..CARRY` are the numbers whose two highest bits are equal.
#[inline(always)]
fn carry_bits(total: i64) -> i64 {
    total ^ (total << 1)
}

/// The double nearest to `words * 2^exponent`, of two as near the even one.
fn round(words: [u64; 3], exponent: i32) -> f64 {
    let bit = |at: i32| words[(at / 64) as usize] >> (at % 64) & 1 == 1;
    let Some(highest) = words.iter().rposition(|&word| word != 0) else {
        return 0.0;
    };
    let length = 64 * highest as i32 + 64 - words[highest].leading_zeros() as i32;
    // the lowest bit a double of this size has, at least that of the subnormal ones
    let cut = (length - 53).max(-1074 - exponent);
    if cut > length {
        return 0.0;
    }
    // the bits from `cut` on, or up to it when it is below them all: 53 at most
    let mut mantissa = if cut < 0 {
        words[0] << -cut
    } else {
        let (word, shift) = ((cut / 64) as usize, cut % 64);
        let above = words.get(word + 1).copied().unwrap_or(0);
        words.get(word).map_or(0, |word| word >> shift) | if shift == 0 { 0 } else { above << (64 - shift) }
    };
    if cut > 0 && bit(cut - 1) {
        let (word, shift) = (((cut - 1) / 64) as usize, (cut - 1) % 64);
        let below = words[..word].iter().any(|&word| word != 0) || words[word] & ((1 << shift) - 1) != 0;
        mantissa += u64::from(below || mantissa & 1 == 1);
    }
    // mantissa * 2^(exponent + cut), of at most 2^53: a subnormal double's bits are its mantissa, and a normal one's
    // exponent goes up by one with the bit above the others, which adds up to the right bits for both, 2^53 included
    let biased = exponent + cut + 1074;
    match biased {
        0 => f64::from_bits(mantissa),
        2046.. => f64::INFINITY,
        _ => f64::from_bits(((biased as u64) << 52) + mantissa),
    }
}

/// The multiples of three units that the values are cut into, added up in lanes, those of the lowest unit first.
/// `rounders` are what cuts a value at each unit. Of up to 2^22 values, each multiple up to 2^31 times its unit, the sums
/// are exact.
///
/// A function of its own: inlined into [`ExactSum::add_block`] the loop is one the compiler makes no vectors of.
#[inline(never)]
fn sums_of_steps(chunks: &[[f64; LANES]], rounders: [f64; 3]) -> [[f64; LANES]; 3] {
    let (mut low, mut middle, mut high) = ([0f64; LANES], [0f64; LANES], [0f64; LANES]);
    for chunk in chunks {
        // (a short loop for each step, which compilers make into vectors for all targets)
        let mut left = *chunk;
        for (sums, rounder) in [(&mut high, rounders[2]), (&mut middle, rounders[1])] {
            for lane in 0..LANES {
                let part = (left[lane] + rounder) - rounder;
                left[lane] -= part;
                sums[lane] += part;
            }
        }
        for lane in 0..LANES {
            low[lane] += (left[lane] + rounders[0]) - rounders[0];
        }
    }
    [low, middle, high]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn sum(values: &[f64]) -> ExactSum {
        let mut sum = ExactSum::default();
        values.iter().for_each(|&value| sum.add(value));
        sum
    }

    /// The same bits in any order, and from sums of parts put together in any order.
    fn check(values: &[f64], expected: f64) {
        let mut state = 0x9e37_79b9_7f4a_7c15;
        let mut values = values.to_vec();
        for _ in 0..20 {
            for i in (1..values.len()).rev() {
                values.swap(i, (random(&mut state) % (i as u64 + 1)) as usize);
            }
            let whole = sum(&values).value();
            let mut parts = ExactSum::default();
            for part in values.chunks(1 + (random(&mut state) % 9) as usize) {
                parts.combine(&sum(part));
            }
            for got in [whole, parts.value()] {
                let same = got.to_bits() == expected.to_bits() || got.is_nan() && expected.is_nan();
                assert!(same, "{got:e}, not {expected:e}: {values:?}");
            }
        }
    }

    #[test]
    fn single_values_come_back() {
        let mut state = 3;
        for _ in 0..200_000 {
            let value = f64::from_bits(random(&mut state));
            if value.is_finite() && value != 0.0 {
                assert_eq!(ExactSum::of(value).value().to_bits(), value.to_bits(), "{value:e}");
            }
        }
        for value in [f64::MAX, f64::MIN, f64::MIN_POSITIVE, 5e-324, -5e-324, 1.0, -1.5] {
            assert_eq!(ExactSum::of(value).value().to_bits(), value.to_bits());
        }
    }

    #[test]
    fn special_values_in_any_order() {
        let infinity = f64::INFINITY;
        check(&[], 0.0);
        check(&[-0.0, -0.0], 0.0);
        check(&[1.0, infinity, -5.0], infinity);
        check(&[1e308, -infinity, 1e308], -infinity);
        check(&[infinity, -infinity], f64::NAN);
        check(&[f64::NAN, infinity, 1.0], f64::NAN);
        check(&[1e308; 20], infinity);
        check(&[-1.7e308; 2], -infinity);
        // past the largest double on the way, not at the end
        check(&[[1e308; 20].as_slice(), &[-1e308; 19]].concat(), 1e308);
        check(&[1e300, 1e-300, -1e300], 0.0);
        check(&[1e300, 1e-300], 1e300);
        check(&[5e-324, 5e-324, 0.0], 1e-323);
        check(&[0.1; 10], 1.0);
        check(&[9007199254740992.0, 1.0, 1.0], 9007199254740994.0);
        // half way between two doubles goes to the even one, and a little more goes up
        check(&[9007199254740992.0, 1.0], 9007199254740992.0);
        check(&[9007199254740992.0, 1.0, 1e-5], 9007199254740994.0);
        check(&[-9007199254740992.0, -1.0, -1e-5], -9007199254740994.0);
    }

    /// The totals themselves: they must be equal too, as a larger value may come that leaves out the lowest.
    fn steps(sum: &ExactSum) -> (u8, u8, [i128; STEPS]) {
        let total = |step: usize| i128::from(sum.carries[step]) * i128::from(CARRY) + i128::from(sum.totals[step]);
        (sum.top, sum.special, [total(0), total(1), total(2)])
    }

    #[test]
    fn blocks_add_what_single_values_do() {
        let mut state = 5;
        let kinds: [fn(u64) -> f64; 10] = [
            |bits| (bits % 10_000) as f64 / 100.0,
            |bits| bits as i64 as f64 / 7.0,
            // of widely different sizes, down to those below the steps kept
            |bits| f64::from_bits((900 + bits % 240) << 52 | bits >> 12 | (bits & 1) << 63),
            f64::from_bits,
            // round in binary: often half way between two multiples of a step
            |bits| (bits % 9) as f64 * power((bits >> 32) as i32 % 100) * if bits >> 60 & 1 == 1 { -1.0 } else { 1.0 },
            // half way at one step, with nothing, something or half of the step below it
            |bits| {
                let value =
                    (1u64 << 52 | (bits % 3) << 31 | ((bits >> 40) % 2)) as f64 * power((bits >> 20) as i32 % 64);
                if bits >> 60 & 1 == 1 { -value } else { value }
            },
            |bits| if bits % 500 == 0 { f64::NAN } else { bits as f64 },
            |bits| f64::from_bits(bits >> 12),
            // about 1e-300 to 1e-270, where blocks start to be added at once
            |bits| f64::from_bits((30 + bits % 100) << 52 | bits >> 12 | (bits & 1) << 63),
            |bits| if bits % 3 == 0 { -0.0 } else { (bits % 5) as f64 * 1e300 },
        ];
        for round in 0..2000 {
            let kind = kinds[round % kinds.len()];
            let length = random(&mut state) % if round % 7 == 0 { 3000 } else { 60 };
            let values: Vec<f64> = (0..length).map(|_| kind(random(&mut state))).collect();
            let mut single = ExactSum::of(kind(random(&mut state)));
            let mut blocks = single;
            values.iter().for_each(|&value| single.add(value));
            blocks.add_all(&values);
            assert_eq!(steps(&blocks), steps(&single), "kind {}", round % kinds.len());
            let mut some = ExactSum::default();
            let count = some.add_some(values.iter().flat_map(|&value| [Some(value), None]));
            assert_eq!((steps(&some), count), (steps(&sum(&values)), values.len() as u64));
            assert_eq!(steps(&ExactSum::from_words(blocks.to_words())), steps(&blocks));
        }
    }

    /// Values with a mask add what those whose bit is set do one by one, whatever is stored for the others.
    #[test]
    fn valid_values_add_what_they_do_one_by_one() {
        let kinds: [fn(usize) -> f64; 7] = [
            |i| (i as f64 * 0.37).sin() * 1e5,
            |i| if i.is_multiple_of(3) { 1e200 } else { -(i as f64) / 7.0 },
            |_| -0.0,
            |i| if i == 701 { f64::INFINITY } else { i as f64 },
            |i| if i == 701 { f64::NAN } else { i as f64 },
            |i| match i {
                701 => f64::INFINITY,
                1021 => f64::NEG_INFINITY,
                _ => i as f64,
            },
            |i| f64::from_bits(i as u64),
        ];
        // what is stored for a NULL must not count, nor show in the flags
        let stored = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MAX, 5e-324];
        let patterns: [fn(usize) -> bool; 7] = [
            |_| true,
            |_| false,
            |i| !i.is_multiple_of(7),
            |i| i % 1000 != 1,
            |i| i.is_multiple_of(10),
            |i| i / 90 % 3 != 1,
            |i| i.is_multiple_of(2) && i != 700,
        ];
        for value in kinds {
            for valid in patterns {
                for count in [0usize, 1, 63, 64, 65, 1023, 1024, 1100, 2048, 5000] {
                    let values: Vec<f64> = (0..count)
                        .map(|i| if valid(i) { value(i) } else { stored[i % stored.len()] })
                        .collect();
                    let mut validity = vec![u64::MAX; count.div_ceil(64) + 1];
                    (0..count)
                        .filter(|&i| !valid(i))
                        .for_each(|i| validity[i / 64] &= !(1 << (i % 64)));
                    let mut sum = ExactSum::of(0.25);
                    let mut one_by_one = sum;
                    let added = sum.add_valid(&values, &validity);
                    let expected: Vec<f64> = (0..count).filter(|&i| valid(i)).map(value).collect();
                    expected.iter().for_each(|&value| one_by_one.add(value));
                    assert_eq!(added, expected.len() as u64);
                    assert_eq!(steps(&sum), steps(&one_by_one));
                    assert_eq!(sum.value().to_bits(), one_by_one.value().to_bits());
                }
            }
        }
        // a sum of negative zeros is zero, without a sign, with NULLs among them and without
        let mut sum = ExactSum::default();
        sum.add_valid(&[-0.0; 64], &[u64::MAX >> 7]);
        assert_eq!(sum.value().to_bits(), 0);
        let mut sum = ExactSum::default();
        sum.add_all(&[-0.0; 64]);
        assert_eq!(sum.value().to_bits(), 0);
    }

    /// A sum read back from its steps is the same sum, also for what is added to it later.
    #[test]
    fn steps_give_the_sum_back() {
        let mut state = 23;
        for round in 0..2000 {
            let mut sum = ExactSum::default();
            for _ in 0..round % 50 {
                sum.add(f64::from_bits(random(&mut state)));
            }
            for value in [None, Some(f64::MAX), Some(f64::INFINITY)] {
                value.into_iter().for_each(|value| sum.add(value));
                let (parts, top) = sum.to_steps();
                let back = ExactSum::from_steps(sum.value(), parts, top).expect("the steps of a sum");
                assert_eq!((steps(&back).0, steps(&back).2), (steps(&sum).0, steps(&sum).2));
                assert_eq!(back.value().to_bits(), sum.value().to_bits());
                let (mut one, mut other) = (sum, back);
                for value in [1.5, -1e300, 1e-300] {
                    one.add(value);
                    other.add(value);
                }
                assert_eq!(one.value().to_bits(), other.value().to_bits());
            }
        }
        // the value alone is infinite here, and a negative value brings the sum back
        let mut sum = ExactSum::of(f64::MAX);
        sum.add(f64::MAX);
        let (parts, top) = sum.to_steps();
        let mut back = ExactSum::from_steps(sum.value(), parts, top).unwrap();
        assert_eq!(back.value(), f64::INFINITY);
        back.add(-f64::MAX);
        assert_eq!(back.value(), f64::MAX);
        for (value, steps, top) in [
            (1.0, [0; 3], NOT_FINITE),
            (1.0, [0; 3], 127),
            (1.0, [1, 0, 0], 0),
            (1.0, [i128::MAX, 0, 0], 33),
        ] {
            assert!(ExactSum::from_steps(value, steps, top).is_none());
        }
    }

    #[test]
    fn integers_add_up_exactly() {
        let mut state = 11;
        for _ in 0..300 {
            let shift = random(&mut state) % 40;
            let numbers: Vec<i64> = (0..random(&mut state) % 200)
                .map(|_| random(&mut state) as i64 >> (12 + shift))
                .collect();
            let values: Vec<f64> = numbers.iter().map(|&number| number as f64 / 1024.0).collect();
            let total: i128 = numbers.iter().map(|&number| i128::from(number)).sum();
            check(&values, total as f64 / 1024.0);
        }
    }

    /// Totals past 63 bits: sums doubled over and over stand for 2^44 values, whichever way they got there.
    #[test]
    fn very_many_values() {
        for value in [f64::from_bits(1.0f64.to_bits() - 1), -0.1, 1e-310] {
            let mut doubled = ExactSum::of(value);
            for _ in 0..44 {
                doubled.combine(&doubled.clone());
            }
            let expected = value * (1u64 << 44) as f64;
            assert_eq!(doubled.value().to_bits(), expected.to_bits());
            // some more values one at a time, then all taken away again
            let mut back = doubled;
            (0..1000).for_each(|_| back.add(value));
            (0..1000).for_each(|_| back.add(-value));
            assert_eq!(back.value().to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn takes_32_bytes() {
        assert_eq!(std::mem::size_of::<ExactSum>(), 32);
    }
}
