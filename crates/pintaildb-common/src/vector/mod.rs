// Ported from cpp-baseline/src/common/types/vector.cpp and cpp-baseline/src/include/pintaildb/common/types/vector.hpp
// @ rust-port-baseline

mod bit_lookup;
mod buffer;
mod cache;
mod chunk;
pub mod codec;
mod copy;
mod gather;
mod interleave;
mod selection;
mod shared_strs;
mod validity;

pub use bit_lookup::{bitmap_mask, bitmap_masks};
pub use buffer::StringBuffer;
pub use cache::VectorCache;
pub use chunk::DataChunk;
pub use copy::StringCopy;
pub use gather::ChunkRows;
pub use selection::{SelectionVector, max_index};
pub use shared_strs::{SharedStr, SharedStrs, TextRun};
pub use validity::ValidityMask;

use crate::types::{Interval, ListEntry, LogicalType, NativeType, PhysicalType, StringT};
use crate::value::{Value, ValueData};
use crate::{Error, ErrorKind, Result};
use buffer::DataBuffer;
pub(crate) use buffer::Slots;
use std::sync::Arc;

/// How a vector stores its rows (`VectorType`). FSST and shredded vectors are storage-level
/// encodings that arrive with the storage engine (Phase 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorType {
    /// One value per row.
    Flat,
    /// A single value that every row shares.
    Constant,
    /// Rows select values from a child vector through a [`SelectionVector`].
    Dictionary,
    /// `start + i * increment` (integral types only).
    Sequence,
}

/// The values of a flat or constant vector, plus whatever nested or string data they reference.
#[derive(Debug, Clone)]
struct Flat {
    data: Arc<DataBuffer>,
    validity: ValidityMask,
    aux: Aux,
    capacity: usize,
}

#[derive(Debug, Clone)]
enum Aux {
    None,
    Strings(Arc<StringBuffer>),
    /// LIST/MAP: the entries index into `child`, whose first `size` rows are in use.
    List {
        child: Box<Vector>,
        size: usize,
    },
    Struct(Vec<Vector>),
    /// ARRAY: row `i` is child rows `i * size .. (i + 1) * size`.
    Array(Box<Vector>),
}

#[derive(Debug, Clone)]
enum Repr {
    Flat(Flat),
    Constant(Flat),
    /// `hashes`, when set, caches the hash of every row of `child`, which the dictionary never changes
    Dictionary {
        sel: SelectionVector,
        child: Box<Vector>,
        hashes: Option<Arc<DictionaryHashes>>,
    },
    Sequence {
        start: i64,
        increment: i64,
    },
}

/// A string that [`Vector::write_made_strs`] writes.
pub enum MadeStr<F> {
    /// one of at most [`StringT::INLINE_LENGTH`] bytes: these as a little-endian number, the others zero, and how many
    /// they are. It stays in registers: a string read back whole just after its parts were written waits for them.
    Inlined(u128, usize),
    /// one of as many bytes, which the function writes over zeros
    Written(usize, F),
}

/// What tells a function, what it gave for the rows of a dictionary's child, and the cache that stands for that.
type Derived = (Box<[u8]>, Vector, Arc<DictionaryHashes>);

/// The hashes of the rows of a dictionary's child, computed the first time they are asked for and shared by
/// every slice of the dictionary (`DictionaryVector::GetCachedHashes`).
#[derive(Debug)]
pub struct DictionaryHashes {
    /// what no other cache has, also after this one is gone
    id: u64,
    rows: usize,
    /// how many rows have one of the child's, all slices together, as far as known, or else `usize::MAX`
    uses: usize,
    /// the rows hashed without the cache so far
    asked: std::sync::atomic::AtomicUsize,
    hashes: std::sync::OnceLock<Vec<u64>>,
    /// what functions gave for every row of the child, by what tells the function, each with a cache of its own
    derived: std::sync::Mutex<Vec<Derived>>,
}

impl DictionaryHashes {
    /// The most vectors [`Self::derived`] keeps, which are looked through one by one.
    const MAX_DERIVED: usize = 64;

    /// A cache for a child of `rows` rows.
    pub fn new(rows: usize) -> Arc<Self> {
        Self::with_uses(rows, usize::MAX)
    }

    /// [`Self::new`] where all slices of the dictionary together have `uses` rows, for [`Self::worth_deriving`].
    pub fn with_uses(rows: usize, uses: usize) -> Arc<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Arc::new(DictionaryHashes {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            rows,
            uses,
            asked: std::sync::atomic::AtomicUsize::new(0),
            hashes: std::sync::OnceLock::new(),
            derived: std::sync::Mutex::default(),
        })
    }

    /// The flat vector that `compute` gives for the rows of the child, which it is asked for once per `name`, and the
    /// cache that stands for it (`ExecuteFunctionState::output_dictionary`). `compute` must depend on nothing but the
    /// child and `name`. `None` for another `name` once there are [`Self::MAX_DERIVED`].
    pub fn derived(
        &self,
        name: &[u8],
        compute: impl FnOnce() -> crate::Result<Vector>,
    ) -> crate::Result<Option<(Vector, Arc<DictionaryHashes>)>> {
        let mut derived = self.derived.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, values, cache)) = derived.iter().find(|(known, ..)| **known == *name) {
            return Ok(Some((values.clone(), cache.clone())));
        }
        if derived.len() >= Self::MAX_DERIVED {
            return Ok(None);
        }
        let (values, cache) = (compute()?, Self::with_uses(self.rows, self.uses));
        derived.push((name.into(), values.clone(), cache.clone()));
        Ok(Some((values, cache)))
    }

    /// The number of rows of the child.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// A number no other cache has or had, for the name of something derived from several.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether hashing `count` more rows should fill the cache: once the rows asked for reach half of the child's,
    /// so that a large child of which only a few rows are hashed is not hashed whole.
    pub fn worth_filling(&self, count: usize) -> bool {
        let asked = self.asked.fetch_add(count, std::sync::atomic::Ordering::Relaxed) + count;
        asked >= self.rows / 2
    }

    /// Whether a function of `count` more rows should be worked out for every row of the child ([`Self::derived`]):
    /// as [`Self::worth_filling`] says, but never for a child whose rows are hardly used more than once (a column of
    /// different strings). Those worked out by row until then would be worked out again, and nothing saved after it.
    pub fn worth_deriving(&self, count: usize) -> bool {
        self.uses / 3 >= self.rows / 2 && (self.get().is_some() || self.worth_filling(count))
    }

    /// The hashes, if computed.
    pub fn get(&self) -> Option<&[u64]> {
        self.hashes.get().map(Vec::as_slice)
    }

    /// The hashes, computed by `compute` the first time.
    pub fn get_or_init(&self, compute: impl FnOnce() -> Vec<u64>) -> &[u64] {
        self.hashes.get_or_init(compute)
    }
}

/// A column of values (`Vector`). Cloning is cheap and shares buffers; mutating a shared buffer
/// copies it first, so clones never observe each other's writes.
#[derive(Debug, Clone)]
pub struct Vector {
    ty: LogicalType,
    repr: Repr,
    /// a VARIANT a scan read from shredded storage, which `vector_type` tells as `SHREDDED_VECTOR`
    shredded: bool,
    /// what the vector keeps alive with its values ([`Vector::set_auxiliary`])
    auxiliary: Option<VectorAuxiliary>,
}

