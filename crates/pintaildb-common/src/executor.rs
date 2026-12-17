// Ported from cpp-baseline/src/include/pintaildb/common/vector_operations/{unary,binary,scalar}_executor.hpp
// @ rust-port-baseline
//
// Executors apply a scalar function to every row of one or two vectors, handling the vector
// representations (constant inputs give a constant result; flat inputs take a tight loop over
// 64-row validity entries; anything else goes through the unified format) and NULLs (a NULL
// input gives a NULL output without calling the function).
//
// Each executor has three flavors, matching the C++ wrappers:
// - plain: `f(a) -> r`
// - nullable: `f(a) -> Option<r>`, where `None` makes the row NULL (`ADDS_NULLS`)
// - fallible: `f(a) -> Result<Option<r>>`, which stops at the first error (casts that throw)

use crate::Result;
use crate::types::{NativeType, StringT};
use crate::vector::{SelectionVector, ValidityMask, Vector, VectorType, max_index};
use std::convert::Infallible;

const ENTRY: usize = 64;

/// Runs `op(i)` for every valid row `i < count` of `validity`, visiting 64-row entries at a
/// time so all-valid and all-NULL entries skip the per-row bit test (`ExecuteFlat`).
#[inline(always)]
fn for_each_valid<E>(
    validity: &ValidityMask,
    count: usize,
    mut op: impl FnMut(usize) -> Result<(), E>,
) -> Result<(), E> {
    // one call of `op`, so that it inlines; whether an entry is all valid doesn't change along its rows
    let entries = validity.entries();
    for start in (0..count).step_by(ENTRY) {
        let entry = entries.map_or(u64::MAX, |entries| entries.get(start / ENTRY).copied().unwrap_or(0));
        if entry == 0 {
            continue;
        }
        let end = (start + ENTRY).min(count);
        for i in start..end {
            if entry == u64::MAX || entry & (1 << (i - start)) != 0 {
                op(i)?;
            }
        }
    }
    Ok(())
}

fn prepare_constant(result: &mut Vector) {
    result.prepare_flat(1);
    result.set_constant();
}

/// The core unary loop. `f` returns `Ok(None)` to produce NULL.
fn unary_core<A, R, E>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A) -> Result<Option<R>, E>,
) -> Result<(), E>
where
    A: NativeType,
    R: NativeType,
{
    match input.vector_type() {
        VectorType::Constant => {
            prepare_constant(result);
            if input.is_constant_null() {
                result.set_null(0, true);
                return Ok(());
            }
            match f(input.data::<A>()[0])? {
                Some(r) => result.data_mut::<R>()[0] = r,
                None => result.set_null(0, true),
            }
            Ok(())
        }
        VectorType::Flat => {
            result.prepare_flat(count);
            *result.validity_mut() = input.validity().clone();
            let a = input.data::<A>();
            let mut nulls = Vec::new();
            {
                let out = result.data_mut::<R>();
                for_each_valid(input.validity(), count, |i| {
                    match f(a[i])? {
                        Some(r) => out[i] = r,
                        None => nulls.push(i),
                    }
                    Ok(())
                })?;
            }
            nulls.into_iter().for_each(|i| result.set_null(i, true));
            Ok(())
        }
        VectorType::Dictionary | VectorType::Sequence => {
            result.prepare_flat(count);
            let u = input.to_unified(count);
            let a = u.data::<A>();
            let mut nulls = Vec::new();
            {
                let out = result.data_mut::<R>();
                for (i, slot) in out.iter_mut().enumerate().take(count) {
                    let idx = u.sel.get(i);
                    if !u.validity.is_valid(idx) {
                        nulls.push(i);
                        continue;
                    }
                    match f(a[idx])? {
                        Some(r) => *slot = r,
                        None => nulls.push(i),
                    }
                }
            }
            nulls.into_iter().for_each(|i| result.set_null(i, true));
            Ok(())
        }
    }
}

/// `result[i] = f(input[i])` (`UnaryExecutor::Execute`).
pub fn unary<A: NativeType, R: NativeType>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A) -> R,
) {
    let never: Result<(), Infallible> = unary_core(input, result, count, |a| Ok(Some(f(a))));
    let Ok(()) = never;
}

