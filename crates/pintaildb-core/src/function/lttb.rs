// Ported from cpp-baseline/extension/core_functions/aggregate/holistic/lttb.cpp @ rust-port-baseline

//! `lttb(x, y, n)`: Largest Triangle Three Buckets, which reduces a line of points to `n` of them that keep its shape.
//! The points are kept as they come, numbers of the width of their columns, and picked when the state is finalized.

use pintaildb_common::types::{ListEntry, LogicalType, PhysicalType};
use pintaildb_common::vector::{UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};

/// How many points go into one row of a spill file at most.
const PIECE_POINTS: usize = super::kept::PIECE_BYTES / 16;

fn failure() -> Error {
    Error::new(ErrorKind::Internal, "Invalid points of an lttb")
}

/// The coordinates of the points on one axis.
#[derive(Debug, Clone)]
enum Axis {
    Float(Vec<f32>),
    Double(Vec<f64>),
    /// a timestamp
    Int64(Vec<i64>),
}

macro_rules! each_axis {
    ($axis:expr, $values:ident => $result:expr) => {
        match $axis {
            Axis::Float($values) => $result,
            Axis::Double($values) => $result,
            Axis::Int64($values) => $result,
        }
    };
}

impl Axis {
    fn new(physical: PhysicalType) -> Option<Self> {
        Some(match physical {
            PhysicalType::Float => Self::Float(Vec::new()),
            PhysicalType::Double => Self::Double(Vec::new()),
            PhysicalType::Int64 => Self::Int64(Vec::new()),
            _ => return None,
        })
    }

    fn tag(&self) -> u8 {
        match self {
            Self::Float(_) => 0,
            Self::Double(_) => 1,
            Self::Int64(_) => 2,
        }
    }

    fn of_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::Float(Vec::new()),
            1 => Self::Double(Vec::new()),
            2 => Self::Int64(Vec::new()),
            _ => return None,
        })
    }

    fn len(&self) -> usize {
        each_axis!(self, values => values.len())
    }

    /// Adds the value at `index` of the data of `values`.
    #[inline]
    fn push(&mut self, values: &UnifiedFormat, index: usize) {
        match self {
            Self::Float(kept) => kept.push(values.data::<f32>()[index]),
            Self::Double(kept) => kept.push(values.data::<f64>()[index]),
            Self::Int64(kept) => kept.push(values.data::<i64>()[index]),
        }
    }

    fn append(&mut self, other: Self) -> Result<()> {
        match (self, other) {
            (Self::Float(values), Self::Float(others)) => values.extend(others),
            (Self::Double(values), Self::Double(others)) => values.extend(others),
            (Self::Int64(values), Self::Int64(others)) => values.extend(others),
            _ => return Err(failure()),
        }
        Ok(())
    }

    fn put(&self, range: std::ops::Range<usize>, out: &mut Vec<u8>) {
        each_axis!(self, values => values[range].iter().for_each(|value| out.extend_from_slice(&value.to_le_bytes())));
    }

    /// The `count` values [`Self::put`] wrote at the start of `bytes`, which go on after them.
    fn take(tag: u8, count: usize, bytes: &mut &[u8]) -> Result<Self> {
        let mut axis = Self::of_tag(tag).ok_or_else(failure)?;
        let width = if tag == 0 { 4 } else { 8 };
        let (taken, rest) = count
            .checked_mul(width)
            .and_then(|len| bytes.split_at_checked(len))
            .ok_or_else(failure)?;
        *bytes = rest;
        match &mut axis {
            Self::Float(values) => values.extend(taken.as_chunks().0.iter().map(|&value| f32::from_le_bytes(value))),
            Self::Double(values) => values.extend(taken.as_chunks().0.iter().map(|&value| f64::from_le_bytes(value))),
            Self::Int64(values) => values.extend(taken.as_chunks().0.iter().map(|&value| i64::from_le_bytes(value))),
        }
        Ok(axis)
    }

    /// The values `picked` names (all if `None`) into `column`, from its row `at` on, which has room for them.
    fn write(&self, picked: Option<&[usize]>, column: &mut Vector, at: usize) {
        macro_rules! write {
            ($values:expr, $t:ty) => {
                match picked {
                    None => column.data_mut::<$t>()[at..at + $values.len()].copy_from_slice($values),
                    Some(picked) => {
                        let out = &mut column.data_mut::<$t>()[at..at + picked.len()];
                        out.iter_mut()
                            .zip(picked)
                            .for_each(|(out, &point)| *out = $values[point]);
                    }
                }
            };
        }
        match self {
            Self::Float(values) => write!(values, f32),
            Self::Double(values) => write!(values, f64),
            Self::Int64(values) => write!(values, i64),
        }
    }
}

