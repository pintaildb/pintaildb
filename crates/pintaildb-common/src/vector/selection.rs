// Ported from cpp-baseline/src/include/pintaildb/common/types/selection_vector.hpp @ rust-port-baseline

use std::sync::Arc;

/// Maps an output row `i` to a source row `get(i)` (`SelectionVector`, `sel_t = uint32_t`).
#[derive(Debug, Clone, Default)]
pub enum SelectionVector {
    /// `get(i) == i` (`incremental_selection`).
    #[default]
    Identity,
    /// `get(i) == 0`: every row reads the first value, as for a constant vector
    /// (`ConstantVector::ZeroSelectionVector`).
    Zero,
    Explicit(Arc<Vec<u32>>),
    /// `get(i) == indices[start + i]`: rows of an explicit selection from `start` on, which share its indices
    /// (`Vector::range` of a dictionary).
    Window {
        indices: Arc<Vec<u32>>,
        start: usize,
    },
}

impl SelectionVector {
    pub fn from_vec(indices: Vec<u32>) -> Self {
        Self::Explicit(Arc::new(indices))
    }

    /// An explicit identity selection of `count` rows, ready to be modified with [`Self::set`].
    pub fn with_capacity(count: usize) -> Self {
        Self::from_vec((0..count as u32).collect())
    }

    #[inline]
    pub fn get(&self, i: usize) -> usize {
        match self {
            Self::Identity => i,
            Self::Zero => 0,
            Self::Explicit(indices) => indices[i] as usize,
            Self::Window { indices, start } => indices[start + i] as usize,
        }
    }

    /// Rows `start..start + count` of this selection, sharing its indices where it has them.
    pub fn window(&self, start: usize, count: usize) -> Self {
        match self {
            Self::Identity => Self::from_vec((start as u32..(start + count) as u32).collect()),
            Self::Zero => Self::Zero,
            Self::Explicit(indices) => Self::Window {
                indices: Arc::clone(indices),
                start,
            },
            Self::Window { indices, start: first } => Self::Window {
                indices: Arc::clone(indices),
                start: first + start,
            },
        }
    }

    pub fn is_identity(&self) -> bool {
        matches!(self, Self::Identity)
    }

    /// Sets `get(i) = index`, materializing an explicit selection if needed.
    pub fn set(&mut self, i: usize, index: u32) {
        // a window keeps its rows past `i`, which no other selection knows apart from `get`
        if let Self::Window { indices, start } = self {
            *self = Self::Explicit(Arc::new(indices[*start..].to_vec()));
        }
        if !matches!(self, Self::Explicit(_)) {
            let current: Vec<u32> = (0..=i).map(|j| self.get(j) as u32).collect();
            *self = Self::Explicit(Arc::new(current));
        }
        let Self::Explicit(indices) = self else { unreachable!() };
        let indices = Arc::make_mut(indices);
        if indices.len() <= i {
            indices.resize(i + 1, 0);
        }
        indices[i] = index;
    }

    /// Whether both select by the same indices in memory, so that they select the same rows.
    pub(super) fn shares_indices(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Explicit(a), Self::Explicit(b)) => Arc::ptr_eq(a, b),
            (Self::Window { indices: a, start: at }, Self::Window { indices: b, start }) => {
                Arc::ptr_eq(a, b) && at == start
            }
            _ => false,
        }
    }

    /// The explicit indices, if any, from the first row on.
    pub fn indices(&self) -> Option<&[u32]> {
        match self {
            Self::Explicit(indices) => Some(indices),
            Self::Window { indices, start } => Some(&indices[*start..]),
            _ => None,
        }
    }

    /// `result.get(i) == self.get(inner.get(i))` for `i < count` (`SelectionVector::Slice`):
    /// applying `inner` to rows that `self` already selects.
    pub fn compose(&self, inner: &SelectionVector, count: usize) -> SelectionVector {
        match (self, inner) {
            (Self::Identity, _) => inner.clone(),
            (Self::Zero, _) => Self::Zero,
            (_, Self::Identity) => self.clone(),
            _ => match (self.indices(), inner.indices()) {
                // the common case, a filter's rows of a dictionary: a gather
                (Some(outer), Some(inner)) => {
                    Self::from_vec(inner[..count].iter().map(|&row| outer[row as usize]).collect())
                }
                _ => Self::from_vec((0..count).map(|i| self.get(inner.get(i)) as u32).collect()),
            },
        }
    }
}

