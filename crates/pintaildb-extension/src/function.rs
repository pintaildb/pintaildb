//! What an extension registers: the traits it implements, and the `extern "C"` functions that the host calls them
//! through.

use crate::column::{Chunk, ChunkMut, ColumnMut, OwnedColumn};
use crate::host::{bytes, guard, quietly, text};
use crate::types::{OwnedStrs, OwnedType, OwnedTypes, logical_types, texts};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_extension_abi::{
    PtAggregateFunction, PtChunk, PtCopyFunction, PtCopyToBindInput, PtError, PtReplacement, PtReplacementScan,
    PtScalarBindInput, PtScalarFunction, PtSetting, PtStr, PtTableBindInput, PtTableBinding, PtTableFunction, PtVector,
    replacement_result, scalar_flags, setting_flags, table_flags,
};
use std::ffi::c_void;
use std::sync::Arc;

// ----------------------------------------------------------------------------------------------------------------
// Scalar functions
// ----------------------------------------------------------------------------------------------------------------

/// A scalar function: the results of a chunk of rows at a time.
pub trait ScalarFunction: Send + Sync + 'static {
    /// The results of the rows of `arguments` (a column per argument) into `result`, which has room for every row.
    fn execute(&self, arguments: &Chunk<'_>, result: &mut ColumnMut<'_>) -> Result<()>;
}

impl<F> ScalarFunction for F
where
    F: Fn(&Chunk<'_>, &mut ColumnMut<'_>) -> Result<()> + Send + Sync + 'static,
{
    fn execute(&self, arguments: &Chunk<'_>, result: &mut ColumnMut<'_>) -> Result<()> {
        self(arguments, result)
    }
}

/// What the bind of a scalar function sees.
pub struct ScalarBindInput {
    /// the types of the arguments, after their casts to the parameters
    pub argument_types: Vec<LogicalType>,
    /// the value of each argument that is a constant
    pub constants: Vec<Option<Value>>,
}

type ScalarBind = dyn Fn(&ScalarBindInput) -> Result<Arc<dyn ScalarFunction>> + Send + Sync;

/// A scalar function overload to register.
pub struct Scalar {
    pub name: String,
    pub arguments: Vec<LogicalType>,
    /// the type of any number of arguments after `arguments`
    pub varargs: Option<LogicalType>,
    pub return_type: LogicalType,
    /// a NULL argument does not make the result NULL by itself
    pub special_null_handling: bool,
    pub volatile: bool,
    function: Arc<dyn ScalarFunction>,
    bind: Option<Box<ScalarBind>>,
}

impl Scalar {
    pub fn new(
        name: impl Into<String>,
        arguments: Vec<LogicalType>,
        return_type: LogicalType,
        function: impl ScalarFunction,
    ) -> Scalar {
        Scalar {
            name: name.into(),
            arguments,
            varargs: None,
            return_type,
            special_null_handling: false,
            volatile: false,
            function: Arc::new(function),
            bind: None,
        }
    }

    pub fn varargs(mut self, ty: LogicalType) -> Scalar {
        self.varargs = Some(ty);
        self
    }

    pub fn special_null_handling(mut self) -> Scalar {
        self.special_null_handling = true;
        self
    }

    pub fn volatile(mut self) -> Scalar {
        self.volatile = true;
        self
    }

    /// Binds each call: the function `bind` gives runs it, in place of the one given to [`Scalar::new`].
    pub fn bind(
        mut self,
        bind: impl Fn(&ScalarBindInput) -> Result<Arc<dyn ScalarFunction>> + Send + Sync + 'static,
    ) -> Scalar {
        self.bind = Some(Box::new(bind));
        self
    }
}

struct ScalarData {
    function: Arc<dyn ScalarFunction>,
    bind: Option<Box<ScalarBind>>,
}