/// `LTTBAxis`: a coordinate as a double. A timestamp is taken from `origin`, the first one, as the nanoseconds since 1970
/// do not fit the 53 bits a double has; where the origin lies does not change the area of a triangle.
trait Coordinate: Copy {
    fn relative_to(self, origin: Self) -> f64;
}

impl Coordinate for f32 {
    #[inline]
    fn relative_to(self, _: Self) -> f64 {
        f64::from(self)
    }
}

impl Coordinate for f64 {
    #[inline]
    fn relative_to(self, _: Self) -> f64 {
        self
    }
}

impl Coordinate for i64 {
    #[inline]
    fn relative_to(self, origin: Self) -> f64 {
        // (infinity is the greatest of all, so that the difference may not fit)
        (i128::from(self) - i128::from(origin)) as f64
    }
}

/// The loop of `LTTBFinalize`: which `n` of the points, more than `n`, to keep.
fn pick<X: Coordinate, Y: Coordinate>(xs: &[X], ys: &[Y], n: usize) -> Vec<usize> {
    let count = xs.len();
    if n < 3 {
        return vec![0, count - 1];
    }
    let point = |at: usize| (xs[at].relative_to(xs[0]), ys[at].relative_to(ys[0]));
    // the first and the last point have a bucket of their own; the others share the n - 2 between
    let width = (count - 2) as f64 / (n - 2) as f64;
    let bucket = |at: usize| (at as f64 * width).floor() as usize + 1;
    let mut picked = Vec::with_capacity(n);
    picked.push(0);
    let mut before = 0;
    for at in 1..n - 1 {
        // the average of the next bucket, which has at least one point, as there are more than n
        let next = bucket(at)..bucket(at + 1).min(count);
        let points = next.len() as f64;
        let (mut next_x, mut next_y) = (0.0, 0.0);
        for (x, y) in next.map(point) {
            next_x += x;
            next_y += y;
        }
        next_x /= points;
        next_y /= points;
        // the point of this bucket that makes the largest triangle with it and the point picked before
        let (before_x, before_y) = point(before);
        let current = bucket(at - 1)..bucket(at).min(count);
        let (mut largest, mut best) = (-1.0, current.start);
        for candidate in current {
            let (x, y) = point(candidate);
            let area = ((before_x - next_x) * (y - before_y) - (before_x - x) * (next_y - before_y)).abs() * 0.5;
            if area > largest {
                (largest, best) = (area, candidate);
            }
        }
        picked.push(best);
        before = best;
    }
    picked.push(count - 1);
    picked
}

/// The state of an `lttb`: its points that have no NULL, in the order they came.
#[derive(Debug, Clone)]
pub struct Points {
    xs: Axis,
    ys: Axis,
    /// how many to pick; `usize::MAX` of a state to export, which has all
    target: usize,
}

impl Points {
    /// Of coordinates of these types.
    pub fn new(x: PhysicalType, y: PhysicalType, target: usize) -> Result<Self> {
        Ok(Self {
            xs: Axis::new(x).ok_or_else(failure)?,
            ys: Axis::new(y).ok_or_else(failure)?,
            target,
        })
    }

    pub fn len(&self) -> usize {
        self.xs.len()
    }

    pub fn target(&self) -> usize {
        self.target
    }

    /// How many points the result has.
    pub fn picked(&self) -> usize {
        self.len().min(self.target)
    }

    /// Adds the point of row `row`, neither coordinate of which is NULL.
    #[inline]
    pub fn push(&mut self, x: &UnifiedFormat, y: &UnifiedFormat, row: usize) {
        self.xs.push(x, x.sel.get(row));
        self.ys.push(y, y.sel.get(row));
    }

    pub fn append(&mut self, other: Self) -> Result<()> {
        self.xs.append(other.xs)?;
        self.ys.append(other.ys)
    }

    /// Writes the points from `from` on that go together into one piece, and says how many they are.
    pub fn put(&self, out: &mut Vec<u8>, from: usize) -> usize {
        let count = (self.len() - from).min(PIECE_POINTS);
        out.extend_from_slice(&(self.target as u64).to_le_bytes());
        out.extend_from_slice(&(count as u64).to_le_bytes());
        out.extend([self.xs.tag(), self.ys.tag()]);
        self.xs.put(from..from + count, out);
        self.ys.put(from..from + count, out);
        count
    }

    /// The points [`Self::put`] wrote as `bytes`.
    pub fn take(bytes: &[u8]) -> Result<Self> {
        let (&target, bytes) = bytes.split_first_chunk().ok_or_else(failure)?;
        let (&count, bytes) = bytes.split_first_chunk().ok_or_else(failure)?;
        let (&[x, y], mut bytes) = bytes.split_first_chunk().ok_or_else(failure)?;
        let count = u64::from_le_bytes(count) as usize;
        Ok(Self {
            xs: Axis::take(x, count, &mut bytes)?,
            ys: Axis::take(y, count, &mut bytes)?,
            target: u64::from_le_bytes(target) as usize,
        })
    }