/// [`unary`] of a function that gives the same result for the same value and does nothing else: of a dictionary
/// vector with no more entries than rows (a string column read with its dictionary), `f` runs once per entry and the
/// result is a dictionary vector of the results, with the input's rows.
pub fn unary_pure<A: NativeType, R: NativeType>(input: &Vector, result: &mut Vector, count: usize, f: impl Fn(A) -> R) {
    if let Some((dictionary, child)) = input.dictionary()
        && child.vector_type() == VectorType::Flat
        && let Some(indices) = dictionary.indices()
        && indices.len() >= count
    {
        let entries = max_index(&indices[..count]) as usize + 1;
        if count > 0 && entries <= count {
            let mut values = Vector::new(result.logical_type().clone(), entries.max(1));
            unary(child, &mut values, entries, &f);
            values.slice(dictionary, count);
            *result = values;
            return;
        }
    }
    unary(input, result, count, f);
}

/// Like [`unary`], but `f` may return `None` to make a row NULL.
pub fn unary_nullable<A: NativeType, R: NativeType>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A) -> Option<R>,
) {
    let never: Result<(), Infallible> = unary_core(input, result, count, |a| Ok(f(a)));
    let Ok(()) = never;
}

/// Like [`unary_nullable`], but `f` may fail; the first error stops execution.
pub fn unary_fallible<A: NativeType, R: NativeType>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    f: impl FnMut(A) -> Result<Option<R>>,
) -> Result<()> {
    unary_core(input, result, count, f)
}

/// Intersection of two validity masks over `count` rows.
fn and_validity(a: &ValidityMask, b: &ValidityMask, count: usize) -> ValidityMask {
    let mut m = a.slice(0, count);
    m.and_with(b);
    m
}

/// The core binary loop. `f` returns `Ok(None)` to produce NULL.
fn binary_core<A, B, R, E>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A, B) -> Result<Option<R>, E>,
) -> Result<(), E>
where
    A: NativeType,
    B: NativeType,
    R: NativeType,
{
    use VectorType::{Constant, Flat};
    let (lt, rt) = (left.vector_type(), right.vector_type());
    if lt == Constant && rt == Constant {
        prepare_constant(result);
        if left.is_constant_null() || right.is_constant_null() {
            result.set_null(0, true);
            return Ok(());
        }
        match f(left.data::<A>()[0], right.data::<B>()[0])? {
            Some(r) => result.data_mut::<R>()[0] = r,
            None => result.set_null(0, true),
        }
        return Ok(());
    }
    // A constant NULL on either side makes every row NULL (`ExecuteConstant`/`ExecuteFlat`).
    if (lt == Constant && left.is_constant_null()) || (rt == Constant && right.is_constant_null()) {
        prepare_constant(result);
        result.set_null(0, true);
        return Ok(());
    }
    result.prepare_flat(count);
    let mut nulls = Vec::new();
    if matches!((lt, rt), (Flat | Constant, Flat | Constant)) {
        let validity = match (lt, rt) {
            (Flat, Flat) => and_validity(left.validity(), right.validity(), count),
            (Flat, _) => left.validity().slice(0, count),
            _ => right.validity().slice(0, count),
        };
        let (a, b) = (left.data::<A>(), right.data::<B>());
        {
            let out = result.data_mut::<R>();
            // Specialize on which side is constant so the hot loop has no per-row branching.
            match (lt, rt) {
                (Flat, Flat) => for_each_valid(&validity, count, |i| {
                    match f(a[i], b[i])? {
                        Some(r) => out[i] = r,
                        None => nulls.push(i),
                    }
                    Ok(())
                })?,
                (Flat, _) => {
                    let b0 = b[0];
                    for_each_valid(&validity, count, |i| {
                        match f(a[i], b0)? {
                            Some(r) => out[i] = r,
                            None => nulls.push(i),
                        }
                        Ok(())
                    })?
                }
                _ => {
                    let a0 = a[0];
                    for_each_valid(&validity, count, |i| {
                        match f(a0, b[i])? {
                            Some(r) => out[i] = r,
                            None => nulls.push(i),
                        }
                        Ok(())
                    })?
                }
            }
        }
        *result.validity_mut() = validity;
    } else {
        let (lu, ru) = (left.to_unified(count), right.to_unified(count));
        let (a, b) = (lu.data::<A>(), ru.data::<B>());
        let out = result.data_mut::<R>();
        // no NULL on either side: a loop for the kind of selection of each, with no check of a row's validity
        if lu.validity.all_valid() && ru.validity.all_valid() {
            use crate::vector::SelectionVector::{Identity, Zero};
            macro_rules! each {
                ($left:expr, $right:expr) => {{
                    for (i, slot) in out.iter_mut().enumerate().take(count) {
                        match f(a[$left(i)], b[$right(i)])? {
                            Some(r) => *slot = r,
                            None => nulls.push(i),
                        }
                    }
                }};
            }
            match ((&lu.sel, lu.sel.indices()), (&ru.sel, ru.sel.indices())) {
                ((_, Some(x)), (_, Some(y))) => each!(|i: usize| x[i] as usize, |i: usize| y[i] as usize),
                ((_, Some(x)), (Identity, _)) => each!(|i: usize| x[i] as usize, |i: usize| i),
                ((Identity, _), (_, Some(y))) => each!(|i: usize| i, |i: usize| y[i] as usize),
                ((_, Some(x)), (Zero, _)) => each!(|i: usize| x[i] as usize, |_| 0),
                ((Zero, _), (_, Some(y))) => each!(|_| 0, |i: usize| y[i] as usize),
                ((left, _), (right, _)) => each!(|i: usize| left.get(i), |i: usize| right.get(i)),
            }
            nulls.into_iter().for_each(|i| result.set_null(i, true));
            return Ok(());
        }
        for (i, slot) in out.iter_mut().enumerate().take(count) {
            let (li, ri) = (lu.sel.get(i), ru.sel.get(i));
            if !lu.validity.is_valid(li) || !ru.validity.is_valid(ri) {
                nulls.push(i);
                continue;
            }
            match f(a[li], b[ri])? {
                Some(r) => *slot = r,
                None => nulls.push(i),
            }
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
    Ok(())
}

/// `result[i] = f(left[i], right[i])` (`BinaryExecutor::Execute`).
pub fn binary<A: NativeType, B: NativeType, R: NativeType>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A, B) -> R,
) {
    let never: Result<(), Infallible> = binary_core(left, right, result, count, |a, b| Ok(Some(f(a, b))));
    let Ok(()) = never;
}