/// The largest of `indices`, 0 for none: how many entries of a dictionary a selection reaches, less one. The x86 builds
/// are for any x86-64, whose SSE2 has no `u32` maximum; where the processor has x86-64-v3 a copy compiled for it takes
/// eight at once (TPC-H Q1 at one thread spent ~4 ms of 54 here without it).
pub fn max_index(indices: &[u32]) -> u32 {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if crate::simd::has_avx512() {
        // SAFETY: the processor has the AVX-512 features `max_index_avx512` is compiled for (`has_avx512`).
        return unsafe { max_index_avx512(indices) };
    }
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    if crate::simd::has_x86_64_v3() {
        // SAFETY: the processor has x86-64-v3, all that `max_index_v3` is compiled for.
        return unsafe { max_index_v3(indices) };
    }
    max_index_any(indices)
}

#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt")]
fn max_index_v3(indices: &[u32]) -> u32 {
    max_index_any(indices)
}

/// [`max_index`] compiled for AVX-512 (x86-64-v4): sixteen at once.
#[cfg(all(target_arch = "x86_64", not(miri)))]
#[target_feature(enable = "avx2,bmi1,bmi2,fma,f16c,lzcnt,movbe,popcnt,avx512f,avx512bw,avx512dq,avx512vl")]
fn max_index_avx512(indices: &[u32]) -> u32 {
    max_index_any(indices)
}

/// A fold of `max`, which vectorizes; `Iterator::max` keeps the position of the largest, a row at a time.
#[inline(always)]
fn max_index_any(indices: &[u32]) -> u32 {
    indices.iter().fold(0, |max, &index| max.max(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_selections() {
        let outer = SelectionVector::from_vec(vec![4, 3, 2, 1, 0]);
        let inner = SelectionVector::from_vec(vec![0, 0, 2]);
        let composed = outer.compose(&inner, 3);
        assert_eq!((0..3).map(|i| composed.get(i)).collect::<Vec<_>>(), [4, 4, 2]);
        assert_eq!(SelectionVector::Identity.compose(&inner, 3).get(2), 2);
        assert_eq!(SelectionVector::Zero.compose(&inner, 3).get(2), 0);
    }

    #[test]
    fn windows_share_their_indices() {
        let sel = SelectionVector::from_vec(vec![9, 8, 7, 6, 5]);
        let window = sel.window(2, 3);
        assert_eq!((0..3).map(|i| window.get(i)).collect::<Vec<_>>(), [7, 6, 5]);
        assert_eq!(window.indices(), Some(&[7, 6, 5][..]));
        let inner = window.window(1, 2);
        assert_eq!((0..2).map(|i| inner.get(i)).collect::<Vec<_>>(), [6, 5]);
        // setting a row of a window keeps the others
        let mut set = window.clone();
        set.set(0, 1);
        assert_eq!((0..3).map(|i| set.get(i)).collect::<Vec<_>>(), [1, 6, 5]);
        assert_eq!((0..3).map(|i| window.get(i)).collect::<Vec<_>>(), [7, 6, 5]);
        let identity = SelectionVector::Identity.window(4, 2);
        assert_eq!((0..2).map(|i| identity.get(i)).collect::<Vec<_>>(), [4, 5]);
        assert_eq!(SelectionVector::Zero.window(3, 2).get(1), 0);
    }

    #[test]
    fn set_materializes() {
        let mut sel = SelectionVector::Identity;
        sel.set(3, 9);
        assert_eq!((0..4).map(|i| sel.get(i)).collect::<Vec<_>>(), [0, 1, 2, 9]);
    }

    #[test]
    fn max_index_is_the_largest_of_any_length() {
        assert_eq!(max_index(&[]), 0);
        for len in [1, 7, 8, 9, 31, 64, 2048, 2051] {
            let mut indices: Vec<u32> = (0..len as u32).map(|i| i.wrapping_mul(2_654_435_761) % 1000).collect();
            let at = len / 2;
            indices[at] = u32::MAX - 3;
            assert_eq!(max_index(&indices), u32::MAX - 3, "{len}");
            indices[at] = 1000;
            assert_eq!(max_index(&indices), 1000, "{len}");
        }
    }

    /// Each copy of `max_index` the processor runs, not only the one `max_index` picks.
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    #[test]
    fn max_index_copies_agree() {
        for len in [0, 1, 15, 16, 17, 63, 2048, 2051] {
            let indices: Vec<u32> = (0..len as u32).map(|i| i.wrapping_mul(2_654_435_761) >> 3).collect();
            let expected = max_index_any(&indices);
            if crate::simd::has_x86_64_v3() {
                // SAFETY: the processor has x86-64-v3.
                assert_eq!(unsafe { max_index_v3(&indices) }, expected, "{len}");
            }
            if crate::simd::has_avx512() {
                // SAFETY: the processor has the features `max_index_avx512` is compiled for.
                assert_eq!(unsafe { max_index_avx512(&indices) }, expected, "{len}");
            }
        }
    }
}