/// Something a vector keeps alive for as long as it or a clone of it is alive (`VectorBuffer::auxiliary`, which
/// C++'s Arrow import uses to keep the Arrow array it read the values from until no vector references it).
#[derive(Clone)]
pub struct VectorAuxiliary(pub Arc<dyn std::any::Any + Send + Sync>);

impl std::fmt::Debug for VectorAuxiliary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VectorAuxiliary")
    }
}

impl Flat {
    fn new(ty: &LogicalType, capacity: usize) -> Self {
        let physical = ty.physical_type();
        let aux = match physical {
            PhysicalType::Varchar => Aux::Strings(Arc::default()),
            PhysicalType::List => Aux::List {
                child: Box::new(Vector::new(
                    ty.child_type().expect("LIST has a child type").clone(),
                    capacity,
                )),
                size: 0,
            },
            PhysicalType::Struct => Aux::Struct(
                ty.struct_children()
                    .iter()
                    .map(|(_, t)| Vector::new(t.clone(), capacity))
                    .collect(),
            ),
            PhysicalType::Array => {
                let size = ty.array_size().expect("ARRAY has a size") as usize;
                let child = ty.child_type().expect("ARRAY has a child type").clone();
                Aux::Array(Box::new(Vector::new(child, capacity * size)))
            }
            _ => Aux::None,
        };
        Self {
            data: Arc::new(DataBuffer::zeroed(capacity * physical.size())),
            validity: ValidityMask::new(capacity),
            aux,
            capacity,
        }
    }

    fn grow(&mut self, ty: &LogicalType, capacity: usize) {
        if capacity <= self.capacity {
            return;
        }
        Arc::make_mut(&mut self.data).grow(capacity * ty.physical_type().size());
        self.validity.resize(capacity);
        match &mut self.aux {
            Aux::Struct(children) => children.iter_mut().for_each(|c| c.resize(capacity)),
            Aux::Array(child) => {
                let size = ty.array_size().expect("ARRAY has a size") as usize;
                child.resize(capacity * size);
            }
            Aux::None | Aux::Strings(_) | Aux::List { .. } => {}
        }
        self.capacity = capacity;
    }
}

fn type_error(message: String) -> Error {
    Error::new(ErrorKind::Internal, message)
}

impl Vector {
    /// A flat vector of `capacity` rows, all valid and zeroed.
    pub fn new(ty: LogicalType, capacity: usize) -> Self {
        let flat = Flat::new(&ty, capacity);
        Self {
            ty,
            repr: Repr::Flat(flat),
            shredded: false,
            auxiliary: None,
        }
    }

    /// A flat vector of `count` rows of `ty`, none NULL, row `i` being `value(i)`: written into new memory without
    /// zeroing it first, for a vector whose rows are all about to be written (a column read from a file). `ty` is
    /// stored as `T`, and is not a type of strings or of nested values.
    pub fn from_fn<T: NativeType>(ty: LogicalType, count: usize, value: impl FnMut(usize) -> T) -> Self {
        assert_eq!(
            T::PHYSICAL,
            ty.physical_type(),
            "type mismatch: {ty} is stored as {}",
            ty.physical_type()
        );
        assert!(
            !matches!(
                ty.physical_type(),
                PhysicalType::Varchar | PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
            ),
            "{ty} has values of its own beyond its rows"
        );
        Self {
            repr: Repr::Flat(Flat {
                data: Arc::new(DataBuffer::from_fn::<T>(count, value)),
                validity: ValidityMask::new(count),
                aux: Aux::None,
                capacity: count,
            }),
            ty,
            shredded: false,
            auxiliary: None,
        }
    }

    /// A constant vector holding `value` (`Vector(Value)`).
    pub fn constant(value: &Value) -> Self {
        let mut v = Self::new(value.logical_type().clone(), 1);
        v.set_value(0, value)
            .expect("a value always fits a vector of its own type");
        v.repr = match v.repr {
            Repr::Flat(f) => Repr::Constant(f),
            other => other,
        };
        v
    }

    /// A constant NULL of type `ty`.
    pub fn constant_null(ty: LogicalType) -> Self {
        Self::constant(&Value::null(ty))
    }

    /// `start + i * increment` for an integral type (`Vector::Sequence`).
    pub fn sequence(ty: LogicalType, start: i64, increment: i64) -> Result<Self> {
        if !ty.is_integral() || ty.physical_type().size() > 8 {
            return Err(type_error(format!("sequence vectors need an integer type, not {ty}")));
        }
        Ok(Self {
            ty,
            repr: Repr::Sequence { start, increment },
            shredded: false,
            auxiliary: None,
        })
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.ty
    }

    /// Marks a flat VARIANT as read from shredded storage (`VectorType::SHREDDED_VECTOR`).
    pub fn set_shredded(&mut self) {
        self.shredded = true;
    }

    /// Keeps `auxiliary` alive for as long as this vector or a clone of it is (`VectorBuffer::SetAuxiliary`).
    pub fn set_auxiliary(&mut self, auxiliary: Arc<dyn std::any::Any + Send + Sync>) {
        self.auxiliary = Some(VectorAuxiliary(auxiliary));
    }

    /// What [`Vector::set_auxiliary`] keeps alive, if anything.
    pub fn auxiliary(&self) -> Option<&VectorAuxiliary> {
        self.auxiliary.as_ref()
    }

    /// Whether this is a flat VARIANT a scan read from shredded storage.
    pub fn is_shredded(&self) -> bool {
        self.shredded && matches!(self.repr, Repr::Flat(_))
    }

    pub fn physical_type(&self) -> PhysicalType {
        self.ty.physical_type()
    }

    pub fn vector_type(&self) -> VectorType {
        match self.repr {
            Repr::Flat(_) => VectorType::Flat,
            Repr::Constant(_) => VectorType::Constant,
            Repr::Dictionary { .. } => VectorType::Dictionary,
            Repr::Sequence { .. } => VectorType::Sequence,
        }
    }

    fn flat_ref(&self) -> &Flat {
        match &self.repr {
            Repr::Flat(f) | Repr::Constant(f) => f,
            _ => panic!("expected a flat or constant vector, got {:?}", self.vector_type()),
        }
    }

    fn flat_mut(&mut self) -> &mut Flat {
        match &mut self.repr {
            Repr::Flat(f) | Repr::Constant(f) => f,
            _ => panic!("expected a flat or constant vector"),
        }
    }

    fn check_native<T: NativeType>(&self) {
        assert_eq!(
            T::PHYSICAL,
            self.physical_type(),
            "type mismatch: {} is stored as {}",
            self.ty,
            self.physical_type()
        );
    }

    /// Rows a flat vector can hold without growing.
    pub fn capacity(&self) -> usize {
        self.flat_ref().capacity
    }

    /// Whether this vector and `other` are flat or constant vectors that hold their values in one buffer: clones of
    /// one vector, as the dictionaries of the chunks a scan reads from one dictionary are.
    pub fn same_values(&self, other: &Vector) -> bool {
        match (&self.repr, &other.repr) {
            (Repr::Flat(a), Repr::Flat(b)) | (Repr::Constant(a), Repr::Constant(b)) => Arc::ptr_eq(&a.data, &b.data),
            _ => false,
        }
    }

    /// A flat vector of no rows with room for `rows`: rows copied to its end ([`Self::copy_range_from`],
    /// [`Self::copy_from`]) are written there without the room being zeroed first, and its capacity is the rows it
    /// has. Nested types are as [`Self::new`] makes them.
    pub fn with_room(ty: LogicalType, rows: usize) -> Self {
        if !Self::appends(ty.physical_type()) {
            return Self::new(ty, rows);
        }
        let mut vector = Self::new(ty, 0);
        vector.reserve(rows);
        vector
    }

