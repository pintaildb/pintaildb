//! What an extension registers, as the engine's own functions: each wraps the extension's callbacks and data.

use crate::vector::{HostVector, InputChunk, InputValues};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, CopyToBindInput, CopyToBound, CopyToSink, CopyToUdf, ScalarUdf, ScalarUdfBindInput,
    ScalarUdfExecutor, TableUdf, TableUdfBindInput, TableUdfBinding, TableUdfRun, TableUdfScan, UdfState,
};
use pintaildb_core::planner::expression::BoundExprKind;
use pintaildb_extension::host::ErrorSlot;
use pintaildb_extension::types::{OwnedStrs, OwnedTypes};
use pintaildb_extension_abi::{
    AggregateCombineFn, AggregateFinalizeFn, AggregateStateNewFn, AggregateUpdateFn, CopyToBindFn, CopyToFinalizeFn,
    CopyToInitFn, CopyToSinkFn, DestroyFn, DestroyStateFn, PtChunk, PtCopyToBindInput, PtError, PtScalarBindInput,
    PtStr, PtTableBindInput, PtTableBinding, PtType, PtVector, ScalarBindFn, ScalarExecuteFn, TableBindFn, TableInitFn,
    TableNextFn,
};
use std::ffi::c_void;
use std::sync::Arc;

/// A pointer of the extension's (its data or state), which the ABI lets any thread use.
#[derive(Clone, Copy)]
pub(crate) struct ExtPtr(pub *mut c_void);

// SAFETY: the ABI requires what an extension registers to be usable from any thread (`Send + Sync`).
unsafe impl Send for ExtPtr {}
// SAFETY: as above.
unsafe impl Sync for ExtPtr {}

/// Calls an extension's callback with an error sink, and turns `false` into the error it reported.
fn call(what: &str, f: impl FnOnce(*const PtError) -> bool) -> Result<()> {
    let mut slot = ErrorSlot::default();
    let sink = slot.sink();
    if f(&sink) {
        Ok(())
    } else {
        Err(slot.take(&format!("the extension's {what} failed")))
    }
}

/// The data of a registered function, freed by the extension's destroy once nothing uses it.
pub(crate) struct ExtData {
    pub data: ExtPtr,
    pub destroy: Option<DestroyFn>,
}

impl Drop for ExtData {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy {
            // SAFETY: the extension's data, given back once to its destroy, as the ABI says.
            unsafe { destroy(self.data.0) };
        }
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Scalar functions
// ----------------------------------------------------------------------------------------------------------------

pub(crate) struct ExtScalar {
    pub data: Arc<ExtData>,
    pub bind: Option<ScalarBindFn>,
    pub execute: ScalarExecuteFn,
    pub destroy_bound: Option<DestroyStateFn>,
}

struct ExtScalarBound {
    data: Arc<ExtData>,
    bound: ExtPtr,
    execute: ScalarExecuteFn,
    destroy_bound: Option<DestroyStateFn>,
}

impl Drop for ExtScalarBound {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy_bound
            && !self.bound.0.is_null()
        {
            // SAFETY: what the extension's bind made, given back once.
            unsafe { destroy(self.data.data.0, self.bound.0) };
        }
    }
}

