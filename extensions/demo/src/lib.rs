//! A demo extension of PintailDB, built on `pintaildb-extension` with no `unsafe` of its own. It shows each kind of
//! thing an extension can add, and the extension system's tests load it:
//!
//! - scalar functions: `demo_hello(name)` (whose bind reads the setting `demo_greeting`), `demo_add(a, b)`, and
//!   `demo_panic(x)` and `demo_error(message)`, which fail on purpose;
//! - a table function with a named parameter and projection pushdown: `demo_range(n, step := 1)`;
//! - an aggregate: `demo_product(x)`;
//! - a copy format for every column type, nested ones too: `COPY t TO 'f.demo_bin' (FORMAT demo_bin)`, read back
//!   with `COPY t FROM ...`, `read_demo_bin('f.demo_bin')` or `FROM 'f.demo_bin'` (a replacement scan);
//! - a setting: `SET demo_greeting = 'Hi'`.

use std::io::Write as _;
use std::sync::Arc;

use pintaildb_extension::types::{type_from_bytes, type_to_bytes};
use pintaildb_extension::{
    Aggregate, AggregateFunction, Chunk, ChunkMut, Column, ColumnMut, Copy, CopyTo, CopyToBindInput, CopyToBound,
    CopyToSink, Error, ErrorKind, Extension, InputFile, Interval, ListEntry, LogicalType, OutputFile, PhysicalType,
    Replacement, Result, STANDARD_VECTOR_SIZE, Scalar, Setting, Table, TableBindInput, TableBinding, TableFunction,
    TableRun, TableScan, Value, current_setting,
};

pintaildb_extension::export_extension!(name: "demo", version: env!("CARGO_PKG_VERSION"), init: init);

/// Registers what the extension adds.
pub fn init(ext: &mut Extension) -> Result<()> {
    ext.setting(Setting {
        name: "demo_greeting".into(),
        description: "The greeting of demo_hello".into(),
        default_value: Value::varchar("Hello"),
        global_default: false,
    })?;
    ext.scalar(
        Scalar::new(
            "demo_hello",
            vec![LogicalType::VARCHAR],
            LogicalType::VARCHAR,
            hello("Hello".into()),
        )
        .bind(|_| {
            let greeting = match current_setting("demo_greeting")? {
                Some(value) if !value.is_null() => value.try_to_string()?,
                _ => "Hello".into(),
            };
            Ok(Arc::new(hello(greeting)))
        }),
    )?;
    ext.scalar(Scalar::new(
        "demo_add",
        vec![LogicalType::BIGINT, LogicalType::BIGINT],
        LogicalType::BIGINT,
        add,
    ))?;
    ext.scalar(Scalar::new(
        "demo_panic",
        vec![LogicalType::BIGINT],
        LogicalType::BIGINT,
        |_: &Chunk<'_>, _: &mut ColumnMut<'_>| -> Result<()> { panic!("demo_panic was called") },
    ))?;
    ext.scalar(Scalar::new(
        "demo_error",
        vec![LogicalType::VARCHAR],
        LogicalType::BIGINT,
        |args: &Chunk<'_>, _: &mut ColumnMut<'_>| -> Result<()> {
            let message = args.column(0).text_at(0).unwrap_or("NULL").to_string();
            Err(Error::new(ErrorKind::InvalidInput, message))
        },
    ))?;
    ext.table(
        Table::new("demo_range", vec![LogicalType::BIGINT], DemoRange)
            .named("step", LogicalType::BIGINT)
            .projection_pushdown(),
    )?;
    ext.aggregate(Aggregate::new(
        "demo_product",
        vec![LogicalType::DOUBLE],
        LogicalType::DOUBLE,
        Product,
    ))?;
    ext.table(Table::new("read_demo_bin", vec![LogicalType::VARCHAR], ReadDemoBin))?;
    ext.copy(Copy::new("demo_bin").to(DemoBinTo).from(Table::new(
        "read_demo_bin",
        vec![LogicalType::VARCHAR],
        ReadDemoBin,
    )))?;
    ext.replacement_scan(|name| {
        name.to_ascii_lowercase().ends_with(".demo_bin").then(|| {
            Ok(Replacement {
                function: "read_demo_bin".into(),
                parameters: vec![Value::varchar(name)],
            })
        })
    })
}

