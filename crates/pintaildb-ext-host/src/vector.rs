//! The host's vectors as the ABI hands them out: a [`HostVector`] is what a `pintaildb_ext_vector *` points to.

use crate::guarded;
use pintaildb_common::types::{Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType, StringT};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension::host::report;
use pintaildb_extension::types::{OwnedType, logical_type};
use pintaildb_extension_abi::{PtChunk, PtColumn, PtError, PtStr, PtType, PtVector};
use std::ptr::NonNull;

/// How a child vector's rows follow from its parent's.
#[derive(Clone, Copy)]
enum ChildOf {
    /// the child of a LIST or MAP: the list size
    List,
    /// a member of a STRUCT or UNION: the parent's rows
    Struct,
    /// the child of an ARRAY of this size
    Array(usize),
}

/// A vector of the host that the extension holds a pointer to. It lives at a fixed address (boxed) for as long as
/// the extension may use it: the call it is passed to, or until `vector_free`.
pub(crate) struct HostVector {
    vector: NonNull<Vector>,
    /// the vector, when this handle owns it (`vector_new` and what the host makes for the extension)
    _owned: Option<Box<Vector>>,
    ty: OwnedType,
    /// a vector the extension may write (a result, an output, one it made); else its data is only read
    writable: bool,
    /// the rows of a vector that is no child
    rows: usize,
    parent: Option<(NonNull<HostVector>, ChildOf)>,
    children: Vec<Option<Box<HostVector>>>,
}

impl HostVector {
    fn new(vector: NonNull<Vector>, owned: Option<Box<Vector>>, rows: usize, writable: bool) -> Result<Box<Self>> {
        // SAFETY: `vector` is live (the callers' promise).
        let ty = OwnedType::new(unsafe { vector.as_ref() }.logical_type())?;
        Ok(Box::new(HostVector {
            vector,
            _owned: owned,
            ty,
            writable,
            rows,
            parent: None,
            children: Vec::new(),
        }))
    }

    /// A handle of `vector`, which must outlive it and not move while it lives.
    pub(crate) fn borrowed(vector: &mut Vector, rows: usize, writable: bool) -> Result<Box<Self>> {
        Self::new(NonNull::from(vector), None, rows, writable)
    }

    /// A handle that owns `vector`.
    pub(crate) fn owned(vector: Vector, rows: usize) -> Result<Box<Self>> {
        let mut owned = Box::new(vector);
        let pointer = NonNull::from(&mut *owned);
        Self::new(pointer, Some(owned), rows, true)
    }

    pub(crate) fn as_raw(&mut self) -> *mut PtVector {
        std::ptr::from_mut(self).cast()
    }

    /// The handle behind a pointer the extension passes.
    ///
    /// # Safety
    ///
    /// `raw` is null or a `HostVector` the host gave out, still alive, used by nothing else during the call.
    pub(crate) unsafe fn from_raw<'a>(raw: *mut PtVector) -> Option<&'a mut HostVector> {
        // SAFETY: the caller's promise.
        unsafe { raw.cast::<HostVector>().as_mut() }
    }

    pub(crate) fn vector(&self) -> &Vector {
        // SAFETY: the vector outlives its handle and nothing else changes it while the extension holds the handle.
        unsafe { self.vector.as_ref() }
    }

    pub(crate) fn vector_mut(&mut self) -> &mut Vector {
        // SAFETY: as `vector`, and this handle is borrowed mutably.
        unsafe { self.vector.as_mut() }
    }

    /// The rows in use.
    fn count(&self) -> usize {
        match self.parent {
            None => self.rows,
            Some((parent, of)) => {
                // SAFETY: a child handle lives inside its parent, which therefore is alive.
                let parent = unsafe { parent.as_ref() };
                match of {
                    ChildOf::List => parent.vector().list_size(),
                    ChildOf::Struct => parent.count(),
                    ChildOf::Array(size) => parent.count() * size,
                }
            }
        }
    }

    fn view(&mut self) -> PtColumn {
        let count = self.count() as u64;
        let ty = self.ty.as_ptr();
        let raw = self.as_raw();
        let writable = self.writable;
        let vector = self.vector_mut();
        let data: *mut std::ffi::c_void = match vector.physical_type() {
            PhysicalType::Struct | PhysicalType::Array => std::ptr::null_mut(),
            _ if writable => vector.data_ptr_mut().cast(),
            physical => read_pointer(vector, physical),
        };
        let validity = vector.validity().entries().map_or(std::ptr::null(), <[u64]>::as_ptr);
        PtColumn {
            vector: raw,
            type_: ty,
            count,
            capacity: vector.capacity() as u64,
            data,
            validity,
            sel: std::ptr::null(),
        }
    }