impl ScalarUdf for ExtScalar {
    fn bind(&self, input: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        let mut bound = std::ptr::null_mut();
        if let Some(bind) = self.bind {
            let types = OwnedTypes::new(input.arguments.iter().map(|a| &a.return_type))?;
            let constants: Vec<Option<Value>> = input
                .arguments
                .iter()
                .map(|a| match &a.kind {
                    BoundExprKind::Constant(value) => Some(value.clone()),
                    _ => None,
                })
                .collect();
            let values = InputValues::new(constants.iter().flatten())?;
            let mut given = values.as_ptr();
            let raw_constants: Vec<*mut PtVector> = constants
                .iter()
                .map(|c| match c {
                    // SAFETY: `given` walks the vectors of `values`, one for each constant, in order.
                    Some(_) => unsafe {
                        let vector = *given;
                        given = given.add(1);
                        vector
                    },
                    None => std::ptr::null_mut(),
                })
                .collect();
            let raw = PtScalarBindInput {
                size: size_of::<PtScalarBindInput>() as u64,
                argument_count: types.len() as u64,
                argument_types: types.as_ptr(),
                constants: raw_constants.as_ptr(),
            };
            // SAFETY: the extension's bind, with its data and an input that lives for the call.
            call("bind", |error| unsafe {
                bind(self.data.data.0, &raw, &mut bound, error)
            })?;
        }
        Ok(Arc::new(ExtScalarBound {
            data: self.data.clone(),
            bound: ExtPtr(bound),
            execute: self.execute,
            destroy_bound: self.destroy_bound,
        }))
    }
}

impl ScalarUdfExecutor for ExtScalarBound {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let input = InputChunk::new(arguments)?;
        let mut output = HostVector::borrowed(result, arguments.len(), true)?;
        let chunk = input.raw();
        let output_raw = output.as_raw();
        call("function", |error| {
            // SAFETY: the extension's execute, with its data and bound state, and vectors that live for the call.
            unsafe { (self.execute)(self.data.data.0, self.bound.0, &chunk, output_raw, error) }
        })
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Table functions
// ----------------------------------------------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct TableCallbacks {
    pub bind: TableBindFn,
    pub init: TableInitFn,
    pub next: TableNextFn,
    pub destroy_run: Option<DestroyStateFn>,
    pub destroy_bound: Option<DestroyStateFn>,
}

pub(crate) struct ExtTable {
    pub data: Arc<ExtData>,
    pub callbacks: TableCallbacks,
}

/// What the extension's table bind adds its columns to.
#[derive(Default)]
pub(crate) struct Binding {
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    pub cardinality: Option<(u64, bool)>,
    pub error: Option<Error>,
}

struct ExtTableBound {
    data: Arc<ExtData>,
    bound: ExtPtr,
    callbacks: TableCallbacks,
}

impl Drop for ExtTableBound {
    fn drop(&mut self) {
        if let Some(destroy) = self.callbacks.destroy_bound
            && !self.bound.0.is_null()
        {
            // SAFETY: what the extension's bind made, given back once.
            unsafe { destroy(self.data.data.0, self.bound.0) };
        }
    }
}

struct ExtTableScan(Arc<ExtTableBound>);

struct ExtTableRun {
    bound: Arc<ExtTableBound>,
    run: ExtPtr,
}

impl Drop for ExtTableRun {
    fn drop(&mut self) {
        if let Some(destroy) = self.bound.callbacks.destroy_run
            && !self.run.0.is_null()
        {
            // SAFETY: what the extension's init made, given back once.
            unsafe { destroy(self.bound.data.data.0, self.run.0) };
        }
    }
}

impl TableUdf for ExtTable {
    fn bind(&self, input: TableUdfBindInput) -> Result<TableUdfBinding> {
        let parameters = InputValues::new(&input.parameters)?;
        let named_names = OwnedStrs::new(input.named_parameters.iter().map(|(n, _)| n));
        let named_values = InputValues::new(input.named_parameters.iter().map(|(_, v)| v))?;
        let expected_names = OwnedStrs::new(&input.expected_names);
        let expected_types = OwnedTypes::new(&input.expected_types)?;
        let raw = PtTableBindInput {
            size: size_of::<PtTableBindInput>() as u64,
            parameter_count: parameters.len() as u64,
            parameters: parameters.as_ptr(),
            named_count: named_values.len() as u64,
            named_names: named_names.as_ptr(),
            named_values: named_values.as_ptr(),
            expected_count: expected_types.len() as u64,
            expected_names: expected_names.as_ptr(),
            expected_types: expected_types.as_ptr(),
        };
        let mut binding = Binding::default();
        let mut bound = std::ptr::null_mut();
        let binding_raw = std::ptr::from_mut(&mut binding).cast::<PtTableBinding>();
        let result = call("bind", |error| {
            // SAFETY: the extension's bind, with its data, and an input and binding that live for the call.
            unsafe { (self.callbacks.bind)(self.data.data.0, &raw, binding_raw, &mut bound, error) }
        });
        let bound = Arc::new(ExtTableBound {
            data: self.data.clone(),
            bound: ExtPtr(bound),
            callbacks: self.callbacks.clone(),
        });
        result?;
        if let Some(error) = binding.error {
            return Err(error);
        }
        Ok(TableUdfBinding {
            names: binding.names,
            types: binding.types,
            cardinality: binding.cardinality,
            scan: Arc::new(ExtTableScan(bound)),
        })
    }
}

