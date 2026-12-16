// Ported from cpp-baseline/src/common/types/vector_cache.cpp @ rust-port-baseline

use super::{Aux, Repr, ValidityMask, Vector};
use crate::types::LogicalType;
use std::sync::Arc;

/// `VectorCache`: the buffer of the vector a scan made last, for its next vector once nothing else holds it,
/// rather than a new buffer for every chunk. C++ resets a chunk to its cache when the chunk comes back; here the
/// cache keeps a clone of what it handed out, and takes the buffer back when that clone is the only one left.
#[derive(Debug, Default)]
pub struct VectorCache {
    last: Option<Vector>,
}

impl VectorCache {
    /// A flat vector of `ty` with room for `capacity` rows, all valid. In the buffer of the last vector when that
    /// is free, with whatever values it held: the caller writes the rows it uses. Numbers only; other types, and
    /// a buffer something still holds, get a new vector.
    pub fn take(&mut self, ty: &LogicalType, capacity: usize) -> Vector {
        if let Some(mut vector) = self.last.take()
            && vector.ty == *ty
            && vector.auxiliary.is_none()
            && let Repr::Flat(flat) = &mut vector.repr
            && matches!(flat.aux, Aux::None)
            && flat.capacity >= capacity
            && Arc::get_mut(&mut flat.data).is_some()
        {
            flat.validity = ValidityMask::new(flat.capacity);
            vector.shredded = false;
            return vector;
        }
        Vector::new(ty.clone(), capacity)
    }

    /// Remembers `vector`, the one [`Self::take`] gave, as handed out.
    pub fn keep(&mut self, vector: &Vector) {
        self.last = Some(vector.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vector_goes_back_into_its_buffer_once_nothing_holds_it() {
        let ty = LogicalType::BIGINT;
        let mut cache = VectorCache::default();
        let mut first = cache.take(&ty, 2048);
        first.data_mut::<i64>()[0] = 7;
        first.set_null(1, true);
        cache.keep(&first);
        let address = first.data::<i64>().as_ptr();

        // still held: a buffer of its own
        let mut second = cache.take(&ty, 2048);
        assert_ne!(second.data::<i64>().as_ptr(), address);
        assert_eq!(first.data::<i64>()[0], 7);
        second.data_mut::<i64>()[0] = 8;
        cache.keep(&second);
        let reused = second.data::<i64>().as_ptr();
        drop(second);

        // let go: the same buffer, all rows valid again
        let mut third = cache.take(&ty, 2048);
        third.data_mut::<i64>()[0] = 9;
        assert_eq!(third.data::<i64>().as_ptr(), reused);
        assert!(third.is_valid(1));
        cache.keep(&third);
        drop(first);

        // of another type, or more rows than it has room for: a new vector
        drop(third);
        let wider = cache.take(&ty, 4096);
        assert!(wider.capacity() >= 4096);
        cache.keep(&wider);
        drop(wider);
        let other = cache.take(&LogicalType::DOUBLE, 16);
        assert_eq!(other.logical_type(), &LogicalType::DOUBLE);
    }
}
