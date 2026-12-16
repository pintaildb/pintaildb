//! Columns of the host, read and written a chunk at a time through typed slices.

use crate::host::{call_host, host};
use crate::types::{OwnedType, logical_type};
use pintaildb_common::types::{Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension_abi::layout::StringT;
use pintaildb_extension_abi::{PtChunk, PtColumn, PtStr, PtVector};
use std::marker::PhantomData;

fn view_of(vector: *mut PtVector) -> PtColumn {
    let mut view = PtColumn {
        vector,
        type_: std::ptr::null(),
        count: 0,
        capacity: 0,
        data: std::ptr::null_mut(),
        validity: std::ptr::null(),
        sel: std::ptr::null(),
    };
    // SAFETY: the callers hold a live vector of the host; the view is written by the host.
    unsafe { (host().vector_view)(vector, &mut view) };
    view
}

fn type_of(view: &PtColumn) -> Result<LogicalType> {
    if view.type_.is_null() {
        return Err(Error::new(
            ErrorKind::Internal,
            "the host gave a vector without its type",
        ));
    }
    // SAFETY: the host's type of a live vector lives as long as the vector.
    unsafe { logical_type(&*view.type_) }
}

fn check_native<T: NativeType>(ty: &LogicalType) {
    assert!(
        T::PHYSICAL == ty.physical_type() && T::PHYSICAL != PhysicalType::Varchar,
        "a {} column is not read as {}",
        ty,
        T::PHYSICAL.name()
    );
}

/// A column of the host to read: an argument, a parameter, a chunk to write out. It lives as long as the call
/// that gives it.
pub struct Column<'a> {
    vector: *mut PtVector,
    view: PtColumn,
    ty: LogicalType,
    _life: PhantomData<&'a ()>,
}