unsafe extern "C" fn scalar_bind(
    data: *mut c_void,
    input: *const PtScalarBindInput,
    bound: *mut *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `data` is the `ScalarData` this SDK registered, and `input` and `bound` are the host's for
            // this call.
            let (data, input) = (&*data.cast::<ScalarData>(), &*input);
            let argument_types = logical_types(input.argument_types, input.argument_count)?;
            let mut constants = Vec::with_capacity(argument_types.len());
            for i in 0..input.argument_count as usize {
                let vector = if input.constants.is_null() {
                    std::ptr::null_mut()
                } else {
                    *input.constants.add(i)
                };
                constants.push(if vector.is_null() {
                    None
                } else {
                    Some(crate::column::Column::from_raw(vector)?.get_value(0)?)
                });
            }
            let function = match &data.bind {
                Some(bind) => bind(&ScalarBindInput {
                    argument_types,
                    constants,
                })?,
                None => data.function.clone(),
            };
            *bound = Box::into_raw(Box::new(function)).cast();
            Ok(())
        })
    }
}

unsafe extern "C" fn scalar_execute(
    data: *mut c_void,
    bound: *mut c_void,
    arguments: *const PtChunk,
    result: *mut PtVector,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `bound` is null or what `scalar_bind` made; the chunk and the result are the host's for this
            // call.
            let function: &Arc<dyn ScalarFunction> = if bound.is_null() {
                &(*data.cast::<ScalarData>()).function
            } else {
                &*bound.cast::<Arc<dyn ScalarFunction>>()
            };
            let arguments = Chunk::from_raw(&*arguments)?;
            let mut result = ColumnMut::from_raw(result)?;
            function.execute(&arguments, &mut result)
        })
    }
}

unsafe extern "C" fn scalar_destroy_bound(_data: *mut c_void, bound: *mut c_void) {
    if !bound.is_null() {
        // SAFETY: what `scalar_bind` made, freed once.
        quietly(|| drop(unsafe { Box::from_raw(bound.cast::<Arc<dyn ScalarFunction>>()) }));
    }
}

unsafe extern "C" fn destroy_box<T>(data: *mut c_void) {
    if !data.is_null() {
        // SAFETY: a `Box<T>` this SDK made for the host, freed once.
        quietly(|| drop(unsafe { Box::from_raw(data.cast::<T>()) }));
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Table functions
// ----------------------------------------------------------------------------------------------------------------

/// What the bind of a table function sees.
pub struct TableBindInput {
    /// the positional parameters, cast to the overload's types
    pub parameters: Vec<Value>,
    /// the named parameters the call gives, cast to their types
    pub named_parameters: Vec<(String, Value)>,
    /// for COPY FROM: the columns it reads into, which are to be the function's; else empty
    pub expected_names: Vec<String>,
    pub expected_types: Vec<LogicalType>,
}

impl TableBindInput {
    /// The named parameter `name`, if the call gives it.
    pub fn named(&self, name: &str) -> Option<&Value> {
        self.named_parameters
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }
}

/// What the bind of a table function gives.
pub struct TableBinding {
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    /// how many rows the scan gives, and whether exactly
    pub cardinality: Option<(u64, bool)>,
    pub scan: Box<dyn TableScan>,
}

/// A table function.
pub trait TableFunction: Send + Sync + 'static {
    /// Binds a call. An error is a binder error of the query.
    fn bind(&self, input: &TableBindInput) -> Result<TableBinding>;
}

/// A bound call of a table function.
pub trait TableScan: Send + Sync + 'static {
    /// A scan of the columns `column_ids` (all, unless the function has projection pushdown).
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableRun>>;
}

/// A running scan.
pub trait TableRun: Send + 'static {
    /// The next rows into `output` (a column per column of the scan), with [`ChunkMut::set_len`]; none ends the scan.
    fn next(&mut self, output: &mut ChunkMut<'_>) -> Result<()>;
}

/// A table function overload to register.
pub struct Table {
    pub name: String,
    pub arguments: Vec<LogicalType>,
    pub named_parameters: Vec<(String, LogicalType)>,
    pub projection_pushdown: bool,
    function: Box<dyn TableFunction>,
}

impl Table {
    pub fn new(name: impl Into<String>, arguments: Vec<LogicalType>, function: impl TableFunction) -> Table {
        Table {
            name: name.into(),
            arguments,
            named_parameters: Vec::new(),
            projection_pushdown: false,
            function: Box::new(function),
        }
    }