// ----------------------------------------------------------------------------------------------------------------
// Scalar functions
// ----------------------------------------------------------------------------------------------------------------

fn hello(greeting: String) -> impl Fn(&Chunk<'_>, &mut ColumnMut<'_>) -> Result<()> + Send + Sync + 'static {
    move |args: &Chunk<'_>, out: &mut ColumnMut<'_>| {
        let names = args.column(0);
        let mut text = String::new();
        let greetings: Vec<Option<Vec<u8>>> = (0..args.len())
            .map(|row| {
                names.text_at(row).map(|name| {
                    text.clear();
                    text.push_str(&greeting);
                    text.push_str(", ");
                    text.push_str(name);
                    text.push('!');
                    text.as_bytes().to_vec()
                })
            })
            .collect();
        out.set_strs(0, greetings.iter().map(Option::as_deref));
        Ok(())
    }
}

fn add(args: &Chunk<'_>, out: &mut ColumnMut<'_>) -> Result<()> {
    let (a, b) = (args.column(0), args.column(1));
    let (left, right) = (a.data::<i64>(), b.data::<i64>());
    let result = out.data_mut::<i64>();
    for (row, slot) in result.iter_mut().enumerate().take(args.len()) {
        if a.is_valid(row) && b.is_valid(row) {
            *slot = left[a.index(row)]
                .checked_add(right[b.index(row)])
                .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Overflow in demo_add"))?;
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------------------------------------------
// demo_range(n, step := 1): i, i * i and 'row i' for i in 0, step, ... below n
// ----------------------------------------------------------------------------------------------------------------

struct DemoRange;

struct DemoRangeScan {
    end: i64,
    step: i64,
}

struct DemoRangeRun {
    next: i64,
    end: i64,
    step: i64,
    column_ids: Vec<usize>,
}

impl TableFunction for DemoRange {
    fn bind(&self, input: &TableBindInput) -> Result<TableBinding> {
        let end = input.parameters[0].as_i128().unwrap_or(0) as i64;
        let step = match input.named("step") {
            Some(value) => value.as_i128().unwrap_or(1) as i64,
            None => 1,
        };
        if step <= 0 {
            return Err(Error::new(ErrorKind::InvalidInput, "demo_range: step must be positive"));
        }
        let rows = if end <= 0 { 0 } else { (end - 1) / step + 1 };
        Ok(TableBinding {
            names: vec!["i".into(), "square".into(), "label".into()],
            types: vec![LogicalType::BIGINT, LogicalType::BIGINT, LogicalType::VARCHAR],
            cardinality: Some((rows as u64, true)),
            scan: Box::new(DemoRangeScan { end, step }),
        })
    }
}

impl TableScan for DemoRangeScan {
    fn init(&self, column_ids: &[usize]) -> Result<Box<dyn TableRun>> {
        Ok(Box::new(DemoRangeRun {
            next: 0,
            end: self.end,
            step: self.step,
            column_ids: column_ids.to_vec(),
        }))
    }
}

impl TableRun for DemoRangeRun {
    fn next(&mut self, output: &mut ChunkMut<'_>) -> Result<()> {
        let mut values = Vec::new();
        while self.next < self.end && values.len() < output.capacity() {
            values.push(self.next);
            self.next = self.next.saturating_add(self.step);
        }
        for (column, &id) in self.column_ids.iter().enumerate() {
            let out = output.column_mut(column);
            match id {
                0 => out.data_mut::<i64>()[..values.len()].copy_from_slice(&values),
                1 => {
                    for (slot, v) in out.data_mut::<i64>().iter_mut().zip(&values) {
                        *slot = v.wrapping_mul(*v);
                    }
                }
                2 => {
                    let labels: Vec<String> = values.iter().map(|v| format!("row {v}")).collect();
                    out.set_strs(0, labels.iter().map(|l| Some(l.as_bytes())));
                }
                _ => {}
            }
        }
        output.set_len(values.len());
        Ok(())
    }
}

// ----------------------------------------------------------------------------------------------------------------
// demo_product(x): the product of the non-NULL values, NULL if there are none
// ----------------------------------------------------------------------------------------------------------------

struct Product;

#[derive(Default)]
struct ProductState {
    product: f64,
    seen: bool,
}

impl AggregateFunction for Product {
    type State = ProductState;

    fn new_state(&self) -> Result<ProductState> {
        Ok(ProductState::default())
    }

    fn update(&self, input: &Chunk<'_>, states: &mut [&mut ProductState], rows: &[usize]) -> Result<()> {
        let column = input.column(0);
        let data = column.data::<f64>();
        for (row, &state) in rows.iter().enumerate().take(input.len()) {
            if column.is_valid(row) {
                let state = &mut states[state];
                let value = data[column.index(row)];
                state.product = if state.seen { state.product * value } else { value };
                state.seen = true;
            }
        }
        Ok(())
    }

    fn combine(&self, source: &ProductState, target: &mut ProductState) -> Result<()> {
        if source.seen {
            target.product = if target.seen {
                target.product * source.product
            } else {
                source.product
            };
            target.seen = true;
        }
        Ok(())
    }

    fn finalize(&self, states: &[&ProductState], result: &mut ColumnMut<'_>) -> Result<()> {
        for (row, state) in states.iter().enumerate() {
            result.data_mut::<f64>()[row] = state.product;
            if !state.seen {
                result.set_null(row, true);
            }
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------------------------------------------------
// The demo_bin format: a header with the columns' names and types, then blocks of up to a chunk of rows
// ----------------------------------------------------------------------------------------------------------------

const MAGIC: &[u8; 8] = b"DEMOBIN1";

fn io_error(error: std::io::Error) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

fn corrupt() -> Error {
    Error::new(ErrorKind::InvalidInput, "the demo_bin file is cut short or corrupt")
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    if input.len() < n {
        return Err(corrupt());
    }
    let (head, tail) = input.split_at(n);
    *input = tail;
    Ok(head)
}

fn take_array<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    take(input, N)?.try_into().map_err(|_| corrupt())
}

fn take_u64(input: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(take_array(input)?))
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn take_bytes<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = usize::try_from(take_u64(input)?).map_err(|_| corrupt())?;
    take(input, len)
}

/// Rows `start..start + count` of `column`: a validity byte per row, then the values, typed by the physical type.
fn encode(column: &Column<'_>, start: usize, count: usize, out: &mut Vec<u8>) -> Result<()> {
    let rows = start..start + count;
    out.extend(rows.clone().map(|row| u8::from(column.is_valid(row))));
    macro_rules! fixed {
        ($t:ty, $bytes:expr) => {{
            let data = column.data::<$t>();
            for row in rows {
                let value = if column.is_valid(row) {
                    data[column.index(row)]
                } else {
                    <$t>::default()
                };
                out.extend_from_slice(&$bytes(value));
            }
        }};
    }
    let ty = column.logical_type();
    match ty.physical_type() {
        PhysicalType::Bool => fixed!(bool, |v: bool| [u8::from(v)]),
        PhysicalType::Int8 => fixed!(i8, i8::to_le_bytes),
        PhysicalType::Int16 => fixed!(i16, i16::to_le_bytes),
        PhysicalType::Int32 => fixed!(i32, i32::to_le_bytes),
        PhysicalType::Int64 => fixed!(i64, i64::to_le_bytes),
        PhysicalType::Int128 => fixed!(i128, i128::to_le_bytes),
        PhysicalType::UInt8 => fixed!(u8, u8::to_le_bytes),
        PhysicalType::UInt16 => fixed!(u16, u16::to_le_bytes),
        PhysicalType::UInt32 => fixed!(u32, u32::to_le_bytes),
        PhysicalType::UInt64 => fixed!(u64, u64::to_le_bytes),
        PhysicalType::UInt128 => fixed!(u128, u128::to_le_bytes),
        PhysicalType::Float => fixed!(f32, f32::to_le_bytes),
        PhysicalType::Double => fixed!(f64, f64::to_le_bytes),
        PhysicalType::Interval => fixed!(Interval, |v: Interval| {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&v.months.to_le_bytes());
            bytes[4..8].copy_from_slice(&v.days.to_le_bytes());
            bytes[8..].copy_from_slice(&v.micros.to_le_bytes());
            bytes
        }),
        PhysicalType::Varchar => {
            for row in rows {
                if let Some(bytes) = column.str_at(row) {
                    put_bytes(out, bytes);
                }
            }
        }
        PhysicalType::Struct => {
            for child in 0..ty.struct_children().len() {
                encode(&column.child(child)?, start, count, out)?;
            }
        }
        PhysicalType::List => {
            let entries = column.data::<ListEntry>();
            let entries: Vec<ListEntry> = rows
                .map(|row| {
                    if column.is_valid(row) {
                        entries[column.index(row)]
                    } else {
                        ListEntry::default()
                    }
                })
                .collect();
            for entry in &entries {
                out.extend_from_slice(&entry.length.to_le_bytes());
            }
            let child = column.child(0)?;
            for entry in entries.iter().filter(|e| e.length > 0) {
                encode(&child, entry.offset as usize, entry.length as usize, out)?;
            }
        }
        PhysicalType::Array => {
            let size = ty.array_size().unwrap_or(0) as usize;
            encode(&column.child(0)?, start * size, count * size, out)?;
        }
        other => {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                format!("demo_bin cannot store a {ty} column ({other})"),
            ));
        }
    }
    Ok(())
}

/// What [`encode`] wrote, into rows `start..start + count` of `column`.
fn decode(column: &mut ColumnMut<'_>, start: usize, count: usize, input: &mut &[u8]) -> Result<()> {
    let valid: Vec<bool> = take(input, count)?.iter().map(|&b| b != 0).collect();
    macro_rules! fixed {
        ($t:ty, $n:literal, $from:expr) => {{
            let data = column.data_mut::<$t>();
            for row in 0..count {
                data[start + row] = $from(take_array::<$n>(input)?);
            }
        }};
    }
    let ty = column.logical_type().clone();
    match ty.physical_type() {
        PhysicalType::Bool => fixed!(bool, 1, |b: [u8; 1]| b[0] != 0),
        PhysicalType::Int8 => fixed!(i8, 1, i8::from_le_bytes),
        PhysicalType::Int16 => fixed!(i16, 2, i16::from_le_bytes),
        PhysicalType::Int32 => fixed!(i32, 4, i32::from_le_bytes),
        PhysicalType::Int64 => fixed!(i64, 8, i64::from_le_bytes),
        PhysicalType::Int128 => fixed!(i128, 16, i128::from_le_bytes),
        PhysicalType::UInt8 => fixed!(u8, 1, u8::from_le_bytes),
        PhysicalType::UInt16 => fixed!(u16, 2, u16::from_le_bytes),
        PhysicalType::UInt32 => fixed!(u32, 4, u32::from_le_bytes),
        PhysicalType::UInt64 => fixed!(u64, 8, u64::from_le_bytes),
        PhysicalType::UInt128 => fixed!(u128, 16, u128::from_le_bytes),
        PhysicalType::Float => fixed!(f32, 4, f32::from_le_bytes),
        PhysicalType::Double => fixed!(f64, 8, f64::from_le_bytes),
        PhysicalType::Interval => fixed!(Interval, 16, |b: [u8; 16]| Interval {
            months: i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            days: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            micros: i64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
        }),
        PhysicalType::Varchar => {
            let strings = valid
                .iter()
                .map(|&valid| if valid { take_bytes(input).map(Some) } else { Ok(None) })
                .collect::<Result<Vec<_>>>()?;
            column.set_strs(start, strings);
        }
        PhysicalType::Struct => {
            for child in 0..ty.struct_children().len() {
                decode(&mut column.child_mut(child)?, start, count, input)?;
            }
        }
        PhysicalType::List => {
            let lengths = (0..count)
                .map(|_| take_u64(input).map(|n| n as usize))
                .collect::<Result<Vec<_>>>()?;
            let first = column.list_size();
            let total: usize = lengths.iter().sum();
            column.set_list_size(first + total);
            {
                let mut child = column.child_mut(0)?;
                let mut offset = first;
                for &length in lengths.iter().filter(|&&n| n > 0) {
                    decode(&mut child, offset, length, input)?;
                    offset += length;
                }
            }
            let entries = column.data_mut::<ListEntry>();
            let mut offset = first;
            for (row, &length) in lengths.iter().enumerate() {
                entries[start + row] = ListEntry::new(offset as u64, length as u64);
                offset += length;
            }
        }
        PhysicalType::Array => {
            let size = ty.array_size().unwrap_or(0) as usize;
            decode(&mut column.child_mut(0)?, start * size, count * size, input)?;
        }
        other => {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                format!("demo_bin cannot read a {ty} column ({other})"),
            ));
        }
    }
    for (row, &valid) in valid.iter().enumerate() {
        if !valid {
            column.set_null(start + row, true);
        }
    }
    Ok(())
}