    /// Makes room for `rows` in all in a flat vector, for rows copied to its end ([`Self::with_room`]).
    pub fn reserve(&mut self, rows: usize) {
        let physical = self.physical_type();
        if !Self::appends(physical) {
            return self.resize(rows);
        }
        let bytes = rows * physical.size();
        let flat = self.flat_mut();
        if !flat.data.has_room(bytes) {
            Arc::make_mut(&mut flat.data).reserve(bytes);
        }
    }

    /// Whether vectors of `physical` hold each row's value in their buffer alone (with the bytes of long strings).
    fn appends(physical: PhysicalType) -> bool {
        physical.is_constant_size() || physical == PhysicalType::Varchar
    }

    /// Whether rows `at..at + count` go to the end of this vector, into room it has. Its validity then has them,
    /// valid; the caller appends their values ([`Self::appended`]).
    fn starts_append(&mut self, at: usize, count: usize) -> bool {
        let physical = self.physical_type();
        let Repr::Flat(flat) = &mut self.repr else {
            return false;
        };
        let size = physical.size();
        if at != flat.capacity
            || !Self::appends(physical)
            || flat.data.as_slice::<u8>().len() != at * size
            || !flat.data.has_room((at + count) * size)
            || Arc::get_mut(&mut flat.data).is_none()
        {
            return false;
        }
        flat.validity.resize(at + count);
        true
    }

    /// The buffer to append the values of `count` rows to, after [`Self::starts_append`] said so.
    fn appended(&mut self, count: usize) -> &mut DataBuffer {
        let flat = self.flat_mut();
        flat.capacity += count;
        Arc::get_mut(&mut flat.data).expect("seen by starts_append")
    }

    /// Grows a flat vector to hold at least `capacity` rows.
    pub fn resize(&mut self, capacity: usize) {
        let ty = self.ty.clone();
        self.flat_mut().grow(&ty, capacity);
    }

    /// The values of a flat or constant vector (`FlatVector::GetData`).
    pub fn data<T: NativeType>(&self) -> &[T] {
        self.check_native::<T>();
        self.flat_ref().data.as_slice()
    }

    /// The buffer of [`Self::data`], for a reader that keeps those of many vectors at hand.
    pub(crate) fn data_view(&self) -> DataBuffer {
        DataBuffer::view(&self.flat_ref().data)
    }

    /// Mutable values of a flat or constant vector; copies the buffer first if it is shared.
    ///
    /// Not available for strings: a string written here could point at bytes this vector does
    /// not keep alive. Use [`Self::set_str`], or [`Self::string_data_mut`] in audited code.
    pub fn data_mut<T: NativeType>(&mut self) -> &mut [T] {
        self.check_native::<T>();
        assert!(
            T::PHYSICAL != PhysicalType::Varchar,
            "use set_str or string_data_mut to write strings"
        );
        Arc::make_mut(&mut self.flat_mut().data).as_mut_slice()
    }