    pub fn named(mut self, name: impl Into<String>, ty: LogicalType) -> Table {
        self.named_parameters.push((name.into(), ty));
        self
    }

    pub fn projection_pushdown(mut self) -> Table {
        self.projection_pushdown = true;
        self
    }
}

/// A [`PtTableFunction`] and what it points to, for one registration.
pub(crate) struct RawTable {
    pub raw: PtTableFunction,
    _name: String,
    _arguments: OwnedTypes,
    _named_names: OwnedStrs,
    _named_types: OwnedTypes,
}

impl RawTable {
    pub(crate) fn new(table: Table) -> Result<RawTable> {
        let arguments = OwnedTypes::new(&table.arguments)?;
        let named_names = OwnedStrs::new(table.named_parameters.iter().map(|(n, _)| n));
        let named_types = OwnedTypes::new(table.named_parameters.iter().map(|(_, t)| t))?;
        let name = table.name;
        let raw = PtTableFunction {
            size: size_of::<PtTableFunction>() as u64,
            name: PtStr::new(&name),
            argument_count: arguments.len() as u64,
            arguments: arguments.as_ptr(),
            named_count: named_names.len() as u64,
            named_names: named_names.as_ptr(),
            named_types: named_types.as_ptr(),
            flags: if table.projection_pushdown {
                table_flags::PROJECTION_PUSHDOWN
            } else {
                0
            },
            data: Box::into_raw(Box::new(table.function)).cast(),
            bind: Some(table_bind),
            init: Some(table_init),
            next: Some(table_next),
            destroy_run: Some(table_destroy_run),
            destroy_bound: Some(table_destroy_bound),
            destroy: Some(destroy_box::<Box<dyn TableFunction>>),
        };
        Ok(RawTable {
            raw,
            _name: name,
            _arguments: arguments,
            _named_names: named_names,
            _named_types: named_types,
        })
    }
}

/// The values of `count` vectors of one row.
///
/// # Safety
///
/// `vectors` points to `count` live vectors of the host.
unsafe fn values(vectors: *const *mut PtVector, count: u64) -> Result<Vec<Value>> {
    if count == 0 || vectors.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: the caller's promise.
    let vectors = unsafe { std::slice::from_raw_parts(vectors, count as usize) };
    vectors
        .iter()
        // SAFETY: as above, for each vector.
        .map(|&vector| unsafe { crate::column::Column::from_raw(vector) }?.get_value(0))
        .collect()
}

unsafe extern "C" fn table_bind(
    data: *mut c_void,
    input: *const PtTableBindInput,
    binding: *mut PtTableBinding,
    bound: *mut *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `data` is the function this SDK registered; the input, binding and `bound` are the host's for
            // this call.
            let (function, input) = (&*data.cast::<Box<dyn TableFunction>>(), &*input);
            let names = texts(input.named_names, input.named_count);
            let named_values = values(input.named_values, input.named_count)?;
            let bind_input = TableBindInput {
                parameters: values(input.parameters, input.parameter_count)?,
                named_parameters: names.into_iter().zip(named_values).collect(),
                expected_names: texts(input.expected_names, input.expected_count),
                expected_types: logical_types(input.expected_types, input.expected_count)?,
            };
            let result = function.bind(&bind_input)?;
            if result.names.len() != result.types.len() {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "a table function gave as many names as types",
                ));
            }
            let host = crate::host::host();
            for (name, ty) in result.names.iter().zip(&result.types) {
                let ty = OwnedType::new(ty)?;
                (host.table_binding_add_column)(binding, PtStr::new(name), ty.as_ptr());
            }
            if let Some((rows, exact)) = result.cardinality {
                (host.table_binding_set_cardinality)(binding, rows, exact);
            }
            *bound = Box::into_raw(Box::new(result.scan)).cast();
            Ok(())
        })
    }
}