    fn child(&mut self, index: usize) -> Option<*mut PtVector> {
        if let Some(Some(child)) = self.children.get_mut(index) {
            return Some(child.as_raw());
        }
        let ty = self.vector().logical_type().clone();
        let writable = self.writable;
        let me = NonNull::from(&mut *self);
        let vector = self.vector_mut();
        let (child, of) = match vector.physical_type() {
            PhysicalType::List if index == 0 => (vector.list_child_mut(), ChildOf::List),
            PhysicalType::Struct if index < vector.struct_children().len() => {
                (&mut vector.struct_children_mut()[index], ChildOf::Struct)
            }
            PhysicalType::Array if index == 0 => {
                let size = ty.array_size().unwrap_or(0) as usize;
                (vector.array_child_mut(), ChildOf::Array(size))
            }
            _ => return None,
        };
        let mut handle = HostVector::borrowed(child, 0, writable).ok()?;
        handle.parent = Some((me, of));
        if self.children.len() <= index {
            self.children.resize_with(index + 1, || None);
        }
        let slot = self.children[index].insert(handle);
        Some(slot.as_raw())
    }
}

/// The address of the values of a vector that is only read, without copying a shared buffer.
fn read_pointer(vector: &Vector, physical: PhysicalType) -> *mut std::ffi::c_void {
    fn of<T: NativeType>(vector: &Vector) -> *mut std::ffi::c_void {
        vector.data::<T>().as_ptr().cast_mut().cast()
    }
    match physical {
        PhysicalType::Bool => of::<bool>(vector),
        PhysicalType::Int8 => of::<i8>(vector),
        PhysicalType::Int16 => of::<i16>(vector),
        PhysicalType::Int32 => of::<i32>(vector),
        PhysicalType::Int64 => of::<i64>(vector),
        PhysicalType::Int128 => of::<i128>(vector),
        PhysicalType::UInt8 => of::<u8>(vector),
        PhysicalType::UInt16 => of::<u16>(vector),
        PhysicalType::UInt32 => of::<u32>(vector),
        PhysicalType::UInt64 => of::<u64>(vector),
        PhysicalType::UInt128 => of::<u128>(vector),
        PhysicalType::Float => of::<f32>(vector),
        PhysicalType::Double => of::<f64>(vector),
        PhysicalType::Interval => of::<Interval>(vector),
        PhysicalType::Varchar => of::<StringT>(vector),
        PhysicalType::List => of::<ListEntry>(vector),
        _ => std::ptr::null_mut(),
    }
}

/// Makes `vector` and everything in it flat, for `count` rows: what the extension reads has no selection.
pub(crate) fn deep_flatten(vector: &mut Vector, count: usize) {
    vector.flatten(count);
    let ty = vector.logical_type().clone();
    match vector.physical_type() {
        PhysicalType::List => {
            let size = vector.list_size();
            deep_flatten(vector.list_child_mut(), size);
        }
        PhysicalType::Struct => {
            for child in vector.struct_children_mut() {
                deep_flatten(child, count);
            }
        }
        PhysicalType::Array => {
            let size = ty.array_size().unwrap_or(0) as usize;
            deep_flatten(vector.array_child_mut(), count * size);
        }
        _ => {}
    }
}

/// The columns of a chunk, flat, with handles for the extension to read; they live as long as this does.
pub(crate) struct InputChunk {
    _columns: Vec<Vector>,
    #[allow(
        clippy::vec_box,
        reason = "the extension holds pointers to the handles, which must not move"
    )]
    handles: Vec<Box<HostVector>>,
    raw: Vec<*mut PtVector>,
    count: usize,
}

impl InputChunk {
    pub(crate) fn new(chunk: &DataChunk) -> Result<InputChunk> {
        Self::from_columns(chunk.columns().to_vec(), chunk.len())
    }

    pub(crate) fn from_columns(mut columns: Vec<Vector>, count: usize) -> Result<InputChunk> {
        for column in &mut columns {
            deep_flatten(column, count);
        }
        let mut handles = columns
            .iter_mut()
            .map(|column| HostVector::borrowed(column, count, false))
            .collect::<Result<Vec<_>>>()?;
        let raw = handles.iter_mut().map(|h| h.as_raw()).collect();
        Ok(InputChunk {
            _columns: columns,
            handles,
            raw,
            count,
        })
    }