impl<'a> Column<'a> {
    /// A view of a vector the host gave.
    ///
    /// # Safety
    ///
    /// `vector` is a live vector of the host that does not change while `'a` lasts.
    pub unsafe fn from_raw(vector: *mut PtVector) -> Result<Column<'a>> {
        let view = view_of(vector);
        let ty = type_of(&view)?;
        Ok(Column {
            vector,
            view,
            ty,
            _life: PhantomData,
        })
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.ty
    }

    /// The rows: those of the chunk, or of a list's child the list size.
    pub fn len(&self) -> usize {
        self.view.count as usize
    }

    pub fn is_empty(&self) -> bool {
        self.view.count == 0
    }

    /// The vector, for passing it back to the host.
    pub fn raw(&self) -> *mut PtVector {
        self.vector
    }

    /// Where row `row`'s value is in [`Self::data`] (the selection of the view).
    pub fn index(&self, row: usize) -> usize {
        if self.view.sel.is_null() {
            row
        } else {
            // SAFETY: the host's selection has an entry for every row of the view.
            unsafe { *self.view.sel.add(row) as usize }
        }
    }

    /// Whether row `row` is not NULL.
    pub fn is_valid(&self, row: usize) -> bool {
        if self.view.validity.is_null() {
            return true;
        }
        let at = self.index(row);
        // SAFETY: the host's validity has a bit for every element of the vector.
        let word = unsafe { *self.view.validity.add(at / 64) };
        word & (1 << (at % 64)) != 0
    }

    /// Whether every row is valid.
    pub fn all_valid(&self) -> bool {
        self.view.validity.is_null()
    }

    /// The values, element `self.index(row)` for row `row`, of a column whose physical type `T` stores (not a
    /// string, a STRUCT or an ARRAY). Panics on another type.
    pub fn data<T: NativeType>(&self) -> &'a [T] {
        check_native::<T>(&self.ty);
        if self.view.data.is_null() || self.view.capacity == 0 {
            return &[];
        }
        // SAFETY: the host's data has `capacity` elements of the vector's physical type, which `T` stores, and lives
        // unchanged while `'a` lasts.
        unsafe { std::slice::from_raw_parts(self.view.data.cast::<T>(), self.view.capacity as usize) }
    }

    /// The string at row `row` of a VARCHAR, BLOB, BIT, ... column, or `None` for NULL.
    pub fn str_at(&self, row: usize) -> Option<&'a [u8]> {
        assert!(
            self.ty.physical_type() == PhysicalType::Varchar,
            "a {} column has no strings",
            self.ty
        );
        if !self.is_valid(row) {
            return None;
        }
        // SAFETY: the host's data has an element for every row, of the layout `StringT`; a string that is not inline
        // points to its bytes, which live as long as the vector.
        unsafe {
            let string = &*self.view.data.cast::<StringT>().add(self.index(row));
            let len = string.len as usize;
            Some(if string.is_inlined() {
                std::slice::from_raw_parts(std::ptr::from_ref(string).cast::<u8>().add(4), len)
            } else {
                std::slice::from_raw_parts(string.pointer(), len)
            })
        }
    }

    /// The text at row `row` of a VARCHAR column, or `None` for NULL.
    pub fn text_at(&self, row: usize) -> Option<&'a str> {
        self.str_at(row)
            .map(|bytes| std::str::from_utf8(bytes).unwrap_or_default())
    }

    /// The child `index` of a STRUCT (or UNION, whose tag is child 0), or the child of a LIST, MAP or ARRAY.
    pub fn child(&self, index: usize) -> Result<Column<'a>> {
        // SAFETY: the host gives the child of a live vector, which lives as long as it.
        let child = unsafe { (host().vector_child)(self.vector, index as u64) };
        if child.is_null() {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("a {} column has no child {index}", self.ty),
            ));
        }
        // SAFETY: the child of a vector that lives and does not change while `'a` lasts.
        unsafe { Column::from_raw(child) }
    }

    /// Row `row` as a value (for constants and other cold paths, not for every row).
    pub fn get_value(&self, row: usize) -> Result<Value> {
        if !self.is_valid(row) {
            return Ok(Value::null(self.ty.clone()));
        }
        let at = self.index(row);
        macro_rules! read {
            ($variant:ident, $t:ty) => {
                ValueData::$variant(self.data::<$t>()[at])
            };
        }
        let data = match self.ty.physical_type() {
            PhysicalType::Bool => read!(Bool, bool),
            PhysicalType::Int8 => read!(Int8, i8),
            PhysicalType::Int16 => read!(Int16, i16),
            PhysicalType::Int32 => read!(Int32, i32),
            PhysicalType::Int64 => read!(Int64, i64),
            PhysicalType::Int128 => read!(Int128, i128),
            PhysicalType::UInt8 => read!(UInt8, u8),
            PhysicalType::UInt16 => read!(UInt16, u16),
            PhysicalType::UInt32 => read!(UInt32, u32),
            PhysicalType::UInt64 => read!(UInt64, u64),
            PhysicalType::UInt128 => read!(UInt128, u128),
            PhysicalType::Float => read!(Float, f32),
            PhysicalType::Double => read!(Double, f64),
            PhysicalType::Interval => read!(Interval, Interval),
            PhysicalType::Varchar => ValueData::Bytes(self.str_at(row).unwrap_or_default().to_vec()),
            PhysicalType::List => {
                let entry = self.data::<ListEntry>()[at];
                let child = self.child(0)?;
                ValueData::List(
                    (entry.offset..entry.offset + entry.length)
                        .map(|j| child.get_value(j as usize))
                        .collect::<Result<_>>()?,
                )
            }
            PhysicalType::Struct => {
                let count = self.ty.struct_children().len();
                ValueData::Struct(
                    (0..count)
                        .map(|i| self.child(i)?.get_value(at))
                        .collect::<Result<_>>()?,
                )
            }
            PhysicalType::Array => {
                let size = self.ty.array_size().unwrap_or(0) as usize;
                let child = self.child(0)?;
                ValueData::List(
                    (at * size..(at + 1) * size)
                        .map(|j| child.get_value(j))
                        .collect::<Result<_>>()?,
                )
            }
            other => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("a column of {} holds no values", other.name()),
                ));
            }
        };
        Value::new(self.ty.clone(), data)
    }
}

/// A column of the host to write: a result, a column of a table function's output. Its values start valid;
/// strings and NULLs are written through the host.
pub struct ColumnMut<'a> {
    vector: *mut PtVector,
    ty: LogicalType,
    _life: PhantomData<&'a mut ()>,
}