struct DemoBinTo;

struct DemoBinBound {
    header: Vec<u8>,
}

struct DemoBinSink {
    file: OutputFile,
    block: Vec<u8>,
}

impl CopyTo for DemoBinTo {
    fn bind(&self, input: &CopyToBindInput) -> Result<Box<dyn CopyToBound>> {
        if let Some((option, _)) = input.options.first() {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("demo_bin has no option \"{option}\""),
            ));
        }
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&(input.names.len() as u64).to_le_bytes());
        for (name, ty) in input.names.iter().zip(&input.types) {
            put_bytes(&mut header, name.as_bytes());
            put_bytes(&mut header, &type_to_bytes(ty)?);
        }
        Ok(Box::new(DemoBinBound { header }))
    }
}

impl CopyToBound for DemoBinBound {
    fn init(&self, path: &str) -> Result<Box<dyn CopyToSink>> {
        let mut file = OutputFile::create(path)?;
        file.write_all(&self.header).map_err(io_error)?;
        Ok(Box::new(DemoBinSink {
            file,
            block: Vec::new(),
        }))
    }
}

impl CopyToSink for DemoBinSink {
    fn sink(&mut self, chunk: &Chunk<'_>) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.block.clear();
        self.block.extend_from_slice(&(chunk.len() as u64).to_le_bytes());
        for column in chunk.columns() {
            encode(column, 0, chunk.len(), &mut self.block)?;
        }
        self.file.write_all(&self.block).map_err(io_error)?;
        Ok(())
    }