unsafe extern "C" fn table_init(
    _data: *mut c_void,
    bound: *mut c_void,
    column_ids: *const u64,
    column_count: u64,
    run: *mut *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `bound` is what `table_bind` made; the ids are the host's for this call.
            let scan = &*bound.cast::<Box<dyn TableScan>>();
            let ids: Vec<usize> = if column_count == 0 || column_ids.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(column_ids, column_count as usize)
                    .iter()
                    .map(|&id| id as usize)
                    .collect()
            };
            *run = Box::into_raw(Box::new(scan.init(&ids)?)).cast();
            Ok(())
        })
    }
}

unsafe extern "C" fn table_next(
    _data: *mut c_void,
    _bound: *mut c_void,
    run: *mut c_void,
    output: *mut PtChunk,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `run` is what `table_init` made, used by one thread at a time; the output is the host's.
            let run = &mut *run.cast::<Box<dyn TableRun>>();
            (*output).count = 0;
            let mut output = ChunkMut::from_raw(output)?;
            run.next(&mut output)
        })
    }
}

unsafe extern "C" fn table_destroy_run(_data: *mut c_void, run: *mut c_void) {
    if !run.is_null() {
        // SAFETY: what `table_init` made, freed once.
        quietly(|| drop(unsafe { Box::from_raw(run.cast::<Box<dyn TableRun>>()) }));
    }
}

unsafe extern "C" fn table_destroy_bound(_data: *mut c_void, bound: *mut c_void) {
    if !bound.is_null() {
        // SAFETY: what `table_bind` made, freed once.
        quietly(|| drop(unsafe { Box::from_raw(bound.cast::<Box<dyn TableScan>>()) }));
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Aggregate functions
// ----------------------------------------------------------------------------------------------------------------

/// An aggregate function, with a state per group.
pub trait AggregateFunction: Send + Sync + 'static {
    type State: Send + 'static;

    /// A new state.
    fn new_state(&self) -> Result<Self::State>;
    /// Adds the rows of `input` (a column per argument) to the states: row `i` goes to `states[rows[i]]`.
    fn update(&self, input: &Chunk<'_>, states: &mut [&mut Self::State], rows: &[usize]) -> Result<()>;
    /// `source` into `target`.
    fn combine(&self, source: &Self::State, target: &mut Self::State) -> Result<()>;
    /// The result of `states[i]` into row `i` of `result`.
    fn finalize(&self, states: &[&Self::State], result: &mut ColumnMut<'_>) -> Result<()>;
}

/// An aggregate function overload to register.
pub struct Aggregate {
    pub name: String,
    pub arguments: Vec<LogicalType>,
    pub return_type: LogicalType,
    make: Box<dyn FnOnce() -> AggregateCallbacks>,
}

struct AggregateCallbacks {
    data: *mut c_void,
    state_new: pintaildb_extension_abi::AggregateStateNewFn,
    state_destroy: pintaildb_extension_abi::DestroyStateFn,
    update: pintaildb_extension_abi::AggregateUpdateFn,
    combine: pintaildb_extension_abi::AggregateCombineFn,
    finalize: pintaildb_extension_abi::AggregateFinalizeFn,
    destroy: pintaildb_extension_abi::DestroyFn,
}

impl Aggregate {
    pub fn new<A: AggregateFunction>(
        name: impl Into<String>,
        arguments: Vec<LogicalType>,
        return_type: LogicalType,
        function: A,
    ) -> Aggregate {
        Aggregate {
            name: name.into(),
            arguments,
            return_type,
            make: Box::new(move || AggregateCallbacks {
                data: Box::into_raw(Box::new(function)).cast(),
                state_new: aggregate_state_new::<A>,
                state_destroy: aggregate_state_destroy::<A>,
                update: aggregate_update::<A>,
                combine: aggregate_combine::<A>,
                finalize: aggregate_finalize::<A>,
                destroy: destroy_box::<A>,
            }),
        }
    }
}

unsafe extern "C" fn aggregate_state_new<A: AggregateFunction>(
    data: *mut c_void,
    state: *mut *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `data` is the `A` this SDK registered; `state` is the host's.
            let function = &*data.cast::<A>();
            *state = Box::into_raw(Box::new(function.new_state()?)).cast();
            Ok(())
        })
    }
}