impl TableUdfScan for ExtTableScan {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        let ids: Vec<u64> = column_ids.iter().map(|&id| id as u64).collect();
        let bound = &self.0;
        let mut run = std::ptr::null_mut();
        let result = call("init", |error| {
            // SAFETY: the extension's init, with its data and bound state, and ids that live for the call.
            unsafe {
                (bound.callbacks.init)(
                    bound.data.data.0,
                    bound.bound.0,
                    ids.as_ptr(),
                    ids.len() as u64,
                    &mut run,
                    error,
                )
            }
        });
        let run = ExtTableRun {
            bound: bound.clone(),
            run: ExtPtr(run),
        };
        result?;
        Ok(Box::new(run))
    }
}

impl TableUdfRun for ExtTableRun {
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        let capacity = output.capacity();
        let mut handles = output
            .columns_mut()
            .iter_mut()
            .map(|column| HostVector::borrowed(column, capacity, true))
            .collect::<Result<Vec<_>>>()?;
        let raw: Vec<*mut PtVector> = handles.iter_mut().map(|h| h.as_raw()).collect();
        let mut chunk = PtChunk {
            count: 0,
            capacity: capacity as u64,
            column_count: raw.len() as u64,
            columns: raw.as_ptr(),
        };
        let bound = &self.bound;
        call("scan", |error| {
            // SAFETY: the extension's next, with its data and states, and an output that lives for the call.
            unsafe { (bound.callbacks.next)(bound.data.data.0, bound.bound.0, self.run.0, &mut chunk, error) }
        })?;
        drop(handles);
        let count = chunk.count as usize;
        if count > capacity {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("the extension's scan gave {count} rows in a chunk of {capacity}"),
            ));
        }
        output.set_len(count);
        Ok(())
    }
}

pub(crate) unsafe extern "C" fn table_binding_add_column(binding: *mut PtTableBinding, name: PtStr, ty: *const PtType) {
    crate::guarded((), || {
        // SAFETY: the `Binding` the host passed to the bind that calls this.
        let Some(binding) = (unsafe { binding.cast::<Binding>().as_mut() }) else {
            return;
        };
        // SAFETY: a type that lives for the call.
        match unsafe { crate::vector::logical_type_of(ty) } {
            Ok(ty) => {
                // SAFETY: a name that lives for the call.
                binding.names.push(unsafe { crate::text(name) });
                binding.types.push(ty);
            }
            Err(error) => {
                binding.error.get_or_insert(error);
            }
        }
    })
}

pub(crate) unsafe extern "C" fn table_binding_set_cardinality(binding: *mut PtTableBinding, rows: u64, exact: bool) {
    crate::guarded((), || {
        // SAFETY: the `Binding` the host passed to the bind that calls this.
        if let Some(binding) = unsafe { binding.cast::<Binding>().as_mut() } {
            binding.cardinality = Some((rows, exact));
        }
    })
}

// ----------------------------------------------------------------------------------------------------------------
// Aggregate functions
// ----------------------------------------------------------------------------------------------------------------