    fn finalize(&mut self) -> Result<()> {
        self.file.write_all(&0u64.to_le_bytes()).map_err(io_error)?;
        self.file.finish()
    }
}

struct ReadDemoBin;

struct DemoBinScan {
    bytes: Arc<Vec<u8>>,
    /// where the first block starts
    blocks: usize,
}

struct DemoBinRun {
    bytes: Arc<Vec<u8>>,
    at: usize,
}

impl TableFunction for ReadDemoBin {
    fn bind(&self, input: &TableBindInput) -> Result<TableBinding> {
        let path = input.parameters[0].try_to_string()?;
        let file = InputFile::open(&path)?;
        let mut bytes = vec![0u8; file.size() as usize];
        file.read_exact_at(&mut bytes, 0).map_err(io_error)?;
        let mut rest = bytes.as_slice();
        if take(&mut rest, MAGIC.len())? != MAGIC {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("\"{path}\" is not a demo_bin file"),
            ));
        }
        let columns = take_u64(&mut rest)? as usize;
        let mut names = Vec::with_capacity(columns);
        let mut types = Vec::with_capacity(columns);
        for _ in 0..columns {
            names.push(String::from_utf8(take_bytes(&mut rest)?.to_vec()).map_err(|_| corrupt())?);
            let (ty, tail) = type_from_bytes(take_bytes(&mut rest)?)?;
            if !tail.is_empty() {
                return Err(corrupt());
            }
            types.push(ty);
        }
        if !input.expected_types.is_empty() && input.expected_types != types {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("\"{path}\" has the columns {types:?}, not those of the table"),
            ));
        }
        let blocks = bytes.len() - rest.len();
        Ok(TableBinding {
            names,
            types,
            cardinality: None,
            scan: Box::new(DemoBinScan {
                bytes: Arc::new(bytes),
                blocks,
            }),
        })
    }
}

impl TableScan for DemoBinScan {
    fn init(&self, _column_ids: &[usize]) -> Result<Box<dyn TableRun>> {
        Ok(Box::new(DemoBinRun {
            bytes: self.bytes.clone(),
            at: self.blocks,
        }))
    }
}

impl TableRun for DemoBinRun {
    fn next(&mut self, output: &mut ChunkMut<'_>) -> Result<()> {
        let mut rest = &self.bytes[self.at..];
        let rows = take_u64(&mut rest)? as usize;
        if rows > STANDARD_VECTOR_SIZE.min(output.capacity()) {
            return Err(corrupt());
        }
        if rows > 0 {
            for column in output.columns_mut() {
                decode(column, 0, rows, &mut rest)?;
            }
            self.at = self.bytes.len() - rest.len();
        }
        output.set_len(rows);
        Ok(())
    }
}