unsafe extern "C" fn aggregate_state_destroy<A: AggregateFunction>(_data: *mut c_void, state: *mut c_void) {
    if !state.is_null() {
        // SAFETY: a state `aggregate_state_new::<A>` made, freed once.
        quietly(|| drop(unsafe { Box::from_raw(state.cast::<A::State>()) }));
    }
}

/// The states of an array the host gave.
///
/// # Safety
///
/// `states` points to `count` distinct states of `A` that nothing else uses during the call.
unsafe fn states_mut<'a, A: AggregateFunction>(states: *const *mut c_void, count: u64) -> Vec<&'a mut A::State> {
    if count == 0 || states.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller's promise.
    let states = unsafe { std::slice::from_raw_parts(states, count as usize) };
    // SAFETY: as above: each pointer is a distinct live state.
    states.iter().map(|&s| unsafe { &mut *s.cast::<A::State>() }).collect()
}

unsafe extern "C" fn aggregate_update<A: AggregateFunction>(
    data: *mut c_void,
    input: *const PtChunk,
    states: *const *mut c_void,
    state_count: u64,
    rows: *const u64,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: the host's chunk, states (distinct, ABI) and a row index for each row of the chunk.
            let function = &*data.cast::<A>();
            let input = Chunk::from_raw(&*input)?;
            let mut states = states_mut::<A>(states, state_count);
            let rows: Vec<usize> = if input.is_empty() || rows.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(rows, input.len())
                    .iter()
                    .map(|&r| r as usize)
                    .collect()
            };
            if rows.iter().any(|&r| r >= states.len()) {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "a row of an aggregate without its state",
                ));
            }
            function.update(&input, &mut states, &rows)
        })
    }
}

unsafe extern "C" fn aggregate_combine<A: AggregateFunction>(
    data: *mut c_void,
    sources: *const *mut c_void,
    targets: *const *mut c_void,
    count: u64,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: the host's states: `count` sources and as many targets, none of them the same.
            let function = &*data.cast::<A>();
            let sources = states_mut::<A>(sources, count);
            let targets = states_mut::<A>(targets, count);
            for (source, target) in sources.into_iter().zip(targets) {
                function.combine(source, target)?;
            }
            Ok(())
        })
    }
}

unsafe extern "C" fn aggregate_finalize<A: AggregateFunction>(
    data: *mut c_void,
    states: *const *mut c_void,
    count: u64,
    result: *mut PtVector,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: the host's states and result vector for this call.
            let function = &*data.cast::<A>();
            let states = states_mut::<A>(states, count);
            let states: Vec<&A::State> = states.into_iter().map(|s| &*s).collect();
            let mut result = ColumnMut::from_raw(result)?;
            function.finalize(&states, &mut result)
        })
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Copy functions
// ----------------------------------------------------------------------------------------------------------------

/// What the bind of a COPY TO sees.
pub struct CopyToBindInput {
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    /// the options of the COPY as written (without FORMAT), each with its values
    pub options: Vec<(String, Vec<Value>)>,
}

/// The COPY TO of a copy function.
pub trait CopyTo: Send + Sync + 'static {
    /// Binds a COPY TO. An error is a binder error of the query.
    fn bind(&self, input: &CopyToBindInput) -> Result<Box<dyn CopyToBound>>;
}

/// A bound COPY TO.
pub trait CopyToBound: Send + Sync + 'static {
    /// Starts writing the file at `path`.
    fn init(&self, path: &str) -> Result<Box<dyn CopyToSink>>;
}

/// A COPY TO writing its file.
pub trait CopyToSink: Send + 'static {
    fn sink(&mut self, chunk: &Chunk<'_>) -> Result<()>;
    /// After the last rows.
    fn finalize(&mut self) -> Result<()>;
}

/// A copy function to register: `COPY ... (FORMAT name)`.
pub struct Copy {
    pub name: String,
    to: Option<Box<dyn CopyTo>>,
    from: Option<Table>,
}

impl Copy {
    pub fn new(name: impl Into<String>) -> Copy {
        Copy {
            name: name.into(),
            to: None,
            from: None,
        }
    }

    /// COPY TO with this format.
    pub fn to(mut self, copy_to: impl CopyTo) -> Copy {
        self.to = Some(Box::new(copy_to));
        self
    }