    pub(crate) fn raw(&self) -> PtChunk {
        let _ = &self.handles;
        PtChunk {
            count: self.count as u64,
            capacity: self.count as u64,
            column_count: self.raw.len() as u64,
            columns: if self.raw.is_empty() {
                std::ptr::null()
            } else {
                self.raw.as_ptr()
            },
        }
    }
}

/// Vectors of one row with values, for the extension to read; they live as long as this does.
pub(crate) struct InputValues {
    #[allow(
        clippy::vec_box,
        reason = "the extension holds pointers to the handles, which must not move"
    )]
    handles: Vec<Box<HostVector>>,
    raw: Vec<*mut PtVector>,
}

impl InputValues {
    pub(crate) fn new<'a>(values: impl IntoIterator<Item = &'a pintaildb_common::value::Value>) -> Result<InputValues> {
        let mut handles = values
            .into_iter()
            .map(|value| {
                let mut vector = Vector::constant(value);
                deep_flatten(&mut vector, 1);
                HostVector::owned(vector, 1)
            })
            .collect::<Result<Vec<_>>>()?;
        let raw = handles.iter_mut().map(|h| h.as_raw()).collect();
        Ok(InputValues { handles, raw })
    }

    pub(crate) fn as_ptr(&self) -> *const *mut PtVector {
        let _ = &self.handles;
        if self.raw.is_empty() {
            std::ptr::null()
        } else {
            self.raw.as_ptr()
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.raw.len()
    }
}

/// The value of a vector of one row the extension made.
///
/// # Safety
///
/// `raw` is a live vector of the host.
pub(crate) unsafe fn value_of(raw: *mut PtVector) -> Result<pintaildb_common::value::Value> {
    // SAFETY: the caller's promise.
    match unsafe { HostVector::from_raw(raw) } {
        Some(handle) => Ok(handle.vector().get_value(0)),
        None => Err(Error::new(
            ErrorKind::Internal,
            "the extension gave no vector for a value",
        )),
    }
}

// ----------------------------------------------------------------------------------------------------------------
// The functions of the host's table
// ----------------------------------------------------------------------------------------------------------------

pub(crate) unsafe extern "C" fn vector_new(ty: *const PtType, capacity: u64) -> *mut PtVector {
    guarded(std::ptr::null_mut(), || {
        // SAFETY: the extension passes a valid type for the call.
        let Some(ty) = (unsafe { ty.as_ref() }) else {
            return std::ptr::null_mut();
        };
        // SAFETY: as above.
        let Ok(ty) = (unsafe { logical_type(ty) }) else {
            return std::ptr::null_mut();
        };
        if matches!(ty.physical_type(), PhysicalType::Invalid | PhysicalType::Unknown) || ty.id() == LogicalTypeId::Any
        {
            return std::ptr::null_mut();
        }
        let capacity = capacity as usize;
        match HostVector::owned(Vector::new(ty, capacity.max(1)), capacity) {
            Ok(handle) => Box::into_raw(handle).cast(),
            Err(_) => std::ptr::null_mut(),
        }
    })
}

pub(crate) unsafe extern "C" fn vector_free(vector: *mut PtVector) {
    if !vector.is_null() {
        guarded((), || {
            // SAFETY: a vector the host made for the extension to free, freed once.
            drop(unsafe { Box::from_raw(vector.cast::<HostVector>()) })
        });
    }
}

pub(crate) unsafe extern "C" fn vector_view(vector: *mut PtVector, view: *mut PtColumn) {
    guarded((), || {
        // SAFETY: a live vector and a view to write, the extension's for the call.
        if let (Some(handle), Some(view)) = (unsafe { HostVector::from_raw(vector) }, unsafe { view.as_mut() }) {
            *view = handle.view();
        }
    })
}

pub(crate) unsafe extern "C" fn vector_child(vector: *mut PtVector, index: u64) -> *mut PtVector {
    guarded(std::ptr::null_mut(), || {
        // SAFETY: a live vector of the host.
        match unsafe { HostVector::from_raw(vector) } {
            Some(handle) => handle.child(index as usize).unwrap_or(std::ptr::null_mut()),
            None => std::ptr::null_mut(),
        }
    })
}