impl<'a> ColumnMut<'a> {
    /// A writer of a vector the host gave.
    ///
    /// # Safety
    ///
    /// `vector` is a live vector of the host, which nothing else reads or writes while `'a` lasts.
    pub unsafe fn from_raw(vector: *mut PtVector) -> Result<ColumnMut<'a>> {
        let view = view_of(vector);
        let ty = type_of(&view)?;
        Ok(ColumnMut {
            vector,
            ty,
            _life: PhantomData,
        })
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.ty
    }

    /// The vector, for passing it to the host.
    pub fn raw(&self) -> *mut PtVector {
        self.vector
    }

    /// The rows there is room for.
    pub fn capacity(&self) -> usize {
        view_of(self.vector).capacity as usize
    }

    /// A reading view of what was written.
    pub fn as_column(&self) -> Column<'_> {
        let view = view_of(self.vector);
        Column {
            vector: self.vector,
            view,
            ty: self.ty.clone(),
            _life: PhantomData,
        }
    }

    /// The values to write, `capacity` of them, of a column whose physical type `T` stores (not a string, a STRUCT
    /// or an ARRAY). Panics on another type.
    pub fn data_mut<T: NativeType>(&mut self) -> &mut [T] {
        check_native::<T>(&self.ty);
        let view = view_of(self.vector);
        if view.data.is_null() || view.capacity == 0 {
            return &mut [];
        }
        // SAFETY: the host's data has `capacity` elements of the vector's physical type, which `T` stores (any bits
        // are a value of it), and only this writer reaches them while the borrow lasts.
        unsafe { std::slice::from_raw_parts_mut(view.data.cast::<T>(), view.capacity as usize) }
    }

    /// Makes row `row` NULL or valid.
    pub fn set_null(&mut self, row: usize, null: bool) {
        // SAFETY: a live vector of the host that this writer owns for now.
        unsafe { (host().vector_set_null)(self.vector, row as u64, null) };
    }

    /// Copies `bytes` into row `row` of a VARCHAR, BLOB, ... column, making it valid.
    pub fn set_str(&mut self, row: usize, bytes: &[u8]) {
        let string = PtStr::from_bytes(bytes);
        // SAFETY: as `set_null`; the bytes live for the call, which copies them.
        unsafe { (host().vector_set_strings)(self.vector, row as u64, 1, &string) };
    }

    /// Copies strings into rows `start..`; `None` makes its row NULL.
    pub fn set_strs<'s>(&mut self, start: usize, strings: impl IntoIterator<Item = Option<&'s [u8]>>) {
        let views: Vec<PtStr> = strings
            .into_iter()
            .map(|s| match s {
                Some([]) => PtStr {
                    ptr: std::ptr::NonNull::<u8>::dangling().as_ptr(),
                    len: 0,
                },
                Some(bytes) => PtStr::from_bytes(bytes),
                None => PtStr::EMPTY,
            })
            .collect();
        if views.is_empty() {
            return;
        }
        // SAFETY: as `set_str`, for each string.
        unsafe { (host().vector_set_strings)(self.vector, start as u64, views.len() as u64, views.as_ptr()) };
    }

    /// The rows of a LIST's or MAP's child in use.
    pub fn list_size(&self) -> usize {
        // SAFETY: the child of a live vector.
        let child = unsafe { (host().vector_child)(self.vector, 0) };
        if child.is_null() {
            0
        } else {
            view_of(child).count as usize
        }
    }

    /// Room for `capacity` rows in a LIST's or MAP's child.
    pub fn list_reserve(&mut self, capacity: usize) {
        // SAFETY: a live vector of the host that this writer owns for now.
        unsafe { (host().vector_list_reserve)(self.vector, capacity as u64) };
    }

    /// The rows of a LIST's or MAP's child in use (growing it as needed).
    pub fn set_list_size(&mut self, size: usize) {
        // SAFETY: a live vector of the host that this writer owns for now.
        unsafe { (host().vector_list_set_size)(self.vector, size as u64) };
    }

    /// A writer of child `index` (see [`Column::child`]).
    pub fn child_mut(&mut self, index: usize) -> Result<ColumnMut<'_>> {
        // SAFETY: the child of a live vector, which lives as long as it.
        let child = unsafe { (host().vector_child)(self.vector, index as u64) };
        if child.is_null() {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("a {} column has no child {index}", self.ty),
            ));
        }
        // SAFETY: the child is reached only through this writer, borrowed mutably for the child's life.
        unsafe { ColumnMut::from_raw(child) }
    }

    /// Writes `value`, of the column's type, at row `row` (for constants and other cold paths).
    pub fn set_value(&mut self, row: usize, value: &Value) -> Result<()> {
        if value.is_null() {
            self.set_null(row, true);
            return Ok(());
        }
        if value.logical_type() != &self.ty {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("cannot store a {} value in a {} column", value.logical_type(), self.ty),
            ));
        }
        macro_rules! put {
            ($t:ty, $v:expr) => {
                self.data_mut::<$t>()[row] = $v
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
            ValueData::Bytes(bytes) => {
                self.set_str(row, bytes);
                return Ok(());
            }
            ValueData::List(items) if self.ty.id() == LogicalTypeId::Array => {
                let size = self.ty.array_size().unwrap_or(0) as usize;
                let mut child = self.child_mut(0)?;
                for (k, item) in items.iter().enumerate() {
                    child.set_value(row * size + k, item)?;
                }
            }
            ValueData::List(items) => {
                let offset = self.list_size();
                self.set_list_size(offset + items.len());
                {
                    let mut child = self.child_mut(0)?;
                    for (k, item) in items.iter().enumerate() {
                        child.set_value(offset + k, item)?;
                    }
                }
                put!(ListEntry, ListEntry::new(offset as u64, items.len() as u64));
            }
            ValueData::Struct(fields) => {
                for (i, field) in fields.iter().enumerate() {
                    self.child_mut(i)?.set_value(row, field)?;
                }
            }
        }
        self.set_null(row, false);
        Ok(())
    }
}