    /// COPY FROM with this format: the table function that reads the file (its path the parameter, the table's
    /// columns the expected ones).
    pub fn from(mut self, table: Table) -> Copy {
        self.from = Some(table);
        self
    }
}

unsafe extern "C" fn copy_to_bind(
    data: *mut c_void,
    input: *const PtCopyToBindInput,
    bound: *mut *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `data` is the `CopyTo` this SDK registered; the input is the host's for this call.
            let (copy_to, input) = (&*data.cast::<Box<dyn CopyTo>>(), &*input);
            let option_names = texts(input.option_names, input.option_count);
            let counts: &[u64] = if input.option_count == 0 || input.option_value_counts.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(input.option_value_counts, input.option_count as usize)
            };
            let all = values(input.option_values, counts.iter().sum())?;
            let mut all = all.into_iter();
            let options = option_names
                .into_iter()
                .zip(counts)
                .map(|(name, &count)| (name, all.by_ref().take(count as usize).collect()))
                .collect();
            let bind_input = CopyToBindInput {
                names: texts(input.names, input.column_count),
                types: logical_types(input.types, input.column_count)?,
                options,
            };
            *bound = Box::into_raw(Box::new(copy_to.bind(&bind_input)?)).cast();
            Ok(())
        })
    }
}

unsafe extern "C" fn copy_to_init(
    _data: *mut c_void,
    bound: *mut c_void,
    path: PtStr,
    sink: *mut *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `bound` is what `copy_to_bind` made; the path lives for the call.
            let bound = &*bound.cast::<Box<dyn CopyToBound>>();
            *sink = Box::into_raw(Box::new(bound.init(&text(path))?)).cast();
            Ok(())
        })
    }
}

unsafe extern "C" fn copy_to_sink(
    _data: *mut c_void,
    _bound: *mut c_void,
    sink: *mut c_void,
    chunk: *const PtChunk,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: `sink` is what `copy_to_init` made, used by one thread at a time; the chunk is the host's.
            let sink = &mut *sink.cast::<Box<dyn CopyToSink>>();
            sink.sink(&Chunk::from_raw(&*chunk)?)
        })
    }
}

unsafe extern "C" fn copy_to_finalize(
    _data: *mut c_void,
    _bound: *mut c_void,
    sink: *mut c_void,
    error: *const PtError,
) -> bool {
    // SAFETY: the host passes the error sink of this call.
    unsafe {
        guard(error, || {
            // SAFETY: as `copy_to_sink`.
            let sink = &mut *sink.cast::<Box<dyn CopyToSink>>();
            sink.finalize()
        })
    }
}

unsafe extern "C" fn copy_to_destroy_sink(_data: *mut c_void, sink: *mut c_void) {
    if !sink.is_null() {
        // SAFETY: what `copy_to_init` made, freed once.
        quietly(|| drop(unsafe { Box::from_raw(sink.cast::<Box<dyn CopyToSink>>()) }));
    }
}