    /// Writes the first `count` values of a flat or constant vector, those `write` puts into the [`Slots`] it is given:
    /// [`Self::data_mut`] for values that are written in order and not read before, as it takes new memory for a
    /// vector just made without zeroing it first. Values left out, or all of them after an error, are as they were, but
    /// for those already put into memory the vector had. Not available for strings, as there.
    #[inline(always)]
    pub(crate) fn overwrite<T: NativeType, E>(
        &mut self,
        count: usize,
        write: impl FnOnce(&mut Slots<'_, T>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.check_native::<T>();
        assert!(
            T::PHYSICAL != PhysicalType::Varchar,
            "use set_str or string_data_mut to write strings"
        );
        Arc::make_mut(&mut self.flat_mut().data).overwrite(count, write)
    }

    /// The values of a flat or constant vector of integers or floats as their bytes, in the machine's order;
    /// copies the buffer first if it is shared. Any bytes are such a value, so writing them is safe.
    pub fn number_bytes_mut(&mut self) -> &mut [u8] {
        use PhysicalType::*;
        assert!(
            matches!(
                self.physical_type(),
                Int8 | Int16 | Int32 | Int64 | Int128 | UInt8 | UInt16 | UInt32 | UInt64 | UInt128 | Float | Double
            ),
            "{} is not stored as a number",
            self.ty
        );
        Arc::make_mut(&mut self.flat_mut().data).as_mut_slice::<u8>()
    }

    /// The values of a flat or constant vector of any type as a pointer to their first byte, for handing them to C
    /// (the C API's `pintaildb_vector_get_data`); copies the buffer first if it is shared. Obtaining the pointer is safe;
    /// whoever writes through it must keep to the layout of the vector's physical type.
    pub fn data_ptr_mut(&mut self) -> *mut u8 {
        Arc::make_mut(&mut self.flat_mut().data)
            .as_mut_slice::<u8>()
            .as_mut_ptr()
    }

    /// Mutable strings of a flat VARCHAR/BLOB vector.
    ///
    /// # Safety
    ///
    /// Every non-inlined string written must point into this vector's [`Self::string_buffer`],
    /// or into a buffer registered with [`Self::keep_strings_alive`].
    pub unsafe fn string_data_mut(&mut self) -> &mut [StringT] {
        self.check_native::<StringT>();
        Arc::make_mut(&mut self.flat_mut().data).as_mut_slice()
    }

    /// Keeps the string bytes of `other` alive for as long as this vector's string buffer, so
    /// strings copied from `other` without copying their bytes stay valid.
    pub fn keep_strings_alive(&mut self, other: &Vector) {
        let target = self.string_buffer();
        let mut source = other;
        while let Repr::Dictionary { child, .. } = &source.repr {
            source = child;
        }
        if let Repr::Flat(f) | Repr::Constant(f) = &source.repr
            && let Aux::Strings(buffer) = &f.aux
        {
            target.add_reference(buffer);
        }
    }

    pub fn validity(&self) -> &ValidityMask {
        &self.flat_ref().validity
    }

    pub fn validity_mut(&mut self) -> &mut ValidityMask {
        &mut self.flat_mut().validity
    }

    /// Whether row `i` is non-NULL, for any vector type.
    pub fn is_valid(&self, i: usize) -> bool {
        match &self.repr {
            Repr::Flat(f) => f.validity.is_valid(i),
            Repr::Constant(f) => f.validity.is_valid(0),
            Repr::Dictionary { sel, child, .. } => child.is_valid(sel.get(i)),
            Repr::Sequence { .. } => true,
        }
    }

    /// Marks row `i` of a flat vector NULL or valid. For STRUCT and ARRAY the children are
    /// marked as well, as `FlatVector::SetNull` does.
    pub fn set_null(&mut self, i: usize, null: bool) {
        let ty = self.ty.clone();
        let flat = self.flat_mut();
        flat.validity.set(i, !null);
        if null {
            match &mut flat.aux {
                Aux::Struct(children) => children.iter_mut().for_each(|c| c.set_null(i, true)),
                Aux::Array(child) => {
                    let size = ty.array_size().expect("ARRAY has a size") as usize;
                    (i * size..(i + 1) * size).for_each(|j| child.set_null(j, true));
                }
                _ => {}
            }
        }
    }

    pub fn is_constant_null(&self) -> bool {
        matches!(&self.repr, Repr::Constant(f) if !f.validity.is_valid(0))
    }

    /// A constant vector of the value at `row`. Strings and the elements of lists and maps are shared with this vector,
    /// not copied.
    pub fn constant_row(&self, row: usize) -> Self {
        let mut constant = self.clone();
        constant.slice(&SelectionVector::from_vec(vec![row as u32]), 1);
        constant.flatten(1);
        constant.set_constant();
        constant
    }

    /// Reinterprets row 0 of a flat vector as a constant (`SetVectorType(CONSTANT_VECTOR)`).
    pub fn set_constant(&mut self) {
        let placeholder = Repr::Sequence { start: 0, increment: 0 };
        match std::mem::replace(&mut self.repr, placeholder) {
            Repr::Flat(f) | Repr::Constant(f) => self.repr = Repr::Constant(f),
            other => {
                self.repr = other;
                panic!("only flat vectors can become constant");
            }
        }
    }

    /// Makes this a writable flat vector of at least `capacity` rows, all valid, ready to be
    /// filled by an executor. Reuses the existing buffer when possible.
    pub fn prepare_flat(&mut self, capacity: usize) {
        let reusable = self.physical_type().is_constant_size()
            && matches!(&self.repr, Repr::Flat(f) | Repr::Constant(f) if Arc::strong_count(&f.data) == 1);
        if !reusable {
            *self = Vector::new(self.ty.clone(), capacity);
            return;
        }
        let placeholder = Repr::Sequence { start: 0, increment: 0 };
        let (Repr::Flat(mut f) | Repr::Constant(mut f)) = std::mem::replace(&mut self.repr, placeholder) else {
            unreachable!("checked above")
        };
        f.validity.set_all_valid();
        f.grow(&self.ty, capacity);
        self.repr = Repr::Flat(f);
    }

    /// Restricts the vector to rows `sel[0..count]` (`Vector::Slice`). Constant vectors stay
    /// constant; dictionaries compose their selections.
    pub fn slice(&mut self, sel: &SelectionVector, count: usize) {
        match &mut self.repr {
            Repr::Constant(_) => {}
            Repr::Dictionary { sel: current, .. } => *current = current.compose(sel, count),
            _ => {
                let child = std::mem::replace(self, Vector::new(LogicalType::SQLNULL, 0));
                self.ty = child.ty.clone();
                self.repr = Repr::Dictionary {
                    sel: sel.clone(),
                    child: Box::new(child),
                    hashes: None,
                };
            }
        }
    }

    /// [`Self::slice`] of one of several vectors by the same `sel` and `count`: `composed` has the selections of the
    /// dictionaries before it, each with what it became.
    pub(super) fn slice_sharing(
        &mut self,
        sel: &SelectionVector,
        count: usize,
        composed: &mut Vec<(SelectionVector, SelectionVector)>,
    ) {
        let Repr::Dictionary { sel: current, .. } = &mut self.repr else {
            self.slice(sel, count);
            return;
        };
        if let Some((_, result)) = composed.iter().find(|(before, _)| before.shares_indices(current)) {
            *current = result.clone();
            return;
        }
        let result = current.compose(sel, count);
        composed.push((std::mem::replace(current, result.clone()), result));
    }

    /// Rows `start..start + count` as a vector of their own, sharing what it can: a dictionary keeps
    /// its child, and a flat vector of fixed-width values or strings copies only its values (the
    /// strings stay in this vector's buffer).
    pub fn range(&self, start: usize, count: usize) -> Vector {
        match &self.repr {
            Repr::Constant(_) => self.clone(),
            Repr::Sequence {
                start: first,
                increment,
            } => Vector {
                ty: self.ty.clone(),
                repr: Repr::Sequence {
                    start: first.wrapping_add(increment.wrapping_mul(start as i64)),
                    increment: *increment,
                },
                shredded: false,
                auxiliary: None,
            },
            Repr::Dictionary { sel, child, hashes } => Vector {
                ty: self.ty.clone(),
                repr: Repr::Dictionary {
                    // the rows of its selection from `start` on, without a copy of their indices
                    sel: sel.window(start, count),
                    child: child.clone(),
                    hashes: hashes.clone(),
                },
                shredded: false,
                auxiliary: self.auxiliary.clone(),
            },
            Repr::Flat(flat)
                if !matches!(
                    self.physical_type(),
                    PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
                ) =>
            {
                // rows that start a word of the buffer (a vector's worth into a larger one): their bytes copied as
                // they are, and their strings still in the buffer they are in, as a clone's
                let width = self.physical_type().size();
                if let Some(data) = (width > 0)
                    .then(|| DataBuffer::range(&flat.data, start * width, count * width))
                    .flatten()
                {
                    return Vector {
                        ty: self.ty.clone(),
                        repr: Repr::Flat(Flat {
                            data: Arc::new(data),
                            validity: flat.validity.slice(start, count),
                            aux: flat.aux.clone(),
                            capacity: count,
                        }),
                        shredded: false,
                        auxiliary: self.auxiliary.clone(),
                    };
                }
                let mut result = Vector::new(self.ty.clone(), count);
                result.copy_range_from(self, start, count, 0, copy::StringCopy::Reference);
                result
            }
            Repr::Flat(_) => {
                let mut result = self.clone();
                result.slice(
                    &SelectionVector::from_vec((start..start + count).map(|i| i as u32).collect()),
                    count,
                );
                result
            }
        }
    }

    /// The selection and the child of a dictionary vector (`DictionaryVector::SelVector` / `Child`).
    pub fn dictionary(&self) -> Option<(&SelectionVector, &Vector)> {
        match &self.repr {
            Repr::Dictionary { sel, child, .. } => Some((sel, child)),
            _ => None,
        }
    }

    /// Attaches `hashes` to a dictionary vector over a flat child of `hashes.rows()` rows, so hashing it
    /// gathers the child's hashes, computed once, instead of hashing each row (`DictionaryVector::GetCachedHashes`).
    /// Other vectors are left as they are.
    pub fn set_dictionary_hashes(&mut self, cache: Arc<DictionaryHashes>) {
        if let Repr::Dictionary { child, hashes, .. } = &mut self.repr
            && matches!(child.repr, Repr::Flat(_))
        {
            *hashes = Some(cache);
        }
    }

    /// The hash cache of a dictionary vector, with its child ([`Self::set_dictionary_hashes`]).
    pub fn dictionary_hashes(&self) -> Option<(&SelectionVector, &Vector, &Arc<DictionaryHashes>)> {
        match &self.repr {
            Repr::Dictionary {
                sel,
                child,
                hashes: Some(hashes),
            } => Some((sel, child, hashes)),
            _ => None,
        }
    }

    /// Converts the first `count` rows to a flat vector in place (`Vector::Flatten`).
    pub fn flatten(&mut self, count: usize) {
        if matches!(self.repr, Repr::Flat(_)) {
            return;
        }
        // `gather` resolves dictionaries and constants itself.
        let flat = gather(self, &SelectionVector::Identity, count);
        self.repr = Repr::Flat(flat);
    }

    /// A row-addressable view of any vector (`Vector::ToUnifiedFormat`). Row `i` lives at
    /// `data[sel.get(i)]` and is NULL unless `validity.is_valid(sel.get(i))`.
    pub fn to_unified(&self, count: usize) -> UnifiedFormat {
        match &self.repr {
            Repr::Flat(f) => UnifiedFormat::from_flat(f, self.physical_type(), SelectionVector::Identity),
            Repr::Constant(f) => UnifiedFormat::from_flat(f, self.physical_type(), SelectionVector::Zero),
            Repr::Dictionary { sel, child, .. } => {
                // a flat or constant child is the same whatever its count: the pass for it is spared, once per
                // aggregate of each chunk of a filtered scan
                let child_count = match child.repr {
                    Repr::Flat(_) | Repr::Constant(_) => 0,
                    _ => (0..count).map(|i| sel.get(i) + 1).max().unwrap_or(0),
                };
                let mut unified = child.to_unified(child_count);
                unified.sel = unified.sel.compose(sel, count);
                unified
            }
            Repr::Sequence { .. } => {
                let mut flat = self.clone();
                flat.flatten(count);
                flat.to_unified(count)
            }
        }
    }

    /// The string at row `i` of a VARCHAR/BLOB vector, or `None` for NULL.
    pub fn str_at(&self, i: usize) -> Option<&[u8]> {
        match &self.repr {
            Repr::Flat(f) | Repr::Constant(f) => {
                let row = if matches!(self.repr, Repr::Constant(_)) { 0 } else { i };
                if !f.validity.is_valid(row) {
                    return None;
                }
                self.check_native::<StringT>();
                let s = &f.data.as_slice::<StringT>()[row];
                // SAFETY: the string's bytes are inlined or live in a StringBuffer that this
                // vector keeps alive (directly or via keep_alive), and `&self` borrows it.
                Some(unsafe { s.as_bytes() })
            }
            Repr::Dictionary { sel, child, .. } => child.str_at(sel.get(i)),
            Repr::Sequence { .. } => panic!("sequence vectors hold integers"),
        }
    }

    /// `visit(row, bytes)` for each of the first `count` rows of a VARCHAR/BLOB vector, in order, with `None` for a
    /// NULL: [`Self::str_at`] of each, with the vector's type checked once rather than per row.
    pub fn each_str<'a>(&'a self, count: usize, mut visit: impl FnMut(usize, Option<&'a [u8]>)) {
        if let Repr::Dictionary { sel, child, .. } = &self.repr
            && let Some(indices) = sel.indices()
            && let Repr::Flat(f) = &child.repr
        {
            child.check_native::<StringT>();
            let strings = f.data.as_slice::<StringT>();
            let all_valid = f.validity.all_valid();
            for (row, &index) in indices[..count].iter().enumerate() {
                let index = index as usize;
                if all_valid || f.validity.is_valid(index) {
                    // SAFETY: the string's bytes are inlined or live in a StringBuffer that the child keeps alive
                    // (directly or via keep_alive), and `&'a self` borrows the child for as long as the bytes are read.
                    visit(row, Some(unsafe { strings[index].as_bytes() }));
                } else {
                    visit(row, None);
                }
            }
            return;
        }
        let Repr::Flat(f) = &self.repr else {
            (0..count).for_each(|row| visit(row, self.str_at(row)));
            return;
        };
        self.check_native::<StringT>();
        let strings = &f.data.as_slice::<StringT>()[..count];
        let all_valid = f.validity.all_valid();
        for (row, s) in strings.iter().enumerate() {
            if all_valid || f.validity.is_valid(row) {
                // SAFETY: the string's bytes are inlined or live in a StringBuffer that this vector keeps alive
                // (directly or via keep_alive), and `&self` borrows it for as long as `visit` sees them.
                visit(row, Some(unsafe { s.as_bytes() }));
            } else {
                visit(row, None);
            }
        }
    }

    /// `visit(length)` for each of `rows` of a VARCHAR/BLOB vector that isn't NULL: [`Self::str_at`] of each, with the
    /// vector's type and form looked at once rather than per row.
    pub fn each_str_length(&self, rows: impl Iterator<Item = usize>, mut visit: impl FnMut(usize)) {
        let (flat, sel) = match &self.repr {
            Repr::Flat(flat) => (flat, None),
            Repr::Dictionary { sel, child, .. } if matches!(child.repr, Repr::Flat(_)) => {
                let Repr::Flat(flat) = &child.repr else { unreachable!() };
                (flat, Some(sel))
            }
            _ => return rows.filter_map(|row| self.str_at(row)).for_each(|s| visit(s.len())),
        };
        self.check_native::<StringT>();
        let strings = flat.data.as_slice::<StringT>();
        for row in rows {
            let index = sel.map_or(row, |sel| sel.get(row));
            if flat.validity.is_valid(index) {
                visit(strings[index].len());
            }
        }
    }

    /// The string buffer of a flat VARCHAR/BLOB vector, for writing strings into it.
    pub fn string_buffer(&self) -> Arc<StringBuffer> {
        match &self.flat_ref().aux {
            Aux::Strings(buffer) => buffer.clone(),
            _ => panic!("{} vectors have no string buffer", self.ty),
        }
    }

    /// Writes rows `0..rows` of a flat VARCHAR/BLOB vector whose rows are all valid (as [`Self::prepare_flat`] makes
    /// it): the bytes `produce` puts in the buffer it is given for each row, or NULL where it gives `false`. The
    /// string buffer and the strings are taken once, not for each row as by [`Self::set_str`].
    pub fn write_strs(&mut self, rows: usize, mut produce: impl FnMut(usize, &mut Vec<u8>) -> bool) {
        let buffer = self.string_buffer();
        let mut nulls = Vec::new();
        {
            let mut buffer = buffer.writer();
            // SAFETY: every string written is inlined or lives in `buffer`, this vector's own string buffer.
            let strings = unsafe { self.string_data_mut() };
            let mut bytes = Vec::new();
            for (row, slot) in strings[..rows].iter_mut().enumerate() {
                bytes.clear();
                if produce(row, &mut bytes) {
                    *slot = buffer.add(&bytes);
                } else {
                    nulls.push(row);
                }
            }
        }
        for row in nulls {
            self.set_null(row, true);
        }
    }

    /// [`Self::write_strs`] of strings of at most `N` bytes, which `produce` writes at the start of the array it is
    /// given, giving their length (or `None` for a NULL): no bytes in a buffer between, and the string buffer only for
    /// those longer than an inlined string. The array is zeroed at first, and then has what `produce` left there for
    /// the row before.
    pub fn write_short_strs<const N: usize>(
        &mut self,
        rows: usize,
        mut produce: impl FnMut(usize, &mut [u8; N]) -> Option<usize>,
    ) {
        let buffer = self.string_buffer();
        let mut nulls = Vec::new();
        {
            let mut buffer = buffer.writer();
            // SAFETY: every string written is inlined or lives in `buffer`, this vector's own string buffer.
            let strings = unsafe { self.string_data_mut() };
            let mut bytes = [0u8; N];
            for (row, slot) in strings[..rows].iter_mut().enumerate() {
                match produce(row, &mut bytes) {
                    Some(length) if length <= StringT::INLINE_LENGTH => *slot = StringT::inlined_start(&bytes, length),
                    Some(length) => *slot = buffer.add(&bytes[..length]),
                    None => nulls.push(row),
                }
            }
        }
        for row in nulls {
            self.set_null(row, true);
        }
    }

    /// Writes strings into rows `0..rows`: `produce` gives that of a row, `None` for NULL.
    pub fn write_made_strs<F: FnOnce(&mut [u8])>(
        &mut self,
        rows: usize,
        mut produce: impl FnMut(usize) -> Option<MadeStr<F>>,
    ) {
        let buffer = self.string_buffer();
        let mut nulls = Vec::new();
        {
            let mut buffer = buffer.writer();
            // SAFETY: every string written is inlined or lives in `buffer`, this vector's own string buffer.
            let strings = unsafe { self.string_data_mut() };
            for (row, slot) in strings[..rows].iter_mut().enumerate() {
                match produce(row) {
                    Some(MadeStr::Inlined(word, length)) => {
                        // the bytes past its length are zero in every inlined string
                        debug_assert!(length <= StringT::INLINE_LENGTH && word >> (8 * length) == 0);
                        *slot = StringT::inlined_word(word, length);
                    }
                    Some(MadeStr::Written(length, write)) if length > StringT::INLINE_LENGTH => {
                        *slot = buffer.add_with(length, write);
                    }
                    Some(MadeStr::Written(length, write)) => {
                        let mut bytes = [0; StringT::INLINE_LENGTH];
                        write(&mut bytes[..length]);
                        *slot = StringT::inlined(&bytes[..length]);
                    }
                    None => nulls.push(row),
                }
            }
        }
        for row in nulls {
            self.set_null(row, true);
        }
    }

    /// [`Self::write_strs`] of strings that all have `N` bytes, more than an inlined string has: `produce` gives them, or
    /// `None` for a NULL.
    pub fn write_fixed_strs<const N: usize>(&mut self, rows: usize, mut produce: impl FnMut(usize) -> Option<[u8; N]>) {
        let buffer = self.string_buffer();
        let mut nulls = Vec::new();
        {
            let mut buffer = buffer.writer();
            // SAFETY: every string written lives in `buffer`, this vector's own string buffer.
            let strings = unsafe { self.string_data_mut() };
            for (row, slot) in strings[..rows].iter_mut().enumerate() {
                match produce(row) {
                    Some(bytes) => *slot = buffer.add_array(bytes),
                    None => nulls.push(row),
                }
            }
        }
        for row in nulls {
            self.set_null(row, true);
        }
    }

    /// [`Self::write_strs`] of the string of each row of `left` with that of `right` after it, NULL where either is.
    pub fn write_concat(&mut self, rows: usize, left: &UnifiedFormat, right: &UnifiedFormat) {
        let buffer = self.string_buffer();
        let mut nulls = Vec::new();
        {
            let mut buffer = buffer.writer();
            let (lefts, rights) = (left.data::<StringT>(), right.data::<StringT>());
            // SAFETY: every string written is inlined or lives in `buffer`, this vector's own string buffer.
            let strings = unsafe { self.string_data_mut() };
            for (row, slot) in strings[..rows].iter_mut().enumerate() {
                if !left.is_valid(row) || !right.is_valid(row) {
                    nulls.push(row);
                    continue;
                }
                let (first, second) = (&lefts[left.sel.get(row)], &rights[right.sel.get(row)]);
                *slot = match first.inlined_concat(second) {
                    Some(both) => both,
                    None => buffer.add_both(left.str_at(row), right.str_at(row)),
                };
            }
        }
        for row in nulls {
            self.set_null(row, true);
        }
    }

    /// Copies `bytes` into this vector's string buffer and stores the string at row `i`.
    pub fn set_str(&mut self, i: usize, bytes: &[u8]) {
        let s = self.string_buffer().add(bytes);
        // SAFETY: `s` is inlined or points into this vector's own string buffer.
        unsafe { self.string_data_mut()[i] = s };
        self.validity_mut().set_valid(i);
    }

    /// [`Self::set_str`] of rows `0..` from `strings`, with the buffer and the data taken once.
    pub fn set_strs<'a>(&mut self, strings: impl IntoIterator<Item = &'a [u8]>) {
        let buffer = self.string_buffer();
        let values = buffer.add_all(strings);
        if self.capacity() < values.len() {
            self.resize(values.len());
        }
        // SAFETY: the strings are inlined or point into this vector's own string buffer.
        unsafe { self.string_data_mut()[..values.len()].copy_from_slice(&values) };
        if !self.validity().all_valid() {
            for row in 0..values.len() {
                self.validity_mut().set_valid(row);
            }
        }
    }