/// Like [`binary`], but `f` may return `None` to make a row NULL.
pub fn binary_nullable<A: NativeType, B: NativeType, R: NativeType>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A, B) -> Option<R>,
) {
    let never: Result<(), Infallible> = binary_core(left, right, result, count, |a, b| Ok(f(a, b)));
    let Ok(()) = never;
}

/// Like [`binary_nullable`], but `f` may fail (e.g. overflow); the first error stops execution.
/// [`binary`] of an operation that can't fail and gives a value for any operands: over flat or constant vectors,
/// one pass over the rows that the compiler can vectorize, `f` run on NULL rows too, whose results nothing reads.
/// Other vectors go through [`binary`].
pub fn binary_simple<A: NativeType, B: NativeType, R: NativeType>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    f: impl Fn(A, B) -> R,
) {
    use VectorType::{Constant, Flat};
    let (lt, rt) = (left.vector_type(), right.vector_type());
    let flat_or_constant =
        matches!((lt, rt), (Flat | Constant, Flat | Constant)) && !(lt == Constant && rt == Constant);
    let constant_null = (lt == Constant && left.is_constant_null()) || (rt == Constant && right.is_constant_null());
    if !flat_or_constant || constant_null {
        return binary(left, right, result, count, f);
    }
    result.prepare_flat(count);
    let validity = match (lt, rt) {
        (Flat, Flat) => and_validity(left.validity(), right.validity(), count),
        (Flat, _) => left.validity().slice(0, count),
        _ => right.validity().slice(0, count),
    };
    let (a, b) = (left.data::<A>(), right.data::<B>());
    let out = &mut result.data_mut::<R>()[..count];
    let (a, b) = match (lt, rt) {
        (Flat, Flat) => (Operand::Rows(&a[..count]), Operand::Rows(&b[..count])),
        (Flat, _) => (Operand::Rows(&a[..count]), Operand::Same(b[0])),
        _ => (Operand::Same(a[0]), Operand::Rows(&b[..count])),
    };
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if crate::simd::has_avx512() {
        // SAFETY: the processor has the AVX-512 features `fill_binary_avx512` is compiled for (`has_avx512`).
        unsafe { fill_binary_avx512(out, a, b, &f) };
        *result.validity_mut() = validity;
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if crate::simd::has_x86_64_v3() {
        // SAFETY: the processor has x86-64-v3, all that `fill_binary_v3` is compiled for.
        unsafe { fill_binary_v3(out, a, b, &f) };
        *result.validity_mut() = validity;
        return;
    }
    fill_binary(out, a, b, &f);
    *result.validity_mut() = validity;
}

/// An operand of [`fill_binary`]: a value for each row, or one for all.
#[derive(Clone, Copy)]
enum Operand<'a, T> {
    Rows(&'a [T]),
    Same(T),
}

/// `out[i] = f(a[i], b[i])`, in a loop the compiler vectorizes; one of the two has rows.
#[inline(always)]
fn fill_binary<A: NativeType, B: NativeType, R: NativeType>(
    out: &mut [R],
    a: Operand<'_, A>,
    b: Operand<'_, B>,
    f: &impl Fn(A, B) -> R,
) {
    match (a, b) {
        (Operand::Rows(a), Operand::Rows(b)) => {
            for ((slot, &x), &y) in out.iter_mut().zip(a).zip(b) {
                *slot = f(x, y);
            }
        }
        (Operand::Rows(a), Operand::Same(y)) => {
            for (slot, &x) in out.iter_mut().zip(a) {
                *slot = f(x, y);
            }
        }
        (Operand::Same(x), Operand::Rows(b)) => {
            for (slot, &y) in out.iter_mut().zip(b) {
                *slot = f(x, y);
            }
        }
        (Operand::Same(x), Operand::Same(y)) => out.fill(f(x, y)),
    }
}

/// [`fill_binary`] compiled for x86-64-v3: the x86 builds are for any x86-64, whose SSE2 multiplies no 64-bit lanes
/// and has half the width (TPC-H Q1's DECIMAL products and differences at one thread: ~2 ms of 54 without it).
#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt")]
fn fill_binary_v3<A: NativeType, B: NativeType, R: NativeType>(
    out: &mut [R],
    a: Operand<'_, A>,
    b: Operand<'_, B>,
    f: &impl Fn(A, B) -> R,
) {
    fill_binary(out, a, b, f);
}

/// [`fill_binary`] compiled for AVX-512 (x86-64-v4), whose DQ multiplies 64-bit lanes in one instruction.
#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl")]
fn fill_binary_avx512<A: NativeType, B: NativeType, R: NativeType>(
    out: &mut [R],
    a: Operand<'_, A>,
    b: Operand<'_, B>,
    f: &impl Fn(A, B) -> R,
) {
    fill_binary(out, a, b, f);
}

pub fn binary_fallible<A: NativeType, B: NativeType, R: NativeType>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    f: impl FnMut(A, B) -> Result<Option<R>>,
) -> Result<()> {
    binary_core(left, right, result, count, f)
}

