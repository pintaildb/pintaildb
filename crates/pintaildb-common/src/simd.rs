//! The x86-64 levels the hot loops are compiled for besides the plain one, and a way to run a closure compiled for the
//! highest the processor has.
//!
//! The x86 builds are for any x86-64 (SSE2), which has no 64-bit lane multiply, no `u32` maximum, no variable shift
//! of each lane, no POPCNT and only shifts by the CL register. A loop that has a copy for x86-64-v3 (AVX2, BMI1, BMI2,
//! FMA, F16C, LZCNT, MOVBE, POPCNT: Intel since 2013, AMD since 2015) or x86-64-v4 (v3 and AVX-512 F, BW, DQ, VL)
//! runs that copy where the processor has it. Elsewhere, under Miri and on other processors, the plain code runs.
//! `PINTAILDB_SIMD=v3` or `PINTAILDB_SIMD=any` in the environment keeps to that level at most; `PINTAILDB_SIMD=vbmi`
//! keeps the compiled copies to v3 but runs the hand-written VBMI kernels ([`has_avx512_vbmi`]).

/// An x86-64 level a copy of a loop is compiled for: each has all of those below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Any x86-64, or another processor.
    Any,
    /// x86-64-v3: AVX2, BMI1, BMI2, FMA, F16C, LZCNT, MOVBE and POPCNT.
    V3,
    /// x86-64-v4: v3 and AVX-512 F, BW, DQ and VL.
    V4,
}

/// The highest level the processor has, found once.
#[inline]
pub fn level() -> Level {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        use std::sync::atomic::{AtomicU8, Ordering};
        // 0 until it is found, then 1 + the level
        static FOUND: AtomicU8 = AtomicU8::new(0);
        match FOUND.load(Ordering::Relaxed) {
            1 => Level::Any,
            2 => Level::V3,
            3 => Level::V4,
            _ => {
                let found = detect();
                FOUND.store(found as u8 + 1, Ordering::Relaxed);
                found
            }
        }
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    Level::Any
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[cold]
fn detect() -> Level {
    use std::arch::is_x86_feature_detected as has;
    let v3 = has!("avx2")
        && has!("bmi1")
        && has!("bmi2")
        && has!("fma")
        && has!("f16c")
        && has!("lzcnt")
        && has!("movbe")
        && has!("popcnt");
    let v4 = v3 && has!("avx512f") && has!("avx512bw") && has!("avx512dq") && has!("avx512vl");
    let found = match (v3, v4) {
        (_, true) => Level::V4,
        (true, false) => Level::V3,
        _ => Level::Any,
    };
    // PINTAILDB_SIMD=v3 or any keeps to that level at most, to time or check the copies below the highest; vbmi
    // keeps the compiled copies to v3
    match std::env::var("PINTAILDB_SIMD").as_deref() {
        Ok("any") => Level::Any,
        Ok("v3" | "vbmi") => found.min(Level::V3),
        _ => found,
    }
}

/// Whether the processor has x86-64-v3 (AVX2, BMI2, POPCNT and the rest).
#[inline]
pub fn has_x86_64_v3() -> bool {
    level() >= Level::V3
}

/// Whether the processor has AVX-512 as x86-64-v4 has it (F, BW, DQ and VL), and all of v3.
#[inline]
pub fn has_avx512() -> bool {
    level() == Level::V4
}

/// Whether the processor has x86-64-v4 and AVX-512 VBMI, whose `vpermb` moves bytes anywhere in a 64-byte register
/// (Intel since Ice Lake, AMD since Zen 4; not Skylake-X).
#[inline]
pub fn has_avx512_vbmi() -> bool {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        use std::sync::atomic::{AtomicU8, Ordering};
        // 0 until it is found, then 1 + whether it has it
        static FOUND: AtomicU8 = AtomicU8::new(0);
        match FOUND.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => {
                let found = detect_vbmi();
                FOUND.store(found as u8 + 1, Ordering::Relaxed);
                found
            }
        }
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    false
}

/// [`has_avx512_vbmi`], found: at x86-64-v4, or at v3 with `PINTAILDB_SIMD=vbmi` where the processor has v4.
#[cfg(all(target_arch = "x86_64", not(miri)))]
#[cold]
fn detect_vbmi() -> bool {
    use std::arch::is_x86_feature_detected as has;
    let v4 = has_avx512()
        || (std::env::var("PINTAILDB_SIMD").as_deref() == Ok("vbmi")
            && has_x86_64_v3()
            && has!("avx512f")
            && has!("avx512bw")
            && has!("avx512dq")
            && has!("avx512vl"));
    v4 && has!("avx512vbmi")
}

/// Runs `f` in a copy compiled for the highest level the processor has. What `f` calls that is inlined into it, as
/// a loop's `#[inline(always)]` body is, is compiled for that level too; a function it calls that is not stays plain.
#[inline(always)]
pub fn dispatch<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    match level() {
        // SAFETY: the processor has every feature of x86-64-v4, all that `run_v4` is compiled for.
        Level::V4 => return unsafe { run_v4(f) },
        // SAFETY: the processor has every feature of x86-64-v3, all that `run_v3` is compiled for.
        Level::V3 => return unsafe { run_v3(f) },
        Level::Any => {}
    }
    f()
}

/// [`dispatch`] at a level no higher than `at_most`, as tests do to check each copy.
#[inline(always)]
pub fn dispatch_at<R>(at_most: Level, f: impl FnOnce() -> R) -> R {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    match level().min(at_most) {
        // SAFETY: the processor has every feature of x86-64-v4, all that `run_v4` is compiled for.
        Level::V4 => return unsafe { run_v4(f) },
        // SAFETY: the processor has every feature of x86-64-v3, all that `run_v3` is compiled for.
        Level::V3 => return unsafe { run_v3(f) },
        Level::Any => {}
    }
    let _ = at_most;
    f()
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt")]
fn run_v3<R>(f: impl FnOnce() -> R) -> R {
    f()
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl")]
fn run_v4<R>(f: impl FnOnce() -> R) -> R {
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_ordered_and_found_once() {
        assert!(Level::Any < Level::V3 && Level::V3 < Level::V4);
        assert_eq!(level(), level());
        assert!(!has_avx512() || has_x86_64_v3());
    }

    #[test]
    fn dispatch_runs_the_closure_at_each_level() {
        let sum = |values: &[u64]| {
            values.iter().fold(0u64, |sum, v| {
                sum.wrapping_add(u64::from(v.count_ones()).wrapping_mul(v.wrapping_mul(3)))
            })
        };
        let values: Vec<u64> = (0..1000u64).map(|i| i.wrapping_mul(0x5851_F42D_4C95_7F2D)).collect();
        let expected = sum(&values);
        assert_eq!(dispatch(|| sum(&values)), expected);
        for at_most in [Level::Any, Level::V3, Level::V4] {
            assert_eq!(dispatch_at(at_most, || sum(&values)), expected);
        }
    }
}