/// A vector the extension asked the host for, which it frees when dropped.
pub struct OwnedColumn {
    vector: *mut PtVector,
}

// SAFETY: a vector of the host is plain memory that any thread may use, one at a time.
unsafe impl Send for OwnedColumn {}

impl OwnedColumn {
    /// A new flat vector of `capacity` rows, all valid.
    pub fn new(ty: &LogicalType, capacity: usize) -> Result<OwnedColumn> {
        let owned = OwnedType::new(ty)?;
        // SAFETY: the type lives for the call.
        let vector = unsafe { (host().vector_new)(owned.as_ptr(), capacity as u64) };
        if vector.is_null() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("the host has no vectors of {ty}"),
            ));
        }
        Ok(OwnedColumn { vector })
    }

    /// A vector of one row with `value`.
    pub fn from_value(value: &Value) -> Result<OwnedColumn> {
        let mut column = OwnedColumn::new(value.logical_type(), 1)?;
        column.writer()?.set_value(0, value)?;
        Ok(column)
    }

    /// Takes a vector the host made for the extension (from `setting_get`, `file_glob`).
    ///
    /// # Safety
    ///
    /// `vector` is a vector the host gave the extension to free.
    pub(crate) unsafe fn adopt(vector: *mut PtVector) -> OwnedColumn {
        OwnedColumn { vector }
    }

    pub fn column(&self) -> Result<Column<'_>> {
        // SAFETY: a vector this value owns, which does not change while it is borrowed.
        unsafe { Column::from_raw(self.vector) }
    }

    pub fn writer(&mut self) -> Result<ColumnMut<'_>> {
        // SAFETY: a vector this value owns, borrowed mutably.
        unsafe { ColumnMut::from_raw(self.vector) }
    }

    pub fn raw(&self) -> *mut PtVector {
        self.vector
    }
}

impl Drop for OwnedColumn {
    fn drop(&mut self) {
        // SAFETY: the vector is the host's to free, once.
        unsafe { (host().vector_free)(self.vector) };
    }
}