/// Applies `f` to the string at every row, producing `R` (e.g. `length(s)`).
pub fn unary_str<R: NativeType>(input: &Vector, result: &mut Vector, count: usize, mut f: impl FnMut(&[u8]) -> R) {
    let u = input.to_unified(count);
    let constant = input.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    if constant {
        prepare_constant(result);
    } else {
        result.prepare_flat(count);
    }
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<R>();
        for (i, slot) in out.iter_mut().enumerate().take(rows) {
            if u.is_valid(i) {
                *slot = f(u.str_at(i));
            } else {
                nulls.push(i);
            }
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
}

/// [`unary_str`] where an inlined string (at most [`StringT::INLINE_LENGTH`] bytes) gives its result from its bytes
/// as the words [`StringT::inlined_words`] reads, and its length, without a copy of any length: `short` for those,
/// `long` for the bytes of the others (e.g. packing a string into an integer). A dictionary of fewer entries than
/// rows works out each entry once.
pub fn unary_short_str<R: NativeType>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut short: impl FnMut(u64, u32, usize) -> R,
    mut long: impl FnMut(&[u8]) -> R,
) {
    if let Some((dictionary, child)) = input.dictionary()
        && child.vector_type() == VectorType::Flat
        && let Some(indices) = dictionary.indices()
        && indices.len() >= count
    {
        let entries = max_index(&indices[..count]) as usize + 1;
        if count > 0 && entries <= count {
            let mut values = Vector::new(result.logical_type().clone(), entries.max(1));
            unary_short_str(child, &mut values, entries, short, long);
            values.slice(dictionary, count);
            *result = values;
            return;
        }
    }
    let u = input.to_unified(count);
    let constant = input.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    if constant {
        prepare_constant(result);
    } else {
        result.prepare_flat(count);
    }
    let strings = u.data::<StringT>();
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<R>();
        for (i, slot) in out.iter_mut().enumerate().take(rows) {
            if !u.is_valid(i) {
                nulls.push(i);
                continue;
            }
            let string = &strings[u.sel.get(i)];
            *slot = match string.inlined_words() {
                Some((low, high)) => short(low, high, string.len()),
                None => long(u.str_at(i)),
            };
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
}

/// Applies `f` to every row, writing a string result. `f` appends the output bytes to the
/// buffer it is given (e.g. `upper(s)`, or casts to VARCHAR).
pub fn unary_to_str<A: NativeType>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A, &mut Vec<u8>),
) {
    let u = input.to_unified(count);
    let a = u.data::<A>();
    write_strings(input.vector_type() == VectorType::Constant, result, count, |i, buf| {
        if !u.is_valid(i) {
            return false;
        }
        f(a[u.sel.get(i)], buf);
        true
    });
}