    /// [`Self::set_strs`] of the strings that are the ranges of `bytes` up to each of `ends` in turn (the first from
    /// the start), with `bytes` taken into this vector's string buffer rather than copied there.
    pub fn set_strs_owned(&mut self, bytes: Vec<u8>, ends: &[usize]) {
        assert!(ends.iter().all(|&end| end <= bytes.len()), "a string past its bytes");
        let len = bytes.len();
        let base = self.string_buffer().adopt(bytes);
        self.set_strs_in(base, len, ends);
    }

    /// [`Self::set_strs_owned`] of the bytes of `owner`, which this vector's string buffer keeps alive as they are:
    /// for bytes another library made, such as an Arrow buffer, which then are not copied at all.
    pub fn set_strs_shared(&mut self, owner: crate::types::ByteOwner, ends: &[usize]) {
        let len = (*owner).as_ref().len();
        assert!(ends.iter().all(|&end| end <= len), "a string past its bytes");
        let base = self.string_buffer().adopt_owner(owner);
        self.set_strs_in(base, len, ends);
    }

    /// The strings that are the ranges of the `len` bytes at `base` up to each of `ends` in turn, which this
    /// vector's string buffer keeps alive.
    fn set_strs_in(&mut self, base: *const u8, len: usize, ends: &[usize]) {
        let mut start = 0;
        let values: Vec<StringT> = ends
            .iter()
            .map(|&end| {
                assert!(start <= end && end <= len, "strings out of order");
                // SAFETY: `start..end` is within the adopted bytes, which the string buffer keeps where they are, and 16
                // bytes are read from `start` on only where there are as many.
                let string = unsafe {
                    let bytes = base.add(start);
                    if end - start <= StringT::INLINE_LENGTH && len - start >= 16 {
                        // one load for any length, rather than a copy whose way depends on it
                        StringT::inlined_start(&bytes.cast::<[u8; 16]>().read(), end - start)
                    } else {
                        StringT::from_raw_parts(bytes, end - start)
                    }
                };
                start = end;
                string
            })
            .collect();
        if self.capacity() < values.len() {
            self.resize(values.len());
        }
        // SAFETY: the strings are inlined or point into bytes this vector's own string buffer keeps.
        unsafe { self.string_data_mut()[..values.len()].copy_from_slice(&values) };
        if !self.validity().all_valid() {
            for row in 0..values.len() {
                self.validity_mut().set_valid(row);
            }
        }
    }