pub(crate) struct ExtAggregate {
    pub data: Arc<ExtData>,
    pub state_new: AggregateStateNewFn,
    pub state_destroy: DestroyStateFn,
    pub update: AggregateUpdateFn,
    pub combine: AggregateCombineFn,
    pub finalize: AggregateFinalizeFn,
}

/// A state of an extension's aggregate, freed by its destroy.
struct ExtState {
    data: Arc<ExtData>,
    state: ExtPtr,
    destroy: DestroyStateFn,
}

impl Drop for ExtState {
    fn drop(&mut self) {
        // SAFETY: a state the extension made, given back once.
        unsafe { (self.destroy)(self.data.data.0, self.state.0) };
    }
}

fn state_pointers(states: &mut [&mut UdfState]) -> Result<Vec<*mut c_void>> {
    states
        .iter_mut()
        .map(|state| {
            state
                .downcast_mut::<ExtState>()
                .map(|s| s.state.0)
                .ok_or_else(|| Error::new(ErrorKind::Internal, "a state of another aggregate"))
        })
        .collect()
}

impl AggregateUdf for ExtAggregate {
    fn new_state(&self) -> Result<UdfState> {
        let mut state = std::ptr::null_mut();
        call("aggregate", |error| {
            // SAFETY: the extension's state_new, with its data.
            unsafe { (self.state_new)(self.data.data.0, &mut state, error) }
        })?;
        Ok(Box::new(ExtState {
            data: self.data.clone(),
            state: ExtPtr(state),
            destroy: self.state_destroy,
        }))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let pointers = state_pointers(states)?;
        let input = InputChunk::new(input)?;
        let chunk = input.raw();
        let rows: Vec<u64> = rows.iter().map(|&r| r as u64).collect();
        call("aggregate", |error| {
            // SAFETY: the extension's update, with distinct states and a row index for each row of the chunk.
            unsafe {
                (self.update)(
                    self.data.data.0,
                    &chunk,
                    pointers.as_ptr(),
                    pointers.len() as u64,
                    rows.as_ptr(),
                    error,
                )
            }
        })
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        let sources = state_pointers(sources)?;
        let targets = state_pointers(targets)?;
        call("aggregate", |error| {
            // SAFETY: the extension's combine, with as many sources as targets.
            unsafe {
                (self.combine)(
                    self.data.data.0,
                    sources.as_ptr(),
                    targets.as_ptr(),
                    sources.len().min(targets.len()) as u64,
                    error,
                )
            }
        })
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        let pointers = state_pointers(states)?;
        let mut output = HostVector::borrowed(result, pointers.len(), true)?;
        let output_raw = output.as_raw();
        call("aggregate", |error| {
            // SAFETY: the extension's finalize, with its states and a result with room for each.
            unsafe {
                (self.finalize)(
                    self.data.data.0,
                    pointers.as_ptr(),
                    pointers.len() as u64,
                    output_raw,
                    error,
                )
            }
        })
    }
}

// ----------------------------------------------------------------------------------------------------------------
// Copy functions
// ----------------------------------------------------------------------------------------------------------------

pub(crate) struct ExtCopyTo {
    pub data: Arc<ExtData>,
    pub bind: CopyToBindFn,
    pub init: CopyToInitFn,
    pub sink: CopyToSinkFn,
    pub finalize: CopyToFinalizeFn,
    pub destroy_sink: Option<DestroyStateFn>,
    pub destroy_bound: Option<DestroyStateFn>,
}

struct ExtCopyBound {
    copy: Arc<ExtCopyTo>,
    bound: ExtPtr,
}

impl Drop for ExtCopyBound {
    fn drop(&mut self) {
        if let Some(destroy) = self.copy.destroy_bound
            && !self.bound.0.is_null()
        {
            // SAFETY: what the extension's bind made, given back once.
            unsafe { destroy(self.copy.data.data.0, self.bound.0) };
        }
    }
}