/// Casts `count` rows of `source` into `target`, a column of the type to cast to; with `try_cast` a row that does not
/// cast is NULL, else the first one is the error (as `CAST` gives it).
pub fn cast_into(source: &Column<'_>, target: &mut ColumnMut<'_>, count: usize, try_cast: bool) -> Result<()> {
    call_host("cast", |error| {
        // SAFETY: two live vectors of the host, the source not changed and the target owned by the caller.
        unsafe { (host().vector_cast)(source.raw(), target.raw(), count as u64, try_cast, error) }
    })
}

/// `count` rows of `source` cast to `ty`, in a new column.
pub fn cast(source: &Column<'_>, count: usize, ty: &LogicalType, try_cast: bool) -> Result<OwnedColumn> {
    let mut target = OwnedColumn::new(ty, count.max(1))?;
    cast_into(source, &mut target.writer()?, count, try_cast)?;
    Ok(target)
}

/// `value` cast to `ty` (as `CAST`).
pub fn cast_value(value: &Value, ty: &LogicalType) -> Result<Value> {
    if value.logical_type() == ty {
        return Ok(value.clone());
    }
    let source = OwnedColumn::from_value(value)?;
    let target = cast(&source.column()?, 1, ty, false)?;
    target.column()?.get_value(0)
}

/// Rows of several columns to read.
pub struct Chunk<'a> {
    columns: Vec<Column<'a>>,
    count: usize,
}

impl<'a> Chunk<'a> {
    /// # Safety
    ///
    /// `chunk` is one the host gave for this call, whose vectors live and do not change while `'a` lasts.
    pub unsafe fn from_raw(chunk: &PtChunk) -> Result<Chunk<'a>> {
        let count = chunk.column_count as usize;
        let vectors: &[*mut PtVector] = if count == 0 || chunk.columns.is_null() {
            &[]
        } else {
            // SAFETY: the host's chunk has `column_count` vectors.
            unsafe { std::slice::from_raw_parts(chunk.columns, count) }
        };
        let columns = vectors
            .iter()
            // SAFETY: the caller's promise, for each vector.
            .map(|&vector| unsafe { Column::from_raw(vector) })
            .collect::<Result<_>>()?;
        Ok(Chunk {
            columns,
            count: chunk.count as usize,
        })
    }

    /// The rows.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub fn column(&self, index: usize) -> &Column<'a> {
        &self.columns[index]
    }

    pub fn columns(&self) -> &[Column<'a>] {
        &self.columns
    }
}

/// Rows of several columns to write: the output of a table function.
pub struct ChunkMut<'a> {
    raw: *mut PtChunk,
    columns: Vec<ColumnMut<'a>>,
    capacity: usize,
}

impl<'a> ChunkMut<'a> {
    /// # Safety
    ///
    /// `chunk` is one the host gave for this call to fill, whose vectors only this writer reaches while `'a` lasts.
    pub unsafe fn from_raw(chunk: *mut PtChunk) -> Result<ChunkMut<'a>> {
        // SAFETY: the caller's promise.
        let raw = unsafe { &*chunk };
        let count = raw.column_count as usize;
        let vectors: &[*mut PtVector] = if count == 0 || raw.columns.is_null() {
            &[]
        } else {
            // SAFETY: the host's chunk has `column_count` vectors.
            unsafe { std::slice::from_raw_parts(raw.columns, count) }
        };
        let columns = vectors
            .iter()
            // SAFETY: the caller's promise, for each vector.
            .map(|&vector| unsafe { ColumnMut::from_raw(vector) })
            .collect::<Result<_>>()?;
        Ok(ChunkMut {
            raw: chunk,
            columns,
            capacity: raw.capacity as usize,
        })
    }

    /// The rows there is room for.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub fn column_mut(&mut self, index: usize) -> &mut ColumnMut<'a> {
        &mut self.columns[index]
    }

    pub fn columns_mut(&mut self) -> &mut [ColumnMut<'a>] {
        &mut self.columns
    }

    /// The rows written; none ends the scan.
    pub fn set_len(&mut self, count: usize) {
        assert!(count <= self.capacity, "{count} rows in a chunk of {}", self.capacity);
        // SAFETY: the chunk the host gave to fill (`from_raw`).
        unsafe { (*self.raw).count = count as u64 };
    }
}