    /// The result, [`Self::picked`] points, into `child`, a vector of STRUCTs with room for them from its row `at` on.
    pub fn write(&self, child: &mut Vector, at: usize) {
        let picked = (self.len() > self.target)
            .then(|| each_axis!(&self.xs, xs => each_axis!(&self.ys, ys => pick(xs, ys, self.target))));
        if let [x, y] = child.struct_children_mut() {
            self.xs.write(picked.as_deref(), x, at);
            self.ys.write(picked.as_deref(), y, at);
        }
    }
}

/// The points each of the first `count` exported states of `states` lists, which are to give `target`; `None` for one
/// without any. A state that was made from a list may have NULLs, which are left out (`LTTBDropNullPoints`).
pub fn read_states(states: &Vector, count: usize, target: usize) -> Result<Vec<Option<Points>>> {
    let mut lists = states.clone();
    lists.flatten(count);
    let size = lists.list_size();
    let mut points = lists.list_child().clone();
    points.flatten(size);
    let [x, y] = points.struct_children() else {
        return Err(failure());
    };
    let (physical_x, physical_y) = (x.physical_type(), y.physical_type());
    let (x, y) = (x.to_unified(size), y.to_unified(size));
    let entries = lists.data::<ListEntry>();
    (0..count)
        .map(|row| {
            if !lists.validity().is_valid(row) {
                return Ok(None);
            }
            let mut read = Points::new(physical_x, physical_y, target)?;
            let entry = entries[row];
            for at in entry.offset as usize..(entry.offset + entry.length) as usize {
                if points.validity().is_valid(at) && x.is_valid(at) && y.is_valid(at) {
                    read.push(&x, &y, at);
                }
            }
            Ok((read.len() > 0).then_some(read))
        })
        .collect()
}

/// How many points an `lttb` gives, by its third argument; an error if that is none it takes.
pub fn target_of(n: &pintaildb_common::value::Value) -> Result<usize> {
    let binder = |message: &str| Error::new(ErrorKind::Binder, format!("lttb: the number of points {message}"));
    if n.is_null() {
        return Err(binder("must not be NULL"));
    }
    let n = crate::execution::parquet::cast_value(n, &LogicalType::BIGINT)?;
    match n.as_i128().and_then(|n| usize::try_from(n).ok()) {
        Some(n) if n >= 2 => Ok(n),
        _ => Err(binder("must be at least 2")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(count: usize, target: usize) -> Points {
        Points {
            xs: Axis::Int64((0..count as i64).collect()),
            ys: Axis::Float((0..count).map(|at| ((at * 37) % 101) as f32).collect()),
            target,
        }
    }

    #[test]
    fn picks_ends_and_corners() {
        let xs: Vec<f64> = (0..10).map(f64::from).collect();
        let ys: Vec<f64> = xs.iter().map(|x| x * x).collect();
        assert_eq!(pick(&xs, &ys, 5), [0, 2, 5, 7, 9]);
        assert_eq!(pick(&xs, &ys, 4), [0, 3, 6, 9]);
        assert_eq!(pick(&xs, &ys, 2), [0, 9]);
        // (no area is larger than another where one is NaN: the first of each bucket)
        assert_eq!(pick(&xs, &[f64::NAN; 10], 4), [0, 1, 5, 9]);
    }

    #[test]
    fn far_timestamps_pick_as_near_ones() {
        let near: Vec<i64> = (0..100).collect();
        let far: Vec<i64> = near.iter().map(|x| x + 1_577_836_800_000_000_000).collect();
        let ys: Vec<f64> = near
            .iter()
            .map(|&x| if x == 37 { 1000.0 } else { (x % 7) as f64 })
            .collect();
        let picked = pick(&near, &ys, 10);
        assert_eq!(pick(&far, &ys, 10), picked);
        assert!(picked.contains(&37));
        // the infinities are as far apart as an i64 can say, and more
        assert_eq!(pick(&[i64::MIN, 0, 1, i64::MAX], &[0.0, 1.0, 5.0, 0.0], 3).len(), 3);
    }

    #[test]
    fn pieces_are_the_points() {
        let whole = points(2 * PIECE_POINTS + 5, 7);
        let (mut from, mut pieces, mut read) = (0, 0, None::<Points>);
        while from < whole.len() {
            let mut bytes = Vec::new();
            from += whole.put(&mut bytes, from);
            pieces += 1;
            let piece = Points::take(&bytes).unwrap();
            assert!(Points::take(&bytes[..bytes.len() - 1]).is_err());
            match &mut read {
                None => read = Some(piece),
                Some(read) => read.append(piece).unwrap(),
            }
        }
        assert_eq!(pieces, 3);
        assert_eq!(format!("{:?}", read.unwrap()), format!("{whole:?}"));
    }
}