unsafe extern "C" fn copy_to_destroy_bound(_data: *mut c_void, bound: *mut c_void) {
    if !bound.is_null() {
        // SAFETY: what `copy_to_bind` made, freed once.
        quietly(|| drop(unsafe { Box::from_raw(bound.cast::<Box<dyn CopyToBound>>()) }));
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Replacement scans and settings
// ----------------------------------------------------------------------------------------------------------------

/// What a replacement scan reads in place of a table: the table function `function` with `parameters`.
pub struct Replacement {
    pub function: String,
    pub parameters: Vec<Value>,
}

type ReplacementFn = dyn Fn(&str) -> Option<Result<Replacement>> + Send + Sync;

unsafe extern "C" fn replacement_scan(
    data: *mut c_void,
    table_name: PtStr,
    replacement: *mut PtReplacement,
    error: *const PtError,
) -> i32 {
    let mut replaced = false;
    // SAFETY: the host passes the error sink of this call.
    let ok = unsafe {
        guard(error, || {
            // SAFETY: `data` is the scan this SDK registered; the name and the replacement are the host's.
            let scan = &*data.cast::<Box<ReplacementFn>>();
            let name = String::from_utf8_lossy(bytes(table_name)).into_owned();
            let Some(found) = scan(&name) else {
                return Ok(());
            };
            let found = found?;
            let parameters = found
                .parameters
                .iter()
                .map(OwnedColumn::from_value)
                .collect::<Result<Vec<_>>>()?;
            let raw: Vec<*mut PtVector> = parameters.iter().map(OwnedColumn::raw).collect();
            (crate::host::host().replacement_set_function)(
                replacement,
                PtStr::new(&found.function),
                raw.as_ptr(),
                raw.len() as u64,
            );
            replaced = true;
            Ok(())
        })
    };
    match (ok, replaced) {
        (false, _) => replacement_result::ERROR,
        (true, true) => replacement_result::REPLACED,
        (true, false) => replacement_result::NONE,
    }
}

/// A setting to register: `SET name = ...` and `current_setting('name')`.
pub struct Setting {
    pub name: String,
    pub description: String,
    /// the value it starts with, whose type is the setting's
    pub default_value: Value,
    /// a SET without a scope sets it for the database, not the session
    pub global_default: bool,
}

/// The value of setting `name` for the query being bound (call it from a bind); `None` if there is no such setting.
pub fn current_setting(name: &str) -> Result<Option<Value>> {
    let mut vector: *mut PtVector = std::ptr::null_mut();
    let mut slot = crate::host::ErrorSlot::default();
    let sink = slot.sink();
    // SAFETY: the name lives for the call; the host sets `vector` to a vector the extension frees.
    let found = unsafe { (crate::host::host().setting_get)(PtStr::new(name), &mut vector, &sink) };
    if let Some(error) = slot.error() {
        return Err(error);
    }
    if !found || vector.is_null() {
        return Ok(None);
    }
    // SAFETY: the host gave this vector to the extension to free.
    let owned = unsafe { OwnedColumn::adopt(vector) };
    Ok(Some(owned.column()?.get_value(0)?))
}

// ----------------------------------------------------------------------------------------------------------------
// Registering
// ----------------------------------------------------------------------------------------------------------------

/// What an extension's init gets: where it registers what it adds.
pub struct Extension {
    info: *mut pintaildb_extension_abi::ExtensionInfo,
}

impl Extension {
    /// # Safety
    ///
    /// `info` is the host's for the entry point that is running.
    pub(crate) unsafe fn new(info: *mut pintaildb_extension_abi::ExtensionInfo) -> Extension {
        Extension { info }
    }

    fn register<T>(&self, what: &str, register: pintaildb_extension_abi::RegisterFn<T>, raw: &T) -> Result<()> {
        // SAFETY: the entry point's info, and a definition that lives for the call.
        if unsafe { register(self.info, raw) } {
            Ok(())
        } else {
            // the host reported why in the info's error, which keeps the first error it gets
            Err(Error::new(ErrorKind::Internal, format!("the host refused {what}")))
        }
    }

    /// Registers a scalar function overload.
    pub fn scalar(&mut self, scalar: Scalar) -> Result<()> {
        let arguments = OwnedTypes::new(&scalar.arguments)?;
        let varargs = scalar.varargs.as_ref().map(OwnedType::new).transpose()?;
        let return_type = OwnedType::new(&scalar.return_type)?;
        let mut flags = 0;
        if scalar.special_null_handling {
            flags |= scalar_flags::SPECIAL_NULL_HANDLING;
        }
        if scalar.volatile {
            flags |= scalar_flags::VOLATILE;
        }
        let data = Box::into_raw(Box::new(ScalarData {
            function: scalar.function,
            bind: scalar.bind,
        }));
        let raw = PtScalarFunction {
            size: size_of::<PtScalarFunction>() as u64,
            name: PtStr::new(&scalar.name),
            argument_count: arguments.len() as u64,
            arguments: arguments.as_ptr(),
            varargs: varargs.as_ref().map_or(std::ptr::null(), OwnedType::as_ptr),
            return_type: return_type.as_ptr(),
            flags,
            data: data.cast(),
            bind: Some(scalar_bind),
            execute: Some(scalar_execute),
            destroy_bound: Some(scalar_destroy_bound),
            destroy: Some(destroy_box::<ScalarData>),
        };
        self.register(
            &format!("the function {}", scalar.name),
            crate::host::host().register_scalar,
            &raw,
        )
    }

    /// Registers a table function overload.
    pub fn table(&mut self, table: Table) -> Result<()> {
        let name = table.name.clone();
        let raw = RawTable::new(table)?;
        self.register(
            &format!("the table function {name}"),
            crate::host::host().register_table,
            &raw.raw,
        )
    }

    /// Registers an aggregate function overload.
    pub fn aggregate(&mut self, aggregate: Aggregate) -> Result<()> {
        let arguments = OwnedTypes::new(&aggregate.arguments)?;
        let return_type = OwnedType::new(&aggregate.return_type)?;
        let callbacks = (aggregate.make)();
        let raw = PtAggregateFunction {
            size: size_of::<PtAggregateFunction>() as u64,
            name: PtStr::new(&aggregate.name),
            argument_count: arguments.len() as u64,
            arguments: arguments.as_ptr(),
            return_type: return_type.as_ptr(),
            data: callbacks.data,
            state_new: Some(callbacks.state_new),
            state_destroy: Some(callbacks.state_destroy),
            update: Some(callbacks.update),
            combine: Some(callbacks.combine),
            finalize: Some(callbacks.finalize),
            destroy: Some(callbacks.destroy),
        };
        self.register(
            &format!("the aggregate {}", aggregate.name),
            crate::host::host().register_aggregate,
            &raw,
        )
    }

    /// Registers a copy function.
    pub fn copy(&mut self, copy: Copy) -> Result<()> {
        let from = copy.from.map(RawTable::new).transpose()?;
        let has_to = copy.to.is_some();
        let data: *mut c_void = match copy.to {
            Some(to) => Box::into_raw(Box::new(to)).cast(),
            None => std::ptr::null_mut(),
        };
        let raw = PtCopyFunction {
            size: size_of::<PtCopyFunction>() as u64,
            name: PtStr::new(&copy.name),
            data,
            to_bind: has_to.then_some(copy_to_bind as _),
            to_init: has_to.then_some(copy_to_init as _),
            to_sink: has_to.then_some(copy_to_sink as _),
            to_finalize: has_to.then_some(copy_to_finalize as _),
            to_destroy_sink: has_to.then_some(copy_to_destroy_sink as _),
            to_destroy_bound: has_to.then_some(copy_to_destroy_bound as _),
            copy_from: from.as_ref().map_or(std::ptr::null(), |from| &from.raw),
            destroy: has_to.then_some(destroy_box::<Box<dyn CopyTo>> as _),
        };
        self.register(
            &format!("the copy function {}", copy.name),
            crate::host::host().register_copy,
            &raw,
        )
    }

    /// Registers a replacement scan: for a table name the catalog does not have, what to read in its place.
    pub fn replacement_scan(
        &mut self,
        scan: impl Fn(&str) -> Option<Result<Replacement>> + Send + Sync + 'static,
    ) -> Result<()> {
        let scan: Box<ReplacementFn> = Box::new(scan);
        let raw = PtReplacementScan {
            size: size_of::<PtReplacementScan>() as u64,
            data: Box::into_raw(Box::new(scan)).cast(),
            scan: Some(replacement_scan),
            destroy: Some(destroy_box::<Box<ReplacementFn>>),
        };
        self.register(
            "a replacement scan",
            crate::host::host().register_replacement_scan,
            &raw,
        )
    }

    /// Registers a setting.
    pub fn setting(&mut self, setting: Setting) -> Result<()> {
        let default = OwnedColumn::from_value(&setting.default_value)?;
        let raw = PtSetting {
            size: size_of::<PtSetting>() as u64,
            name: PtStr::new(&setting.name),
            description: PtStr::new(&setting.description),
            default_value: default.raw(),
            flags: if setting.global_default {
                setting_flags::GLOBAL_DEFAULT
            } else {
                0
            },
        };
        self.register(
            &format!("the setting {}", setting.name),
            crate::host::host().register_setting,
            &raw,
        )
    }
}