    /// Keeps `buffer` alive for as long as this vector's string buffer, so strings pointing into
    /// it may be stored here (through `string_data_mut`).
    pub(crate) fn keep_buffer_alive(&mut self, buffer: &Arc<StringBuffer>) {
        self.string_buffer().add_reference(buffer);
    }

    /// The child of a flat LIST/MAP vector (`ListVector::GetEntry`).
    pub fn list_child(&self) -> &Vector {
        match &self.flat_ref().aux {
            Aux::List { child, .. } => child,
            _ => panic!("{} is not a LIST", self.ty),
        }
    }

    pub fn list_child_mut(&mut self) -> &mut Vector {
        match &mut self.flat_mut().aux {
            Aux::List { child, .. } => child,
            _ => panic!("not a LIST"),
        }
    }

    /// Child rows in use (`ListVector::GetListSize`).
    pub fn list_size(&self) -> usize {
        match &self.flat_ref().aux {
            Aux::List { size, .. } => *size,
            _ => panic!("{} is not a LIST", self.ty),
        }
    }

    /// Sets the child rows in use, growing the child if needed (`ListVector::SetListSize`).
    pub fn set_list_size(&mut self, new_size: usize) {
        match &mut self.flat_mut().aux {
            Aux::List { child, size } => {
                if child.capacity() < new_size {
                    child.resize(new_size.next_power_of_two());
                }
                *size = new_size;
            }
            _ => panic!("not a LIST"),
        }
    }

