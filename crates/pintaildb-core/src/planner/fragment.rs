//! The native format of a plan fragment (`docs/DISTRIBUTED.md` §3): an optimized logical plan as bytes that a worker
//! reads back into the same plan. Workers run the same build as the coordinator, so the plan is written whole through
//! its serde derives, and only what points at the state of a process is written by name and found again when read:
//!
//! - a table, by catalog, schema and name, through the reader's [`TableLookup`];
//! - a scalar function, by its overload in the registry of built-in functions ([`scalar`]), which gives the same
//!   callback back;
//! - the rows that two operators share, such as a materialized CTE and its references or a delim join and its gets,
//!   by an id in the fragment ([`shared_rows`]), so that they are shared again.
//!
//! What has no such form yet is not written: writing it fails with an error that names it. Those are the variants
//! marked `#[serde(skip)]` (file scans, writes, DDL, subqueries, sequences, parameters, runtime join filters,
//! exchanges) and the values [`none`] and [`scalar`] refuse (user-defined functions and aggregates, a function bound
//! to client state such as the search path, a LIMIT that failed to evaluate).
//!
//! [`json_serialize_plan`'s format](crate::storage::serialization::plan) is a different one: the C++ baseline's,
//! which leaves out much of what a PintailDB plan holds and is not read back.

use crate::catalog::TableCatalogEntry;
use crate::function::{BuiltinFunctions, ScalarFunction};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use crate::planner::logical::LogicalOperator;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::{Error, ErrorKind, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// What a fragment starts with, and the version of its layout: a reader refuses any other.
const MAGIC: &[u8; 4] = b"PTLF";
pub(crate) const VERSION: u32 = 3;

/// The start of the message of an error for what a fragment cannot hold.
pub const UNSUPPORTED: &str = "fragment serialization does not support";

/// Finds a table by catalog, schema and name, for the reader of a fragment.
pub type TableLookup = Arc<dyn Fn(&str, &str, &str) -> Result<Arc<TableCatalogEntry>> + Send + Sync>;

/// The state of the fragment being written on this thread.
#[derive(Default)]
struct Writing {
    /// the id of each shared collection written so far, by its address
    shared: HashMap<usize, u32>,
    /// of each shared collection, by its address: how often it was written, and how many hold it
    held: HashMap<usize, (usize, usize)>,
    /// the functions, by address, that binding their name again with their children gives back ([`rebind`])
    rebindable: std::collections::HashSet<usize>,
}

/// The state of the fragment being read on this thread.
struct Reading {
    tables: TableLookup,
    shared: HashMap<u32, Arc<Mutex<ColumnDataCollection>>>,
}

thread_local! {
    static WRITING: RefCell<Option<Writing>> = const { RefCell::new(None) };
    static READING: RefCell<Option<Reading>> = const { RefCell::new(None) };
}

/// Sets a thread's state for one call and takes it away again, also when the call fails.
struct Scope<T: 'static>(&'static std::thread::LocalKey<RefCell<Option<T>>>);

impl<T> Scope<T> {
    fn enter(key: &'static std::thread::LocalKey<RefCell<Option<T>>>, state: T) -> Self {
        key.with(|cell| *cell.borrow_mut() = Some(state));
        Self(key)
    }
}

impl<T> Drop for Scope<T> {
    fn drop(&mut self) {
        self.0.with(|cell| *cell.borrow_mut() = None);
    }
}