/// [`unary_to_str`] of strings of at most 16 bytes, which `f` writes at the start of the array it is given, giving
/// their length (e.g. decompressing a string packed in an integer).
pub fn unary_to_short_str<A: NativeType>(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(A, &mut [u8; 16]) -> usize,
) {
    let u = input.to_unified(count);
    let a = u.data::<A>();
    let constant = input.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    result.prepare_flat(rows);
    result.write_short_strs(rows, |i, bytes| u.is_valid(i).then(|| f(a[u.sel.get(i)], bytes)));
    if constant {
        result.set_constant();
    }
}

/// Applies `f` to the string at every row, writing a string result.
pub fn unary_str_to_str(input: &Vector, result: &mut Vector, count: usize, mut f: impl FnMut(&[u8], &mut Vec<u8>)) {
    let u = input.to_unified(count);
    write_strings(input.vector_type() == VectorType::Constant, result, count, |i, buf| {
        if !u.is_valid(i) {
            return false;
        }
        f(u.str_at(i), buf);
        true
    });
}

/// Like [`unary_str_to_str`], but `f` may fail; the first error stops execution.
pub fn unary_str_to_str_fallible(
    input: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(&[u8], &mut Vec<u8>) -> Result<()>,
) -> Result<()> {
    let u = input.to_unified(count);
    let mut error = None;
    write_strings(input.vector_type() == VectorType::Constant, result, count, |i, buf| {
        if error.is_some() || !u.is_valid(i) {
            return false;
        }
        match f(u.str_at(i), buf) {
            Ok(()) => true,
            Err(e) => {
                error = Some(e);
                false
            }
        }
    });
    error.map_or(Ok(()), Err)
}

/// Shared driver for string-producing executors: `produce(i, buf)` fills `buf` with row `i`'s
/// bytes and returns false for NULL.
fn write_strings(constant: bool, result: &mut Vector, count: usize, produce: impl FnMut(usize, &mut Vec<u8>) -> bool) {
    let rows = if constant { 1 } else { count };
    result.prepare_flat(rows);
    result.write_strs(rows, produce);
    if constant {
        result.set_constant();
    }
}