    /// The children of a flat STRUCT vector (`StructVector::GetEntries`).
    pub fn struct_children(&self) -> &[Vector] {
        match &self.flat_ref().aux {
            Aux::Struct(children) => children,
            _ => panic!("{} is not a STRUCT", self.ty),
        }
    }

    pub fn struct_children_mut(&mut self) -> &mut [Vector] {
        match &mut self.flat_mut().aux {
            Aux::Struct(children) => children,
            _ => panic!("not a STRUCT"),
        }
    }

    /// The child of a flat ARRAY vector (`ArrayVector::GetEntry`).
    pub fn array_child(&self) -> &Vector {
        match &self.flat_ref().aux {
            Aux::Array(child) => child,
            _ => panic!("{} is not an ARRAY", self.ty),
        }
    }

    pub fn array_child_mut(&mut self) -> &mut Vector {
        match &mut self.flat_mut().aux {
            Aux::Array(child) => child,
            _ => panic!("not an ARRAY"),
        }
    }

    /// Reads row `i` as a [`Value`] (`Vector::GetValue`).
    pub fn get_value(&self, i: usize) -> Value {
        let (flat, row) = match &self.repr {
            Repr::Flat(f) => (f, i),
            Repr::Constant(f) => (f, 0),
            Repr::Dictionary { sel, child, .. } => return child.get_value(sel.get(i)),
            Repr::Sequence { start, increment } => {
                let v = start + increment * i as i64;
                let data = match self.physical_type() {
                    PhysicalType::Int8 => ValueData::Int8(v as i8),
                    PhysicalType::Int16 => ValueData::Int16(v as i16),
                    PhysicalType::Int32 => ValueData::Int32(v as i32),
                    PhysicalType::Int64 => ValueData::Int64(v),
                    PhysicalType::UInt8 => ValueData::UInt8(v as u8),
                    PhysicalType::UInt16 => ValueData::UInt16(v as u16),
                    PhysicalType::UInt32 => ValueData::UInt32(v as u32),
                    PhysicalType::UInt64 => ValueData::UInt64(v as u64),
                    other => unreachable!("sequence of {other}"),
                };
                return Value::new(self.ty.clone(), data).expect("matching physical type");
            }
        };
        if !flat.validity.is_valid(row) {
            return Value::null(self.ty.clone());
        }
        let d = &flat.data;
        let data = match self.physical_type() {
            PhysicalType::Bool => ValueData::Bool(d.as_slice::<bool>()[row]),
            PhysicalType::Int8 => ValueData::Int8(d.as_slice::<i8>()[row]),
            PhysicalType::Int16 => ValueData::Int16(d.as_slice::<i16>()[row]),
            PhysicalType::Int32 => ValueData::Int32(d.as_slice::<i32>()[row]),
            PhysicalType::Int64 => ValueData::Int64(d.as_slice::<i64>()[row]),
            PhysicalType::Int128 => ValueData::Int128(d.as_slice::<i128>()[row]),
            PhysicalType::UInt8 => ValueData::UInt8(d.as_slice::<u8>()[row]),
            PhysicalType::UInt16 => ValueData::UInt16(d.as_slice::<u16>()[row]),
            PhysicalType::UInt32 => ValueData::UInt32(d.as_slice::<u32>()[row]),
            PhysicalType::UInt64 => ValueData::UInt64(d.as_slice::<u64>()[row]),
            PhysicalType::UInt128 => ValueData::UInt128(d.as_slice::<u128>()[row]),
            PhysicalType::Float => ValueData::Float(d.as_slice::<f32>()[row]),
            PhysicalType::Double => ValueData::Double(d.as_slice::<f64>()[row]),
            PhysicalType::Interval => ValueData::Interval(d.as_slice::<Interval>()[row]),
            PhysicalType::Varchar => ValueData::Bytes(self.str_at(i).expect("row is valid").to_vec()),
            PhysicalType::List => {
                let entry = d.as_slice::<ListEntry>()[row];
                let child = self.list_child();
                ValueData::List(
                    (entry.offset..entry.offset + entry.length)
                        .map(|j| child.get_value(j as usize))
                        .collect(),
                )
            }
            PhysicalType::Struct => {
                ValueData::Struct(self.struct_children().iter().map(|c| c.get_value(row)).collect())
            }
            PhysicalType::Array => {
                let size = self.ty.array_size().expect("ARRAY has a size") as usize;
                let child = self.array_child();
                ValueData::List((row * size..(row + 1) * size).map(|j| child.get_value(j)).collect())
            }
            other => unreachable!("vectors of {other} hold no values"),
        };
        Value::new(self.ty.clone(), data).expect("data read with the vector's own physical type")
    }

    /// Writes `value` at row `i` of a flat vector (`Vector::SetValue`). The value's type must
    /// equal the vector's type; casting is the caller's job.
    pub fn set_value(&mut self, i: usize, value: &Value) -> Result<()> {
        if value.is_null() {
            self.set_null(i, true);
            return Ok(());
        }
        if value.logical_type() != &self.ty {
            return Err(type_error(format!(
                "cannot store a {} value in a {} vector",
                value.logical_type(),
                self.ty
            )));
        }
        macro_rules! put {
            ($t:ty, $v:expr) => {
                self.data_mut::<$t>()[i] = $v
            };
        }
        match value.data() {
            ValueData::Null => unreachable!("handled above"),
            ValueData::Bool(v) => put!(bool, *v),
            ValueData::Int8(v) => put!(i8, *v),
            ValueData::Int16(v) => put!(i16, *v),
            ValueData::Int32(v) => put!(i32, *v),
            ValueData::Int64(v) => put!(i64, *v),
            ValueData::Int128(v) => put!(i128, *v),
            ValueData::UInt8(v) => put!(u8, *v),
            ValueData::UInt16(v) => put!(u16, *v),
            ValueData::UInt32(v) => put!(u32, *v),
            ValueData::UInt64(v) => put!(u64, *v),
            ValueData::UInt128(v) => put!(u128, *v),
            ValueData::Float(v) => put!(f32, *v),
            ValueData::Double(v) => put!(f64, *v),
            ValueData::Interval(v) => put!(Interval, *v),
            ValueData::Bytes(b) => {
                self.set_str(i, b);
                return Ok(());
            }
            ValueData::List(items) if self.physical_type() == PhysicalType::Array => {
                let size = self.ty.array_size().expect("ARRAY has a size") as usize;
                let child = self.array_child_mut();
                for (k, item) in items.iter().enumerate() {
                    child.set_value(i * size + k, item)?;
                }
            }
            ValueData::List(items) => {
                let offset = self.list_size();
                self.set_list_size(offset + items.len());
                let child = self.list_child_mut();
                for (k, item) in items.iter().enumerate() {
                    child.set_value(offset + k, item)?;
                }
                put!(ListEntry, ListEntry::new(offset as u64, items.len() as u64));
            }
            ValueData::Struct(fields) => {
                for (child, field) in self.struct_children_mut().iter_mut().zip(fields) {
                    child.set_value(i, field)?;
                }
            }
        }
        self.validity_mut().set_valid(i);
        Ok(())
    }
}