thread_local! {
    /// why the fragment being written or read on this thread failed: the format's errors keep no message
    static REASON: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// An error of writing, for `message`, which [`write_fragment`] reports.
pub(crate) fn failed<E: serde::ser::Error>(message: impl std::fmt::Display) -> E {
    let message = message.to_string();
    REASON.with(|r| *r.borrow_mut() = Some(message.clone()));
    E::custom(message)
}

/// An error of reading, for `message`, which [`read_fragment`] reports.
pub(crate) fn failed_read<E: serde::de::Error>(message: impl std::fmt::Display) -> E {
    let message = message.to_string();
    REASON.with(|r| *r.borrow_mut() = Some(message.clone()));
    E::custom(message)
}

fn take_reason() -> Option<String> {
    REASON.with(|r| r.borrow_mut().take())
}

/// The name of the variant `value` is, from its `Debug` form.
fn variant_name(value: &impl std::fmt::Debug) -> String {
    let text = format!("{value:?}");
    text.split([' ', '{', '(']).next().unwrap_or_default().to_string()
}

/// Why `plan` cannot be written, where serde refused a variant (`#[serde(skip_serializing)]`): the innermost
/// operator, or expression of it, that does not write.
fn why_not_written(plan: &LogicalOperator) -> String {
    use crate::planner::expression::BoundExpr;
    use crate::planner::logical::LogicalOperatorKind as K;
    let writes = |value: &dyn erased::Write| {
        let _scope = Scope::enter(&WRITING, Writing::default());
        let ok = value.write();
        take_reason().map_or(ok, |_| false)
    };
    fn innermost<'a>(expr: &'a BoundExpr, writes: &dyn Fn(&dyn erased::Write) -> bool) -> &'a BoundExpr {
        match expr.children().into_iter().find(|child| !writes(*child)) {
            Some(child) => innermost(child, writes),
            None => expr,
        }
    }
    let mut stack = vec![plan];
    while let Some(op) = stack.pop() {
        if let K::RecursiveCte {
            recursive, unresolved, ..
        } = &op.kind
        {
            stack.push(recursive);
            stack.push(unresolved);
        }
        if let K::LateralJoin { right, .. } = &op.kind {
            stack.push(right);
        }
        stack.extend(&op.children);
        if writes(&op.kind) {
            continue;
        }
        let _scope = Scope::enter(&WRITING, Writing::default());
        if let Some(reason) = (!erased::Write::write(&op.kind)).then(take_reason).flatten() {
            return reason;
        }
        if let Some(expr) = op.expressions().into_iter().find(|expr| !writes(*expr)) {
            let expr = innermost(expr, &writes);
            return format!("{UNSUPPORTED} the expression {}", variant_name(&expr.kind));
        }
        return format!("{UNSUPPORTED} the operator {}", variant_name(&op.kind));
    }
    format!("{UNSUPPORTED} a part of this plan")
}

/// Writing a value of any type, to find which part of a plan does not write.
mod erased {
    pub trait Write {
        /// whether it writes
        fn write(&self) -> bool;
    }

    impl<T: serde::Serialize> Write for T {
        fn write(&self) -> bool {
            postcard::to_allocvec(self).is_ok()
        }
    }
}

/// The fragment of `plan`. An error whose message starts with [`UNSUPPORTED`] is a plan the format cannot hold yet;
/// [`is_unsupported`] tells.
pub fn write_fragment(plan: &LogicalOperator) -> Result<Vec<u8>> {
    write_with(MAGIC, plan, plan)
}

/// `value` after `magic` and the version of the layout, where `plan` is the plan it holds, which an error names the
/// part of that has no form.
pub(crate) fn write_with<T: Serialize>(magic: &[u8; 4], value: &T, plan: &LogicalOperator) -> Result<Vec<u8>> {
    write_with_shared(magic, value, plan).map(|(bytes, _)| bytes)
}

/// Of a collection of rows that operators share ([`shared_rows`]), written by [`write_with_shared`]: its address, how
/// often it was written, and how many hold it.
pub(crate) type SharedRows = (usize, usize, usize);