/// Applies `f` to the strings of both inputs, producing `R` (e.g. string comparisons).
pub fn binary_str<R: NativeType>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(&[u8], &[u8]) -> R,
) {
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    let constant = left.vector_type() == VectorType::Constant && right.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    if constant {
        prepare_constant(result);
    } else {
        result.prepare_flat(count);
    }
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<R>();
        for (i, slot) in out.iter_mut().enumerate().take(rows) {
            if lu.is_valid(i) && ru.is_valid(i) {
                *slot = f(lu.str_at(i), ru.str_at(i));
            } else {
                nulls.push(i);
            }
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
}

/// `=` of each string of `input` with `constant` (`<>` where `equal` is false), into a BOOLEAN `result`, NULL where
/// the string is (`string_t::operator==`): of a constant short enough to be inlined, a string's length and inlined
/// words decide it; of a longer one, its bytes are read only where its length and first four bytes match.
pub fn equals_str(input: &Vector, constant: &[u8], result: &mut Vector, count: usize, equal: bool) {
    let u = input.to_unified(count);
    result.prepare_flat(count);
    let strings = u.data::<StringT>();
    let length = constant.len();
    {
        let out = result.data_mut::<bool>();
        match (length <= StringT::INLINE_LENGTH)
            .then(|| StringT::inlined(constant).inlined_words())
            .flatten()
        {
            Some(words) => {
                for (i, slot) in out[..count].iter_mut().enumerate() {
                    let string = &strings[u.sel.get(i)];
                    *slot = (string.len() == length && string.inlined_words() == Some(words)) == equal;
                }
            }
            None => {
                let prefix = [constant[0], constant[1], constant[2], constant[3]];
                for (i, slot) in out[..count].iter_mut().enumerate() {
                    let string = &strings[u.sel.get(i)];
                    let same =
                        string.len() == length && string.prefix() == prefix && u.is_valid(i) && u.str_at(i) == constant;
                    *slot = same == equal;
                }
            }
        }
    }
    if !u.validity.all_valid() {
        (0..count)
            .filter(|&i| !u.is_valid(i))
            .for_each(|i| result.set_null(i, true));
    }
}

/// [`binary_str`] for an `f` that can fail: the first error stops it and is returned.
pub fn binary_str_fallible<R: NativeType>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<R>,
) -> Result<()> {
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    let constant = left.vector_type() == VectorType::Constant && right.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    if constant {
        prepare_constant(result);
    } else {
        result.prepare_flat(count);
    }
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<R>();
        for (i, slot) in out.iter_mut().enumerate().take(rows) {
            if lu.is_valid(i) && ru.is_valid(i) {
                *slot = f(lu.str_at(i), ru.str_at(i))?;
            } else {
                nulls.push(i);
            }
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
    Ok(())
}

/// The rows of `input[0..count]` for which `pred` holds (NULLs never match), as a selection
/// and its length (`UnaryExecutor::Select`). Filters use this to slice their chunk.
pub fn select<A: NativeType>(
    input: &Vector,
    count: usize,
    mut pred: impl FnMut(A) -> bool,
) -> (SelectionVector, usize) {
    let mut sel = vec![0u32; count];
    let mut n = 0;
    // a flat vector without NULLs, with a mask or without
    if input.vector_type() == VectorType::Flat && input.validity().count_valid(count) == count {
        // Branchless: always write the index, advance only on a match.
        for (i, &a) in input.data::<A>()[..count].iter().enumerate() {
            sel[n] = i as u32;
            n += usize::from(pred(a));
        }
    } else if let Some((dictionary, child)) = input.dictionary()
        && child.vector_type() == VectorType::Flat
        && let Some(indices) = dictionary.indices()
        && indices.len() >= count
        && count > 0
    {
        // a test of a string column read with its dictionary, whose entries have its results: whether each entry
        // passes, once, which the rows look up
        let entries = max_index(&indices[..count]) as usize + 1;
        let (a, validity) = (child.data::<A>(), child.validity());
        if entries <= count {
            let passes: Vec<u8> = (0..entries)
                .map(|entry| u8::from(validity.is_valid(entry) && pred(a[entry])))
                .collect();
            for (i, &index) in indices[..count].iter().enumerate() {
                sel[n] = i as u32;
                n += usize::from(passes[index as usize]);
            }
        } else {
            for (i, &index) in indices[..count].iter().enumerate() {
                let index = index as usize;
                sel[n] = i as u32;
                n += usize::from(validity.is_valid(index) && pred(a[index]));
            }
        }
    } else {
        let u = input.to_unified(count);
        let a = u.data::<A>();
        for i in 0..count {
            let idx = u.sel.get(i);
            sel[n] = i as u32;
            n += usize::from(u.validity.is_valid(idx) && pred(a[idx]));
        }
    }
    sel.truncate(n);
    (SelectionVector::from_vec(sel), n)
}

/// Like [`select`], over two inputs (`BinaryExecutor::Select`).
pub fn select_binary<A: NativeType, B: NativeType>(
    left: &Vector,
    right: &Vector,
    count: usize,
    mut pred: impl FnMut(A, B) -> bool,
) -> (SelectionVector, usize) {
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    let (a, b) = (lu.data::<A>(), ru.data::<B>());
    let mut sel = Vec::with_capacity(count);
    for i in 0..count {
        let (li, ri) = (lu.sel.get(i), ru.sel.get(i));
        if lu.validity.is_valid(li) && ru.validity.is_valid(ri) && pred(a[li], b[ri]) {
            sel.push(i as u32);
        }
    }
    let n = sel.len();
    (SelectionVector::from_vec(sel), n)
}

#[cfg(test)]
mod tests;