pub(crate) unsafe extern "C" fn vector_set_null(vector: *mut PtVector, row: u64, null: bool) {
    guarded((), || {
        // SAFETY: a live vector of the host.
        if let Some(handle) = unsafe { HostVector::from_raw(vector) }
            && handle.writable
            && (row as usize) < handle.vector().capacity()
        {
            handle.vector_mut().set_null(row as usize, null);
        }
    })
}

pub(crate) unsafe extern "C" fn vector_set_strings(
    vector: *mut PtVector,
    start: u64,
    count: u64,
    strings: *const PtStr,
) {
    guarded((), || {
        // SAFETY: a live vector of the host, and `count` strings that live for the call.
        let Some(handle) = (unsafe { HostVector::from_raw(vector) }) else {
            return;
        };
        if !handle.writable
            || strings.is_null()
            || handle.vector().physical_type() != PhysicalType::Varchar
            || (start + count) as usize > handle.vector().capacity()
        {
            return;
        }
        // SAFETY: as above.
        let strings = unsafe { std::slice::from_raw_parts(strings, count as usize) };
        let vector = handle.vector_mut();
        for (k, string) in strings.iter().enumerate() {
            let row = start as usize + k;
            if string.ptr.is_null() {
                vector.set_null(row, true);
            } else {
                // SAFETY: a string of `len` bytes that lives for the call.
                let bytes = unsafe { std::slice::from_raw_parts(string.ptr, string.len as usize) };
                vector.set_str(row, bytes);
            }
        }
    })
}

pub(crate) unsafe extern "C" fn vector_list_reserve(vector: *mut PtVector, capacity: u64) {
    guarded((), || {
        // SAFETY: a live vector of the host.
        if let Some(handle) = unsafe { HostVector::from_raw(vector) }
            && handle.writable
            && handle.vector().physical_type() == PhysicalType::List
        {
            let child = handle.vector_mut().list_child_mut();
            if child.capacity() < capacity as usize {
                child.resize(capacity as usize);
            }
        }
    })
}

pub(crate) unsafe extern "C" fn vector_list_set_size(vector: *mut PtVector, size: u64) {
    guarded((), || {
        // SAFETY: a live vector of the host.
        if let Some(handle) = unsafe { HostVector::from_raw(vector) }
            && handle.writable
            && handle.vector().physical_type() == PhysicalType::List
        {
            handle.vector_mut().set_list_size(size as usize);
        }
    })
}

pub(crate) unsafe extern "C" fn vector_cast(
    source: *mut PtVector,
    target: *mut PtVector,
    count: u64,
    try_cast: bool,
    error: *const PtError,
) -> bool {
    let result = guarded(
        Err(Error::new(ErrorKind::Internal, "the cast panicked")),
        || -> Result<()> {
            // SAFETY: two live vectors of the host, distinct (the extension holds one to read and one to write).
            let (Some(source), Some(target)) = (unsafe { HostVector::from_raw(source) }, unsafe {
                HostVector::from_raw(target)
            }) else {
                return Err(Error::new(ErrorKind::Internal, "a cast without its vectors"));
            };
            if !target.writable {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "a cast into a vector the extension may not write",
                ));
            }
            let count = count as usize;
            let mode = if try_cast {
                pintaildb_core::function::cast::CastMode::Try
            } else {
                pintaildb_core::function::cast::CastMode::Strict
            };
            let source = source.vector().clone();
            // the cast writes the target in place: the handle keeps pointing at it, and its children's handles,
            // which the extension cannot hold across the call, are made again when asked for
            pintaildb_core::function::cast::cast_vector(&source, target.vector_mut(), count, mode)?;
            deep_flatten(target.vector_mut(), count);
            target.children.clear();
            Ok(())
        },
    );
    match result {
        Ok(()) => true,
        Err(e) => {
            // SAFETY: the extension's sink for this call.
            unsafe { report(error, &e) };
            false
        }
    }
}

/// The type the extension gives.
///
/// # Safety
///
/// `ty` is null or a valid type for the call.
pub(crate) unsafe fn logical_type_of(ty: *const PtType) -> Result<LogicalType> {
    // SAFETY: the caller's promise.
    match unsafe { ty.as_ref() } {
        // SAFETY: as above.
        Some(ty) => unsafe { logical_type(ty) },
        None => Err(Error::new(ErrorKind::Internal, "the extension gave no type")),
    }
}