/// Copies the rows `sel[0..count]` of `source` into a new flat buffer.
fn gather(source: &Vector, sel: &SelectionVector, count: usize) -> Flat {
    let ty = &source.ty;
    if let Repr::Sequence { start, increment } = source.repr {
        let mut flat = Flat::new(ty, count);
        let data = Arc::make_mut(&mut flat.data);
        macro_rules! fill {
            ($t:ty) => {{
                let out = data.as_mut_slice::<$t>();
                for i in 0..count {
                    out[i] = (start + increment * sel.get(i) as i64) as $t;
                }
            }};
        }
        match ty.physical_type() {
            PhysicalType::Int8 => fill!(i8),
            PhysicalType::Int16 => fill!(i16),
            PhysicalType::Int32 => fill!(i32),
            PhysicalType::Int64 => fill!(i64),
            PhysicalType::UInt8 => fill!(u8),
            PhysicalType::UInt16 => fill!(u16),
            PhysicalType::UInt32 => fill!(u32),
            PhysicalType::UInt64 => fill!(u64),
            other => unreachable!("sequence of {other}"),
        }
        return flat;
    }
    // Resolve dictionaries down to the flat/constant vector holding the values.
    let (base, sel) = resolve(source, sel, count);
    // a dictionary over a sequence, as a filter leaves rowids: the selected rows come from the sequence
    if matches!(base.repr, Repr::Sequence { .. }) {
        return gather(base, &sel, count);
    }
    let src = base.flat_ref();
    let row_sel = if matches!(base.repr, Repr::Constant(_)) {
        SelectionVector::Zero
    } else {
        sel
    };
    let mut flat = Flat::new(&LogicalType::SQLNULL, 0);
    flat.capacity = count;
    flat.validity = ValidityMask::new(count);
    if !src.validity.all_valid() && count > 0 {
        // (no mask where none of the rows is NULL, which the readers of vectors look at first)
        flat.validity
            .set_range(0, count, |i| src.validity.is_valid(row_sel.get(i)));
    }
    let physical = ty.physical_type();
    let data: DataBuffer;
    macro_rules! copy {
        ($t:ty) => {{
            let input = src.data.as_slice::<$t>();
            data = match row_sel.indices() {
                // the indices read as a slice, not matched on the kind of selection row by row
                Some(indices) => {
                    let indices = &indices[..count];
                    DataBuffer::from_fn::<$t>(count, |i| input[indices[i] as usize])
                }
                None => DataBuffer::from_fn::<$t>(count, |i| input[row_sel.get(i)]),
            };
        }};
    }
    match physical {
        PhysicalType::Bool => copy!(bool),
        PhysicalType::Int8 => copy!(i8),
        PhysicalType::Int16 => copy!(i16),
        PhysicalType::Int32 => copy!(i32),
        PhysicalType::Int64 => copy!(i64),
        PhysicalType::Int128 => copy!(i128),
        PhysicalType::UInt8 => copy!(u8),
        PhysicalType::UInt16 => copy!(u16),
        PhysicalType::UInt32 => copy!(u32),
        PhysicalType::UInt64 => copy!(u64),
        PhysicalType::UInt128 => copy!(u128),
        PhysicalType::Float => copy!(f32),
        PhysicalType::Double => copy!(f64),
        PhysicalType::Interval => copy!(Interval),
        // The copied strings point into the source's buffer, which the shared Aux keeps alive.
        PhysicalType::Varchar => copy!(StringT),
        // Entries keep indexing the same (shared) child vector.
        PhysicalType::List => copy!(ListEntry),
        PhysicalType::Struct | PhysicalType::Array => data = DataBuffer::zeroed(count * physical.size()),
        other => unreachable!("vectors of {other} hold no values"),
    }
    flat.data = Arc::new(data);
    flat.aux = match &src.aux {
        Aux::Struct(children) => Aux::Struct(
            children
                .iter()
                .map(|c| {
                    let mut c = c.clone();
                    if matches!(base.repr, Repr::Constant(_)) {
                        c.slice(&SelectionVector::Zero, count);
                    } else {
                        c.slice(&row_sel, count);
                    }
                    c.flatten(count);
                    c
                })
                .collect(),
        ),
        Aux::Array(child) => {
            let size = ty.array_size().expect("ARRAY has a size") as usize;
            let child_sel = SelectionVector::from_vec(
                (0..count * size)
                    .map(|j| (row_sel.get(j / size) * size + j % size) as u32)
                    .collect(),
            );
            let mut c = (**child).clone();
            c.slice(&child_sel, count * size);
            c.flatten(count * size);
            Aux::Array(Box::new(c))
        }
        other => other.clone(),
    };
    flat
}

/// Follows dictionary vectors down to the vector that holds the values, composing selections.
fn resolve<'a>(v: &'a Vector, sel: &SelectionVector, count: usize) -> (&'a Vector, SelectionVector) {
    match &v.repr {
        Repr::Dictionary { sel: inner, child, .. } => resolve(child, &inner.compose(sel, count), count),
        _ => (v, sel.clone()),
    }
}

/// A row-addressable view of a vector, whatever its [`VectorType`] (`UnifiedVectorFormat`).
#[derive(Debug, Clone)]
pub struct UnifiedFormat {
    pub sel: SelectionVector,
    pub validity: ValidityMask,
    physical: PhysicalType,
    data: Arc<DataBuffer>,
    // Keeps string bytes alive while the format is in use.
    _strings: Option<Arc<StringBuffer>>,
}

impl UnifiedFormat {
    fn from_flat(f: &Flat, physical: PhysicalType, sel: SelectionVector) -> Self {
        Self {
            sel,
            validity: f.validity.clone(),
            physical,
            data: f.data.clone(),
            _strings: match &f.aux {
                Aux::Strings(s) => Some(s.clone()),
                _ => None,
            },
        }
    }

    pub fn physical_type(&self) -> PhysicalType {
        self.physical
    }

    /// The underlying values; index them with `sel.get(i)`.
    #[inline]
    pub fn data<T: NativeType>(&self) -> &[T] {
        assert_eq!(T::PHYSICAL, self.physical, "type mismatch reading a unified format");
        self.data.as_slice()
    }

    #[inline]
    pub fn is_valid(&self, i: usize) -> bool {
        self.validity.is_valid(self.sel.get(i))
    }

    /// The string at logical row `i` (which must be valid) of a VARCHAR/BLOB format.
    #[inline]
    pub fn str_at(&self, i: usize) -> &[u8] {
        let s = &self.data::<StringT>()[self.sel.get(i)];
        // SAFETY: the format holds the vector's string buffer (`_strings`), which keeps every
        // string's bytes alive, and `&self` borrows it.
        unsafe { s.as_bytes() }
    }

    /// The one buffer of bytes the vector of a VARCHAR/BLOB format took for its strings
    /// ([`Vector::set_strs_owned`]), where it has no other: what [`Self::str_at`] gives is a part of it, unless the
    /// string is inlined or of another vector, whose address tells.
    pub fn str_buffer(&self) -> Option<&[u8]> {
        self._strings.as_ref()?.only_adopted()
    }
}

#[cfg(test)]
mod tests;