/// [`write_with`], and the collections of rows it wrote that operators share.
pub(crate) fn write_with_shared<T: Serialize>(
    magic: &[u8; 4],
    value: &T,
    plan: &LogicalOperator,
) -> Result<(Vec<u8>, Vec<SharedRows>)> {
    take_reason();
    let (body, shared) = {
        let _scope = Scope::enter(&WRITING, Writing::default());
        let body = postcard::to_allocvec(value);
        let shared = WRITING.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|writing| {
                    let held = writing.held.iter();
                    held.map(|(&address, &(written, holders))| (address, written, holders))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        (body, shared)
    };
    let body = match body {
        Ok(body) => body,
        Err(error) => {
            let reason = match take_reason() {
                Some(reason) => reason,
                None if matches!(error, postcard::Error::SerdeSerCustom) => why_not_written(plan),
                None => format!("could not write the fragment: {error}"),
            };
            return Err(Error::new(ErrorKind::InvalidInput, reason));
        }
    };
    let mut bytes = magic.to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(&body);
    Ok((bytes, shared))
}

/// Whether `error`, from [`write_fragment`], is a plan the format cannot hold yet.
pub fn is_unsupported(error: &Error) -> bool {
    error.message.starts_with(UNSUPPORTED)
}

/// The plan of a fragment that [`write_fragment`] wrote, with its tables from `tables`.
pub fn read_fragment(bytes: &[u8], tables: TableLookup) -> Result<LogicalOperator> {
    read_with(MAGIC, "plan fragment", bytes, tables)
}

/// What [`write_with`] wrote after `magic`: `what` names it in errors.
pub(crate) fn read_with<T: serde::de::DeserializeOwned>(
    magic: &[u8; 4],
    what: &str,
    bytes: &[u8],
    tables: TableLookup,
) -> Result<T> {
    let invalid = |message: String| Error::new(ErrorKind::Serialization, message);
    let body = bytes
        .strip_prefix(magic.as_slice())
        .ok_or_else(|| invalid(format!("not a {what}")))?;
    let (version, body) = body
        .split_first_chunk::<4>()
        .ok_or_else(|| invalid(format!("a {what} without a version")))?;
    let version = u32::from_le_bytes(*version);
    if version != VERSION {
        return Err(invalid(format!(
            "a {what} of version {version}, where this build reads {VERSION}"
        )));
    }
    take_reason();
    let read = {
        let _scope = Scope::enter(
            &READING,
            Reading {
                tables,
                shared: HashMap::new(),
            },
        );
        postcard::take_from_bytes::<T>(body)
    };
    let (value, rest) = read.map_err(|error| {
        let reason = take_reason().unwrap_or_else(|| error.to_string());
        invalid(format!("could not read the {what}: {reason}"))
    })?;
    if !rest.is_empty() {
        return Err(invalid(format!("a {what} with {} bytes after its plan", rest.len())));
    }
    Ok(value)
}

/// A table, written by catalog, schema and name and found by the reader's [`TableLookup`].
pub mod table {
    use super::*;

    pub fn serialize<S: Serializer>(table: &Arc<TableCatalogEntry>, s: S) -> std::result::Result<S::Ok, S::Error> {
        (table.catalog.as_str(), table.schema.as_str(), table.name.as_str()).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Arc<TableCatalogEntry>, D::Error> {
        let (catalog, schema, name) = <(String, String, String)>::deserialize(d)?;
        let lookup = READING
            .with(|cell| cell.borrow().as_ref().map(|reading| reading.tables.clone()))
            .ok_or_else(|| failed_read::<D::Error>("a table outside of a fragment"))?;
        lookup(&catalog, &schema, &name).map_err(|e| failed_read::<D::Error>(e.message))
    }
}

/// Rows that operators of the fragment share, such as the buffer of a materialized CTE or of a delim join: the first
/// time with what they hold, after that by their id.
pub mod shared_rows {
    use super::*;

    pub fn serialize<S: Serializer>(
        rows: &Arc<Mutex<ColumnDataCollection>>,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let address = Arc::as_ptr(rows) as usize;
        let (id, first) = WRITING
            .with(|cell| {
                let mut writing = cell.borrow_mut();
                let writing = writing.as_mut()?;
                writing.held.entry(address).or_insert((0, Arc::strong_count(rows))).0 += 1;
                let next = writing.shared.len() as u32;
                let id = *writing.shared.entry(address).or_insert(next);
                Some((id, id == next))
            })
            .ok_or_else(|| failed::<S::Error>("shared rows outside of a fragment"))?;
        let contents = first.then(|| rows.lock().clone());
        (id, contents).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Arc<Mutex<ColumnDataCollection>>, D::Error> {
        let (id, contents) = <(u32, Option<ColumnDataCollection>)>::deserialize(d)?;
        READING
            .with(|cell| {
                let mut reading = cell.borrow_mut();
                let reading = reading.as_mut()?;
                Some(match contents {
                    Some(contents) => {
                        let rows = Arc::new(Mutex::new(contents));
                        reading.shared.insert(id, rows.clone());
                        Ok(rows)
                    }
                    None => reading
                        .shared
                        .get(&id)
                        .cloned()
                        .ok_or_else(|| failed_read::<D::Error>(format!("shared rows {id} before their contents"))),
                })
            })
            .ok_or_else(|| failed_read::<D::Error>("shared rows outside of a fragment"))?
    }
}

/// What a variant that is never written reads (`#[serde(skip_serializing)]`, which, unlike `skip`, keeps the
/// indices of the other variants the same for writing and reading): an error, as nothing writes it.
/// The place of a placeholder exchange ([`crate::planner::logical::ExchangeSource`]) that is not bound to a transport
/// yet: that of one read from a fragment, until its worker binds it.
pub fn unbound_location() -> Arc<dyn std::any::Any + Send + Sync> {
    Arc::new(Unbound)
}

/// See [`unbound_location`].
struct Unbound;

/// A placeholder exchange: which exchange and partition it reads, and the columns of its rows. Where it is, which only
/// one process knows, is not written. An exchange that is no placeholder is not written: only the cut of a plan into
/// fragments ([`crate::planner::envelope`]) makes the placeholders a fragment reads.
pub mod placeholder {
    use super::*;
    use crate::planner::expression::ColumnBinding;
    use crate::planner::logical::ExchangeSource;

    #[derive(Serialize, Deserialize)]
    struct Form {
        exchange: u32,
        partition: usize,
        types: Vec<LogicalType>,
        bindings: Vec<ColumnBinding>,
    }

    pub fn serialize<S: Serializer>(source: &Option<ExchangeSource>, s: S) -> std::result::Result<S::Ok, S::Error> {
        let Some(source) = source else {
            return Err(failed(format!(
                "{UNSUPPORTED} an exchange that is not cut into fragments"
            )));
        };
        Form {
            exchange: source.exchange,
            partition: source.partition,
            types: source.types.clone(),
            bindings: source.bindings.clone(),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<ExchangeSource>, D::Error> {
        let form = Form::deserialize(d)?;
        Ok(Some(ExchangeSource {
            exchange: form.exchange,
            partition: form.partition,
            types: form.types,
            bindings: form.bindings,
            location: unbound_location(),
        }))
    }
}

pub fn never<'de, T, D: Deserializer<'de>>(_: D) -> std::result::Result<T, D::Error> {
    Err(failed_read::<D::Error>("a variant that fragments never hold"))
}

/// A value the format cannot hold unless it is absent: written as nothing, and an error when present.
pub mod none {
    use super::*;

    pub fn serialize<T, S: Serializer>(value: &Option<T>, s: S) -> std::result::Result<S::Ok, S::Error> {
        match value {
            None => s.serialize_none(),
            Some(_) => Err(failed::<S::Error>(format!(
                "{UNSUPPORTED} {}",
                std::any::type_name::<T>().rsplit("::").next().unwrap_or("this value")
            ))),
        }
    }

    pub fn deserialize<'de, T, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<T>, D::Error> {
        <Option<()>>::deserialize(d)?;
        Ok(None)
    }
}

/// A scalar function, as its overload in the registry of built-in functions: what [`ScalarFunction`] holds besides its
/// callbacks, which the overload gives back.
#[derive(Serialize, Deserialize)]
struct ScalarRef {
    name: String,
    /// where the reader finds it
    source: Source,
    arguments: Vec<LogicalType>,
    return_type: LogicalType,
    null_on_zero: bool,
    error_on_zero: bool,
    cannot_error: bool,
    volatile: bool,
    /// it runs without its overflow check ([`ScalarFunction::with_unchecked`]), or is `length` of strings that are all
    /// ASCII ([`length_of_ascii`](crate::function::generic::length_of_ascii))
    unchecked: bool,
}

/// Where a fragment's scalar function comes from when it is read.
#[derive(Serialize, Deserialize, Clone, Copy)]
enum Source {
    /// the overload at this position in its set, before its types were resolved
    Overload(u32),
    /// a [`FunctionResolver`]
    Resolver,
    /// DECIMAL arithmetic of the types it was resolved to, checked for overflow or not
    Decimal { checked: bool },
    /// its binder, run again with its children as they were read ([`rebind`])
    Rebind,
}

/// The callback of a function read as [`Source::Rebind`] until it is bound again: an error, as nothing runs it.
fn not_rebound(_: &pintaildb_common::vector::DataChunk, _: &mut pintaildb_common::vector::Vector) -> Result<()> {
    Err(Error::new(
        ErrorKind::Internal,
        "a function of a plan fragment that was not bound again",
    ))
}

/// The function `name` bound again with `children` by the binder that makes it: the functions whose binder builds
/// their callback from their arguments (`struct_extract` of a key, `date_part` of a part, ...), which the registry
/// does not hold. Nothing is folded, so a call stays a call.
fn rebind(name: &str, is_operator: bool, children: Vec<BoundExpr>, return_type: &LogicalType) -> Option<BoundExpr> {
    use crate::function::{dates, extras, generic, nested};
    // what names a binder takes: the fields of what `struct_pack` and `row` make
    let fields = return_type.struct_children();
    let names: Vec<String> = if matches!(name, "struct_pack" | "row") && fields.len() == children.len() {
        fields.iter().map(|(name, _)| name.clone()).collect()
    } else {
        vec![String::new(); children.len()]
    };
    // a bound `struct_extract` holds the field's position, which the binder takes only from a key
    if name == "struct_extract"
        && let [child, index] = children.as_slice()
        && matches!(child.return_type.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple)
        && let BoundExprKind::Constant(index) = &index.kind
        && let Some(index) = index.as_i128().and_then(|i| usize::try_from(i).ok())
    {
        return nested::struct_extract_at_index(child.clone(), index);
    }
    let bound = if dates::is_date_function(name) {
        dates::bind_date_function(name, children)
    } else if generic::is_generic_function(name) {
        generic::bind_generic_function(name, children)
    } else if extras::is_extra_function(name) {
        extras::bind_function(name, &names, children)
    } else if nested::is_nested_function(name) {
        nested::bind_nested_function(name, names, children)
    } else {
        let set = BuiltinFunctions::get().scalar(name)?;
        crate::function::binder::bind_scalar_function(set, children, is_operator, &|_| None)
    };
    bound.ok()
}

/// The function of `bound`, if binding gave a call of a function like `function`: its name, types and callback, and
/// bind data where it had some.
fn rebound_function(bound: &BoundExpr, function: &ScalarFunction) -> Option<Arc<ScalarFunction>> {
    let BoundExprKind::Function { function: found, .. } = &bound.kind else {
        return None;
    };
    let own_bound = function.bound.is_some() && function.unchecked.is_none();
    // the arguments may differ: a binder can add children after it made the function (the options of `list_sort`),
    // so the reader keeps those it wrote
    let same_callback = std::ptr::fn_addr_eq(found.function, function.function)
        // which the reader makes again of the `length` it binds
        || (crate::function::generic::is_length_of_ascii(function)
            && crate::function::generic::length_of_ascii(found).is_some());
    (same_callback
        && found.name == function.name
        && found.return_type == function.return_type
        && found.bound.is_some() == own_bound
        && found.unchecked.is_none())
    .then(|| found.clone())
}

/// What a bound expression is, for a message: its function's name, or its kind.
fn bound_name(bound: &BoundExpr) -> String {
    match &bound.kind {
        BoundExprKind::Function { function, .. } => format!("the function {}", function.name),
        other => format!("the expression {}", variant_name(other)),
    }
}

/// What a [`BoundExpr`] writes: its fields as they are.
#[derive(Serialize)]
struct BoundExprWrite<'a> {
    kind: &'a BoundExprKind,
    return_type: &'a LogicalType,
    alias: &'a str,
}

/// What a [`BoundExpr`] reads, before its function is bound again.
#[derive(Deserialize)]
struct BoundExprRead {
    kind: BoundExprKind,
    return_type: LogicalType,
    alias: String,
}

impl Serialize for BoundExpr {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        // a function the registry doesn't hold is written to be bound again, if that gives it back
        if let BoundExprKind::Function {
            function,
            children,
            is_operator,
        } = &self.kind
            && (source_of(function).is_none() || function.bound.is_some() && function.unchecked.is_none())
            && rebind(&function.name, *is_operator, children.clone(), &function.return_type)
                .is_some_and(|bound| rebound_function(&bound, function).is_some())
        {
            WRITING.with(|cell| {
                if let Some(writing) = cell.borrow_mut().as_mut() {
                    writing.rebindable.insert(Arc::as_ptr(function) as usize);
                }
            });
        }
        BoundExprWrite {
            kind: &self.kind,
            return_type: &self.return_type,
            alias: &self.alias,
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for BoundExpr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let BoundExprRead {
            mut kind,
            return_type,
            alias,
        } = BoundExprRead::deserialize(d)?;
        if let BoundExprKind::Function {
            function,
            children,
            is_operator,
        } = &mut kind
            && std::ptr::fn_addr_eq(function.function, not_rebound as crate::function::ScalarCallback)
        {
            let placeholder = function.clone();
            let bound = rebind(
                &placeholder.name,
                *is_operator,
                children.clone(),
                &placeholder.return_type,
            );
            let found = bound
                .as_ref()
                .and_then(|bound| {
                    let BoundExprKind::Function { function: found, .. } = &bound.kind else {
                        return None;
                    };
                    (found.name == placeholder.name && found.return_type == placeholder.return_type)
                        .then(|| found.clone())
                })
                .ok_or_else(|| {
                    let gave = match &bound {
                        Some(bound) => format!("{} of type {}", bound_name(bound), bound.return_type),
                        None => "an error".to_string(),
                    };
                    failed_read::<D::Error>(format!(
                        "binding the function {} ({}) again gives {gave}",
                        placeholder.name,
                        placeholder
                            .arguments
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                    ))
                })?;
            let mut found = (*found).clone();
            if placeholder.unchecked.is_some() {
                found = crate::function::generic::length_of_ascii(&found).ok_or_else(|| {
                    failed_read::<D::Error>(format!("no {} of ASCII strings for its types", placeholder.name))
                })?;
            }
            found.arguments = placeholder.arguments.clone();
            found.null_on_zero = placeholder.null_on_zero;
            found.error_on_zero = placeholder.error_on_zero;
            found.cannot_error = placeholder.cannot_error;
            found.volatile = placeholder.volatile;
            *function = Arc::new(found);
        }
        Ok(BoundExpr {
            kind,
            return_type,
            alias,
        })
    }
}

/// Gives the callback of a function that is not in the registry of built-in functions, such as those an optimizer
/// pass makes, by its name and types ([`register_functions`]).
pub type FunctionResolver = fn(&str, &[LogicalType], &LogicalType) -> Option<crate::function::ScalarCallback>;

static RESOLVERS: parking_lot::RwLock<Vec<FunctionResolver>> = parking_lot::RwLock::new(Vec::new());

/// Lets fragments name the functions `resolver` gives: a layer above the planner registers its own, as the planner
/// cannot see them. Registering one twice registers it once.
pub fn register_functions(resolver: FunctionResolver) {
    let mut resolvers = RESOLVERS.write();
    if !resolvers.iter().any(|r| std::ptr::fn_addr_eq(*r, resolver)) {
        resolvers.push(resolver);
    }
}

/// The function `name` of a [`FunctionResolver`], with these types.
fn resolved(name: &str, arguments: &[LogicalType], return_type: &LogicalType) -> Option<ScalarFunction> {
    let callback = RESOLVERS
        .read()
        .iter()
        .find_map(|resolver| resolver(name, arguments, return_type))?;
    Some(ScalarFunction::new(
        name,
        arguments.to_vec(),
        return_type.clone(),
        callback,
    ))
}

/// The overload `index` of the set `name`, with its types resolved for `arguments` as the binder resolves them.
fn overload(name: &str, index: usize, arguments: &[LogicalType]) -> Option<ScalarFunction> {
    let base = BuiltinFunctions::get().scalar(name)?.functions.get(index)?;
    // a resolver expects the types its overload takes: only those of the same kinds, whatever their parameters
    let fits = base.arguments.len() == arguments.len()
        && base
            .arguments
            .iter()
            .zip(arguments)
            .all(|(parameter, argument)| parameter.id() == argument.id() || parameter.id() == LogicalTypeId::Any);
    if !fits {
        return None;
    }
    match base.resolve_types {
        Some(resolve) => resolve(base, arguments).ok(),
        None => Some((**base).clone()),
    }
}

use crate::function::operators::resolved_decimal_arithmetic as decimal;

/// Where the reader finds `function`, without binding it again: its overload in the registry, or a resolver.
fn source_of(function: &ScalarFunction) -> Option<Source> {
    let count = BuiltinFunctions::get()
        .scalar(&function.name)
        .map_or(0, |set| set.functions.len());
    if let Some(index) = (0..count).find(|&index| {
        overload(&function.name, index, &function.arguments).is_some_and(|found| same_function(&found, function))
    }) {
        return Some(Source::Overload(index as u32));
    }
    // the arithmetic of DECIMALs resolves to other types when its resolved ones are resolved again
    if let Some(checked) = [false, true].into_iter().find(|&checked| {
        decimal(&function.name, &function.arguments, &function.return_type, checked)
            .is_some_and(|found| same_function(&found, function))
    }) {
        return Some(Source::Decimal { checked });
    }
    resolved(&function.name, &function.arguments, &function.return_type)
        .is_some_and(|found| same_function(&found, function) && function.resolve_types.is_none())
        .then_some(Source::Resolver)
}

/// Whether `found` runs what `function` runs, with its types.
fn same_function(found: &ScalarFunction, function: &ScalarFunction) -> bool {
    std::ptr::fn_addr_eq(found.function, function.function)
        && found.name == function.name
        && found.arguments == function.arguments
        && found.return_type == function.return_type
}

pub mod scalar {
    use super::*;

    pub fn serialize<S: Serializer>(function: &Arc<ScalarFunction>, s: S) -> std::result::Result<S::Ok, S::Error> {
        let refuse = |why: &str| failed::<S::Error>(format!("{UNSUPPORTED} the function {} ({why})", function.name));
        let rebindable = WRITING.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|writing| writing.rebindable.contains(&(Arc::as_ptr(function) as usize)))
        });
        // the one callback in `bound` a fragment can name: the operation without its overflow check
        let unchecked = match function.unchecked {
            Some(callback) => {
                let named = crate::function::operators::unchecked_arithmetic(
                    &function.name,
                    &function.return_type,
                    &function.arguments,
                );
                if !named.is_some_and(|named| std::ptr::fn_addr_eq(named, callback)) {
                    return Err(refuse("unchecked by another callback"));
                }
                true
            }
            None if function.bound.is_some() && !rebindable => return Err(refuse("bound to the client")),
            None => false,
        };
        if function.random.is_some() {
            return Err(refuse("random"));
        }
        let source = match source_of(function) {
            // bind data comes only from binding again
            Some(_) if function.bound.is_some() && !unchecked => Source::Rebind,
            Some(source) => source,
            None if rebindable && !unchecked => Source::Rebind,
            None => return Err(refuse("not an overload of the registry")),
        };
        if matches!(source, Source::Rebind) && !rebindable {
            return Err(refuse("bound to the client"));
        }
        ScalarRef {
            name: function.name.clone(),
            source,
            arguments: function.arguments.clone(),
            return_type: function.return_type.clone(),
            null_on_zero: function.null_on_zero,
            error_on_zero: function.error_on_zero,
            cannot_error: function.cannot_error,
            volatile: function.volatile,
            unchecked: unchecked || crate::function::generic::is_length_of_ascii(function),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Arc<ScalarFunction>, D::Error> {
        let r = ScalarRef::deserialize(d)?;
        let found = match r.source {
            Source::Overload(index) => overload(&r.name, index as usize, &r.arguments),
            Source::Resolver => resolved(&r.name, &r.arguments, &r.return_type),
            Source::Decimal { checked } => decimal(&r.name, &r.arguments, &r.return_type, checked),
            // bound again with its children by the expression that holds it
            Source::Rebind => Some(ScalarFunction::new(
                r.name.as_str(),
                r.arguments.clone(),
                r.return_type.clone(),
                not_rebound,
            )),
        };
        let mut function =
            found.ok_or_else(|| failed_read::<D::Error>(format!("no function {} for its types", r.name)))?;
        if function.arguments != r.arguments || function.return_type != r.return_type {
            return Err(failed_read::<D::Error>(format!(
                "the function {} resolves to other types than it was written with",
                r.name
            )));
        }
        function.null_on_zero = r.null_on_zero;
        function.error_on_zero = r.error_on_zero;
        function.cannot_error = r.cannot_error;
        function.volatile = r.volatile;
        if r.unchecked && matches!(r.source, Source::Rebind) {
            // for the expression that holds it, which binds it again
            function.unchecked = Some(not_rebound);
        } else if r.unchecked {
            let callback = crate::function::operators::unchecked_arithmetic(
                &function.name,
                &function.return_type,
                &function.arguments,
            )
            .ok_or_else(|| failed_read::<D::Error>(format!("no unchecked {} for its types", function.name)))?;
            function = function.with_unchecked(callback);
            // `with_unchecked` makes it infallible, as it was when written
            function.cannot_error = r.cannot_error;
        }
        Ok(Arc::new(function))
    }
}

/// The environment variable that turns on [`round_trip`] for every query a client runs: any value but empty or `0`.
pub const VERIFY_VARIABLE: &str = "PINTAILDB_VERIFY_FRAGMENTS";

/// Where [`round_trip`] notes each plan it saw, one line each: `ok`, or `unsupported` and why (for the corpus's count
/// of what the format still lacks).
pub const VERIFY_LOG_VARIABLE: &str = "PINTAILDB_VERIFY_FRAGMENTS_LOG";

thread_local! {
    /// [`with_verification`] on this thread
    static VERIFYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// [`without_verification`] on this thread
    static SUSPENDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// what [`round_trip`] made of the plans of this thread: how many it read back, and how many it could not write
    static COUNTS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Whether [`VERIFY_VARIABLE`] is set, or this thread is in [`with_verification`].
pub fn verify_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !SUSPENDED.with(std::cell::Cell::get)
        && (VERIFYING.with(std::cell::Cell::get)
            || *ON.get_or_init(|| std::env::var(VERIFY_VARIABLE).is_ok_and(|v| !v.is_empty() && v != "0")))
}

/// `f` with verification off on this thread, as it is for the physical plans of fragments: a cut nested in one
/// (`planner::envelope`) is part of a plan that was verified, or not, as a whole.
pub fn without_verification<R>(f: impl FnOnce() -> R) -> R {
    let before = SUSPENDED.with(|v| v.replace(true));
    let result = f();
    SUSPENDED.with(|v| v.set(before));
    result
}

/// Runs `f` with [`round_trip`] on for the plans this thread runs, as [`VERIFY_VARIABLE`] turns it on for all.
pub fn with_verification<R>(f: impl FnOnce() -> R) -> R {
    let before = VERIFYING.with(|v| v.replace(true));
    let result = f();
    VERIFYING.with(|v| v.set(before));
    result
}

/// How many plans [`round_trip`] read back on this thread, and how many it could not write, since the last call.
pub fn take_counts() -> (u64, u64) {
    COUNTS.with(|c| c.replace((0, 0)))
}

/// What [`round_trip`] made of a plan.
pub enum RoundTrip<T = LogicalOperator> {
    /// the plan read back from its fragment, which writes the same bytes again
    Read(Box<T>),
    /// a plan the format cannot hold yet, and why
    Unsupported(String),
}

/// Writes `plan` as a fragment, reads it back with `tables`, and checks that what it read writes the same bytes: the
/// check of the format that [`VERIFY_VARIABLE`] runs on every plan, which then runs the plan it read.
pub fn round_trip(plan: &LogicalOperator, tables: TableLookup) -> Result<RoundTrip> {
    round_trip_with(
        plan,
        || write_fragment(plan),
        |bytes| read_fragment(bytes, tables.clone()),
        write_fragment,
    )
}

/// [`round_trip`] of what holds `plan`: `write` writes it, `read` reads it back (with the plan it holds), and
/// `write_again` writes what was read, which must give the same bytes. The caches of the scans of `plan` go to those
/// of the plan read back.
pub(crate) fn round_trip_with<T: HoldsPlan>(
    plan: &LogicalOperator,
    write: impl FnOnce() -> Result<Vec<u8>>,
    read: impl FnOnce(&[u8]) -> Result<T>,
    write_again: impl FnOnce(&T) -> Result<Vec<u8>>,
) -> Result<RoundTrip<T>> {
    let bytes = match write() {
        Ok(bytes) => bytes,
        Err(error) if is_unsupported(&error) => {
            not_written(&error.message);
            return Ok(RoundTrip::Unsupported(error.message));
        }
        Err(error) => return Err(error),
    };
    let mut value = read(&bytes)?;
    let again = write_again(&value)?;
    if again != bytes {
        return Err(Error::new(
            ErrorKind::Internal,
            format!(
                "the plan read back from its fragment writes other bytes ({} where it was written as {})",
                again.len(),
                bytes.len()
            ),
        ));
    }
    COUNTS.with(|c| c.set((c.get().0 + 1, c.get().1)));
    note("ok");
    carry_caches(plan, value.plan_mut());
    Ok(RoundTrip::Read(Box::new(value)))
}

/// What holds a plan: a plan, or the envelope of a fragment.
pub(crate) trait HoldsPlan {
    fn plan_mut(&mut self) -> &mut LogicalOperator;
}

impl HoldsPlan for LogicalOperator {
    fn plan_mut(&mut self) -> &mut LogicalOperator {
        self
    }
}

/// Gives the scans of `read`, the plan read back from the fragment of `plan`, the caches of those of `plan`: what a
/// scan found of its files at bind (a Parquet scan's footers and statistics, the bytes CSV sniffing read). A fragment
/// leaves them out, as a worker finds its own; the plan that runs in place of `plan` in the same process reads the
/// files no more than `plan` would.
fn carry_caches(plan: &LogicalOperator, read: &mut LogicalOperator) {
    use crate::planner::logical::LogicalOperatorKind as K;
    match (&plan.kind, &mut read.kind) {
        (K::ParquetScan { scan, .. }, K::ParquetScan { scan: read_scan, .. }) => {
            let read_scan = Arc::make_mut(read_scan);
            read_scan.footers = scan.footers.clone();
            read_scan.statistics = scan.statistics.clone();
        }
        (K::CsvScan { scan, .. }, K::CsvScan { scan: read_scan, .. }) => {
            let sniffed = scan.first_data.lock().expect("not poisoned").clone();
            *read_scan.first_data.lock().expect("not poisoned") = sniffed;
        }
        (
            K::RecursiveCte {
                recursive, unresolved, ..
            },
            K::RecursiveCte {
                recursive: read_recursive,
                unresolved: read_unresolved,
                ..
            },
        ) => {
            carry_caches(recursive, read_recursive);
            carry_caches(unresolved, read_unresolved);
        }
        (K::LateralJoin { right, .. }, K::LateralJoin { right: read_right, .. }) => carry_caches(right, read_right),
        _ => {}
    }
    for (child, read_child) in plan.children.iter().zip(&mut read.children) {
        carry_caches(child, read_child);
    }
}

/// Counts a plan [`round_trip`] did not write, for `why`.
pub fn not_written(why: &str) {
    COUNTS.with(|c| c.set((c.get().0, c.get().1 + 1)));
    note(&format!("unsupported\t{}", why.replace('\n', " ")));
}

/// Appends `line` to the file of [`VERIFY_LOG_VARIABLE`], if one is set.
fn note(line: &str) {
    use std::io::Write as _;
    let Ok(path) = std::env::var(VERIFY_LOG_VARIABLE) else {
        return;
    };
    // one write, so that the lines of processes that append at once stay whole
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// The tables `plan` scans.
pub fn tables(plan: &LogicalOperator) -> Vec<Arc<TableCatalogEntry>> {
    use crate::planner::logical::LogicalOperatorKind as K;
    let mut found = Vec::new();
    let mut stack = vec![plan];
    while let Some(op) = stack.pop() {
        match &op.kind {
            K::Get { table, .. } => found.push(table.clone()),
            K::RecursiveCte {
                recursive, unresolved, ..
            } => {
                stack.push(recursive);
                stack.push(unresolved);
            }
            K::LateralJoin { right, .. } => stack.push(right),
            _ => {}
        }
        stack.extend(&op.children);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fragment that a build with another layout wrote is refused with both versions, and not read.
    #[test]
    fn fragments_of_other_versions_are_refused() {
        for version in [VERSION - 1, VERSION + 1] {
            let mut bytes = MAGIC.to_vec();
            bytes.extend_from_slice(&version.to_le_bytes());
            bytes.extend_from_slice(&[0; 64]);
            let error = read_fragment(&bytes, Arc::new(|_, _, _| panic!("it asks for a table"))).unwrap_err();
            let expected = format!("a plan fragment of version {version}, where this build reads {VERSION}");
            assert_eq!(error.message, expected);
        }
    }
}