struct ExtCopySink {
    bound: Arc<ExtCopyBound>,
    sink: ExtPtr,
}

impl Drop for ExtCopySink {
    fn drop(&mut self) {
        if let Some(destroy) = self.bound.copy.destroy_sink
            && !self.sink.0.is_null()
        {
            // SAFETY: what the extension's init made, given back once.
            unsafe { destroy(self.bound.copy.data.data.0, self.sink.0) };
        }
    }
}

/// [`CopyToUdf`] of an `Arc<ExtCopyTo>`, which the bound COPY keeps.
pub(crate) struct ExtCopy(pub Arc<ExtCopyTo>);

impl CopyToUdf for ExtCopy {
    fn bind(&self, input: CopyToBindInput) -> Result<Arc<dyn CopyToBound>> {
        let names = OwnedStrs::new(&input.names);
        let types = OwnedTypes::new(&input.types)?;
        let option_names = OwnedStrs::new(input.options.iter().map(|(n, _)| n));
        let counts: Vec<u64> = input.options.iter().map(|(_, v)| v.len() as u64).collect();
        let values = InputValues::new(input.options.iter().flat_map(|(_, v)| v))?;
        let raw = PtCopyToBindInput {
            size: size_of::<PtCopyToBindInput>() as u64,
            column_count: types.len() as u64,
            names: names.as_ptr(),
            types: types.as_ptr(),
            option_count: counts.len() as u64,
            option_names: option_names.as_ptr(),
            option_value_counts: if counts.is_empty() {
                std::ptr::null()
            } else {
                counts.as_ptr()
            },
            option_values: values.as_ptr(),
        };
        let copy = &self.0;
        let mut bound = std::ptr::null_mut();
        let result = call("bind", |error| {
            // SAFETY: the extension's bind, with its data and an input that lives for the call.
            unsafe { (copy.bind)(copy.data.data.0, &raw, &mut bound, error) }
        });
        let bound = Arc::new(ExtCopyBound {
            copy: copy.clone(),
            bound: ExtPtr(bound),
        });
        result?;
        Ok(Arc::new(ExtCopyBoundHandle(bound)))
    }
}

/// [`CopyToBound`] over the `Arc` each sink keeps.
struct ExtCopyBoundHandle(Arc<ExtCopyBound>);

impl CopyToBound for ExtCopyBoundHandle {
    fn initialize(&self, path: &str) -> Result<Box<dyn CopyToSink>> {
        let bound = &self.0;
        let copy = &bound.copy;
        let mut sink = std::ptr::null_mut();
        let result = call("copy", |error| {
            // SAFETY: the extension's init, with its data and bound state, and a path that lives for the call.
            unsafe { (copy.init)(copy.data.data.0, bound.bound.0, PtStr::new(path), &mut sink, error) }
        });
        let sink = ExtCopySink {
            bound: bound.clone(),
            sink: ExtPtr(sink),
        };
        result?;
        Ok(Box::new(sink))
    }
}

impl CopyToSink for ExtCopySink {
    fn sink(&mut self, chunk: &DataChunk) -> Result<()> {
        let input = InputChunk::new(chunk)?;
        let raw = input.raw();
        let bound = &self.bound;
        let copy = &bound.copy;
        call("copy", |error| {
            // SAFETY: the extension's sink, with its data and states, and a chunk that lives for the call.
            unsafe { (copy.sink)(copy.data.data.0, bound.bound.0, self.sink.0, &raw, error) }
        })
    }

    fn finalize(&mut self) -> Result<()> {
        let bound = &self.bound;
        let copy = &bound.copy;
        call("copy", |error| {
            // SAFETY: the extension's finalize, with its data and states.
            unsafe { (copy.finalize)(copy.data.data.0, bound.bound.0, self.sink.0, error) }
        })
    }
}
