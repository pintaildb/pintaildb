// Ported from cpp-baseline/extension/json/json_scan.cpp, json_reader.cpp and json_functions/read_json.cpp
// @ rust-port-baseline
//
//! `read_json` and its kin. A file is read whole, one thread scans it, and the columns come from
//! the structure of a sample of its records.

use super::csv_sniffer::{Parsing, can_cast};
use super::file_system::Compression;
use super::physical::{PhysicalOperator, SourceState};
use crate::function::dates::strptime_micros;
use crate::function::json::{Json, ParseError, Structure, json_type, parse_prefix_with, transform_with};
use pintaildb_common::types::{LogicalType, Timestamp};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::sync::Arc;

/// `JSONFormat`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum JsonFormat {
    #[default]
    Auto,
    Unstructured,
    NewlineDelimited,
    Array,
}

/// `JSONScanData`
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JsonScanData {
    /// the files, found as the scan asks for them (`MultiFileList`)
    pub files: crate::execution::multi_file::FileList,
    pub format: JsonFormat,
    pub compression: Compression,
    /// each record is an object of the columns, instead of the value of one column
    pub records: bool,
    /// the records as text, as `read_json_objects` gives them
    pub objects: bool,
    /// `geojson`: Features are rows of a geometry and their properties (`JSONReader::ReadGeoJSON`)
    pub geojson: bool,
    pub names: Vec<String>,
    pub types: Vec<LogicalType>,
    pub ignore_errors: bool,
    /// for the hint of a transform error
    pub auto_detect: bool,
    pub case_insensitive: bool,
    pub date_format: Option<String>,
    pub timestamp_format: Option<String>,
    pub filename: bool,
    pub hive: Vec<(String, LogicalType)>,
    /// the virtual columns, after the rest
    pub virtual_columns: Vec<crate::execution::multi_file::VirtualColumn>,
    /// the name of the table function, for EXPLAIN
    pub function_name: String,
    /// the columns of `output_types` the scan outputs, in order (`column_ids`); `None` for all.
    /// The others are not converted, so their values cannot fail.
    pub projection: Option<Vec<usize>>,
    /// the order the binder read the columns in, which projection pushdown keeps
    pub column_order: crate::execution::multi_file::ColumnOrder,
    /// `ExtraOperatorInfo::file_filters`: the filters that left files out, as text
    pub file_filters: String,
    /// how many files there were before filters left some out
    pub total_files: Option<usize>,
    /// `estimated_cardinality_per_file`, from the records sampled at bind
    pub cardinality_per_file: Option<u64>,
}

impl JsonScanData {
    /// The types of the columns the scan outputs.
    pub fn projected_types(&self) -> Vec<LogicalType> {
        let types = self.output_types();
        match &self.projection {
            Some(columns) => columns.iter().map(|&c| types[c].clone()).collect(),
            None => types,
        }
    }

    /// The output columns the scan outputs, by their position among all of them.
    pub fn projected_columns(&self) -> Vec<usize> {
        match &self.projection {
            Some(columns) => columns.clone(),
            None => (0..self.output_types().len()).collect(),
        }
    }

    /// The names of all output columns, by position.
    pub fn output_names(&self) -> Vec<String> {
        let mut names = self.names.clone();
        if self.filename {
            names.push("filename".to_string());
        }
        names.extend(self.hive.iter().map(|(name, _)| name.clone()));
        names.extend(self.virtual_columns.iter().map(|c| c.name().to_string()));
        names
    }

    /// The value of the output column at `at` in the file at `path`, if it has one for the whole
    /// file (the file name and the hive partitions).
    pub fn known_value(&self, at: usize, path: &str) -> Option<Value> {
        known_value(&self.names, self.filename, &self.hive, &self.virtual_columns, at, path)
    }
}

/// The value of output column `at` of a multi-file scan for the file at `path`, when it is the same
/// for all its rows: its file name or a hive partition.
pub fn known_value(
    names: &[String],
    filename: bool,
    hive: &[(String, LogicalType)],
    virtual_columns: &[crate::execution::multi_file::VirtualColumn],
    at: usize,
    path: &str,
) -> Option<Value> {
    let mut next = names.len();
    if filename {
        if at == next {
            return Some(Value::varchar(path));
        }
        next += 1;
    }
    if let Some((key, ty)) = at.checked_sub(next).and_then(|i| hive.get(i)) {
        return super::csv::hive_value(path, key, ty).ok();
    }
    next += hive.len();
    match at.checked_sub(next).and_then(|i| virtual_columns.get(i)) {
        Some(crate::execution::multi_file::VirtualColumn::Filename) => Some(Value::varchar(path)),
        _ => None,
    }
}

impl JsonScanData {
    pub fn output_types(&self) -> Vec<LogicalType> {
        let mut types = self.types.clone();
        if self.filename {
            types.push(LogicalType::VARCHAR);
        }
        types.extend(self.hive.iter().map(|(_, ty)| ty.clone()));
        types.extend(crate::execution::multi_file::virtual_types(&self.virtual_columns));
        types
    }
}

/// A record of a file and the bytes it is (the unit `read_json_objects` gives), or why it isn't
/// one, by the byte where that shows.
pub type Record = std::result::Result<(Json, std::ops::Range<usize>), ParseError>;

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn skip_space(data: &[u8], mut at: usize) -> usize {
    while data.get(at).copied().is_some_and(is_space) {
        at += 1;
    }
    at
}

fn lines_of(data: &[u8], raw: bool) -> Vec<Record> {
    lines_in(data, 0, data.len(), usize::MAX, raw).0
}

/// The records of the lines of `data` that start in `from..to`, `limit` of them at most, and where the line after
/// the last of them starts: a file of lines is read a part at a time, by the scan as it gets there and by threads
/// that each have a range of its lines. A line is parsed with all of `data` behind it, as [`run_on_error`] has it.
fn lines_in(data: &[u8], from: usize, to: usize, limit: usize, raw: bool) -> (Vec<Record>, usize) {
    let mut records = Vec::new();
    let mut start = from;
    while start < to.min(data.len()) && records.len() < limit {
        let end = data[start..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(data.len(), |i| start + i);
        let first = skip_space(&data[..end], start);
        if first < end {
            records.push(match parse_prefix_with(&data[..end], first, raw) {
                Ok((value, stop)) if skip_space(&data[..end], stop) == end => Ok((value, first..stop)),
                Ok((_, stop)) => Err(ParseError {
                    position: stop,
                    message: "unexpected content after document",
                }),
                Err(error) => Err(run_on_error(data, first, end, raw).unwrap_or(error)),
            });
        }
        start = end + 1;
    }
    (records, start)
}

/// How many records [`lines_in`] gives of the lines that start in `from..to`: the lines that are not blank.
fn count_lines(data: &[u8], from: usize, to: usize) -> usize {
    let mut count = 0;
    let mut start = from;
    while start < to.min(data.len()) {
        let end = data[start..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(data.len(), |i| start + i);
        count += usize::from(skip_space(&data[..end], start) < end);
        start = end + 1;
    }
    count
}

/// `JSONReader::ParseJSON`: yyjson reads a line with the rest of the buffer after it, so a line it can't parse
/// fails where the document would, past the end of the line: a string left open runs into the newline (an
/// unexpected control character), and a document that only ends on a later line is "unexpected end of data" at
/// the newline. Not for a line that starts with a number, which it reads alone, nor for an error on a later line,
/// whose record [`record_error`] could not find.
fn run_on_error(data: &[u8], first: usize, end: usize, raw: bool) -> Option<ParseError> {
    if data.get(first).is_some_and(|c| c.is_ascii_digit() || *c == b'-') {
        return None;
    }
    match parse_prefix_with(data, first, raw) {
        Err(error) if error.position <= end => Some(error),
        Err(_) => None,
        Ok((_, stop)) if stop > end => Some(ParseError {
            position: end,
            message: "unexpected end of data. Try auto-detecting the JSON format",
        }),
        Ok(_) => None,
    }
}

fn concatenated(data: &[u8], raw: bool) -> Vec<Record> {
    let mut records = Vec::new();
    let mut at = skip_space(data, 0);
    while at < data.len() {
        match parse_prefix_with(data, at, raw) {
            Ok((value, end)) => {
                records.push(Ok((value, at..end)));
                at = skip_space(data, end);
                // a comma between values is fine in C++'s unstructured format
                if data.get(at) == Some(&b',') {
                    at = skip_space(data, at + 1);
                }
            }
            Err(error) => {
                records.push(Err(error));
                break;
            }
        }
    }
    records
}

/// The errors of `JSONReader`'s array format, which are of the file and not of a record.
const NOT_AN_ARRAY: &str = "expected top-level JSON array";
const NO_CLOSING_BRACKET: &str = "missing closing brace";
const TRAILING_DATA: &str = "empty array with trailing data";

fn array_items(data: &[u8], raw: bool) -> Vec<Record> {
    let start = skip_space(data, 0);
    if start == data.len() {
        return Vec::new();
    }
    let not_an_array = || {
        vec![Err(ParseError {
            position: start,
            message: NOT_AN_ARRAY,
        })]
    };
    if data[start] != b'[' {
        return not_an_array();
    }
    // each item on its own, for the bytes it is
    let mut records = Vec::new();
    let mut at = skip_space(data, start + 1);
    if at == data.len() {
        return vec![Err(ParseError {
            position: at,
            message: NO_CLOSING_BRACKET,
        })];
    }
    if data[at] == b']' {
        if skip_space(data, at + 1) != data.len() {
            return vec![Err(ParseError {
                position: at,
                message: TRAILING_DATA,
            })];
        }
        return records;
    }
    loop {
        match data.get(at) {
            Some(b']') => break,
            None => {
                return vec![Err(ParseError {
                    position: at,
                    message: "unexpected end of data",
                })];
            }
            _ => {}
        }
        let end = match parse_prefix_with(data, at, raw) {
            Ok((value, end)) => {
                records.push(Ok((value, at..end)));
                end
            }
            Err(error) => return vec![Err(error)],
        };
        at = skip_space(data, end);
        match data.get(at) {
            Some(b',') => at = skip_space(data, at + 1),
            Some(b']') => break,
            None => {
                return vec![Err(ParseError {
                    position: at,
                    message: "unexpected end of data",
                })];
            }
            _ => {
                return vec![Err(ParseError {
                    position: at,
                    message: "unexpected character, expected a comma or a closing bracket",
                })];
            }
        }
    }
    if skip_space(data, at + 1) != data.len() {
        return not_an_array();
    }
    records
}

/// The records of a file, and the format they turned out to have.
pub fn read_records(data: &[u8], format: JsonFormat) -> (Vec<Record>, JsonFormat) {
    read_records_with(data, format, false)
}

/// `read_records`, with `raw` every number kept as its text (`JSONCommon::NumbersAsRaw`).
pub fn read_records_with(data: &[u8], format: JsonFormat, raw: bool) -> (Vec<Record>, JsonFormat) {
    read_some_records(data, format, raw, usize::MAX)
}

/// The records a sample of a file is taken from (`JSONSchemaTask`, which reads only as far as its sample goes):
/// of a file of lines the first `sample_size` in whole vectors and one more, which says that the file goes on,
/// as [`estimate_per_file`] asks; of another file, all of them.
pub fn read_sample_records(data: &[u8], format: JsonFormat, sample_size: usize) -> (Vec<Record>, JsonFormat) {
    let limit = sample_size
        .div_ceil(STANDARD_VECTOR_SIZE)
        .saturating_mul(STANDARD_VECTOR_SIZE)
        .saturating_add(1);
    read_some_records(data, format, false, limit)
}

/// [`read_records_with`], of a file of lines only its first `limit` records.
fn read_some_records(data: &[u8], format: JsonFormat, raw: bool, limit: usize) -> (Vec<Record>, JsonFormat) {
    let bom = data.starts_with(&[0xef, 0xbb, 0xbf]);
    let body = if bom { &data[3..] } else { data };
    let lines = match format {
        JsonFormat::NewlineDelimited => true,
        JsonFormat::Auto => limit != usize::MAX && detect_format(body) == JsonFormat::NewlineDelimited,
        _ => false,
    };
    let (mut records, format) = if lines {
        (
            lines_in(body, 0, body.len(), limit, raw).0,
            JsonFormat::NewlineDelimited,
        )
    } else {
        records_of(body, format, raw)
    };
    if bom {
        for record in &mut records {
            match record {
                Ok((_, span)) => *span = span.start + 3..span.end + 3,
                Err(error) => error.position += 3,
            }
        }
    }
    (records, format)
}

fn records_of(data: &[u8], format: JsonFormat, raw: bool) -> (Vec<Record>, JsonFormat) {
    match format {
        JsonFormat::Array => (array_items(data, raw), JsonFormat::Array),
        JsonFormat::NewlineDelimited => (lines_of(data, raw), JsonFormat::NewlineDelimited),
        JsonFormat::Unstructured => (concatenated(data, raw), JsonFormat::Unstructured),
        JsonFormat::Auto => match detect_format(data) {
            JsonFormat::Array => (array_items(data, raw), JsonFormat::Array),
            JsonFormat::NewlineDelimited => (lines_of(data, raw), JsonFormat::NewlineDelimited),
            _ => (concatenated(data, raw), JsonFormat::Unstructured),
        },
    }
}

/// `DetectFormatAndRecordType`, of the format: a first line that is a document makes the file
/// newline-delimited (or an array, if it is all of it); else it is an array if it starts as one.
fn detect_format(data: &[u8]) -> JsonFormat {
    let first = skip_space(data, 0);
    if let Some(newline) = data.iter().position(|&c| c == b'\n') {
        let line_size = skip_space(data, newline);
        if let Ok((json, end)) = parse_prefix_with(&data[..line_size], first, false)
            && skip_space(&data[..line_size], end) == line_size
        {
            return if matches!(json, Json::Array(_)) && line_size == data.len() {
                JsonFormat::Array
            } else {
                JsonFormat::NewlineDelimited
            };
        }
    }
    match data.get(first) {
        None | Some(b'{') => JsonFormat::Unstructured,
        Some(b'[') => match parse_prefix_with(data, first, false) {
            // more than one top-level array is not an array
            Ok((_, end)) if skip_space(data, end) != data.len() => JsonFormat::Unstructured,
            _ => JsonFormat::Array,
        },
        Some(_) => JsonFormat::Unstructured,
    }
}

/// `JSONReader::ThrowParseError`
pub fn record_error(path: &str, data: &[u8], format: JsonFormat, error: &ParseError) -> Error {
    let file_error = |message: String| Error::new(ErrorKind::InvalidInput, message);
    match error.message {
        NOT_AN_ARRAY => {
            let first = data.get(error.position).map_or(' ', |&c| c as char);
            return file_error(format!(
                "Expected top-level JSON array with format='array', but first character is '{first}' in file \"{path}\".\n Try setting format='auto' or format='newline_delimited'."
            ));
        }
        NO_CLOSING_BRACKET => {
            return file_error(format!(
                "Missing closing brace ']' in JSON array with format='array' in file \"{path}\""
            ));
        }
        TRAILING_DATA => {
            return file_error(format!(
                "Empty array with trailing data when parsing JSON array with format='array' in file \"{path}\""
            ));
        }
        _ => {}
    }
    let before = &data[..error.position.min(data.len())];
    let (byte, line) = if format == JsonFormat::NewlineDelimited {
        // `AddParseError`: the byte within the record, which starts after the last newline before the error, and the
        // records before it, counted 1 too many twice (`AddError` and `ThrowErrorsIfPossible` each add 1)
        let start = before.iter().rposition(|&c| c == b'\n').map_or(0, |at| at + 1);
        let start = skip_space(&data[..error.position.min(data.len())], start);
        let records = before[..before.iter().rposition(|&c| c == b'\n').unwrap_or(0)]
            .split(|&c| c == b'\n')
            .filter(|line| line.iter().any(|&c| !is_space(c)))
            .count();
        (error.position - start + 1, records + 2)
    } else {
        (error.position + 1, before.iter().filter(|&&c| c == b'\n').count() + 1)
    };
    Error::new(
        ErrorKind::InvalidInput,
        format!(
            "Malformed JSON in file \"{path}\", at byte {byte} in line {line}: {}.",
            error.message
        ),
    )
}

/// `JSONStructure` of the records, with what strings turn out to hold.
pub fn infer(records: &[&Json]) -> Structure {
    infer_with(records, false)
}

/// `infer`, with `case_insensitive_keys`.
pub fn infer_with(records: &[&Json], case_insensitive: bool) -> Structure {
    infer_options(records, case_insensitive, false)
}

/// `infer_with`, with `geojson` its geometries GEOMETRY.
pub fn infer_options(records: &[&Json], case_insensitive: bool, geojson: bool) -> Structure {
    let mut structure = Structure::Null;
    for record in records {
        structure = structure.merge_with(
            Structure::of_options(record, case_insensitive, geojson),
            case_insensitive,
        );
    }
    structure
}

/// Whether a file is GeoJSON by its name (`.geojson`, `.geojsonl`, compressed or not).
pub fn is_geojson_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let lower = lower
        .strip_suffix(".gz")
        .or_else(|| lower.strip_suffix(".zst"))
        .unwrap_or(&lower);
    lower.ends_with(".geojson") || lower.ends_with(".geojsonl")
}

fn member<'a>(object: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    object.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn has_type(object: &[(String, Json)], name: &str) -> bool {
    matches!(member(object, "type"), Some(Json::Str(t)) if t == name)
}

/// `JSONReader::ReadGeoJSON`: a FeatureCollection is a record per Feature; a Feature its geometry, then its own `id`
/// and `bbox`, then its properties (one whose name is taken gets a suffix, as the names of columns do); a bare
/// geometry a record of it alone. Other records are as they are.
pub fn geojson_records(records: Vec<Record>) -> Vec<Record> {
    let mut result = Vec::with_capacity(records.len());
    for record in records {
        let (mut json, span) = match record {
            Ok(found) => found,
            Err(error) => {
                result.push(Err(error));
                continue;
            }
        };
        let kind = match &json {
            Json::Object(object)
                if has_type(object, "FeatureCollection")
                    && matches!(member(object, "features"), Some(Json::Array(_))) =>
            {
                1
            }
            Json::Object(object) if has_type(object, "Feature") => 2,
            json if pintaildb_common::geojson::is_geojson_geometry(json) => 3,
            _ => 0,
        };
        match kind {
            1 => {
                if let Json::Object(object) = &mut json
                    && let Some((_, Json::Array(features))) = object.iter_mut().find(|(k, _)| k == "features")
                {
                    for feature in std::mem::take(features) {
                        result.push(Ok((feature_record(feature), span.clone())));
                    }
                }
            }
            2 => result.push(Ok((feature_record(json), span))),
            3 => result.push(Ok((Json::Object(vec![("geometry".to_string(), json)]), span))),
            _ => result.push(Ok((json, span))),
        }
    }
    result
}

/// A Feature as a record: `geometry`, `id`, `bbox` and the properties.
fn feature_record(mut feature: Json) -> Json {
    let members = match &mut feature {
        Json::Object(members) => std::mem::take(members),
        _ => return feature,
    };
    let mut geometry = Json::Null;
    let mut id = None;
    let mut bbox = None;
    let mut properties = Vec::new();
    for (key, value) in members {
        match key.as_str() {
            "geometry" => geometry = value,
            "id" => id = Some(value),
            "bbox" => bbox = Some(value),
            "properties" => {
                let mut value = value;
                if let Json::Object(items) = &mut value {
                    properties = std::mem::take(items);
                }
            }
            _ => {}
        }
    }
    let mut fields = vec![("geometry".to_string(), geometry)];
    if let Some(id) = id {
        fields.push(("id".to_string(), id));
    }
    if let Some(bbox) = bbox {
        fields.push(("bbox".to_string(), bbox));
    }
    for (key, value) in properties {
        let mut name = key.clone();
        let mut suffix = 1;
        while fields.iter().any(|(k, _)| k.eq_ignore_ascii_case(&name)) {
            name = format!("{key}_{suffix}");
            suffix += 1;
        }
        fields.push((name, value));
    }
    Json::Object(fields)
}

/// A string that is a date, a timestamp or a UUID everywhere: `JSONSchema::TryStringToType`.
pub fn refine_type(ty: LogicalType, values: &[&Json], formats: &Formats) -> LogicalType {
    use pintaildb_common::types::LogicalTypeId as Id;
    let parts = |key: &str| -> Vec<&Json> {
        values
            .iter()
            .filter_map(|value| match value {
                Json::Object(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            })
            .collect()
    };
    match ty.id() {
        Id::Varchar if ty.alias().is_none() => {
            let texts: Vec<&str> = values
                .iter()
                .filter_map(|value| match value {
                    Json::Str(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if texts.is_empty() || texts.len() != values.iter().filter(|v| !matches!(v, Json::Null)).count() {
                return ty;
            }
            let zoned = LogicalType::new(Id::TimestampTz);
            if formats.date.is_some() && texts.iter().all(|text| string_fits(text, &LogicalType::DATE, formats)) {
                return LogicalType::DATE;
            }
            // `DateFormatMap`: without a format given, the first template every value fits; one format for all
            // columns
            if formats.date.is_none() {
                let candidates: Vec<&'static str> = match formats.detected_date.get() {
                    Some(found) => vec![found],
                    None => DATE_TEMPLATES.to_vec(),
                };
                if let Some(found) = candidates
                    .into_iter()
                    .find(|format| texts.iter().all(|text| strptime_micros(text, format).is_ok()))
                {
                    formats.detected_date.set(Some(found));
                    return LogicalType::DATE;
                }
            }
            // `EliminateCandidateFormats`: without a format given, the first template every value fits, a special
            // (`infinity`, `epoch`) fitting any; a template with an offset makes it a TIMESTAMPTZ, and values with and
            // without one fit none
            if formats.timestamp.is_none() {
                let special =
                    |text: &str| matches!(text.to_ascii_lowercase().as_str(), "infinity" | "-infinity" | "epoch");
                if let Some(found) = TIMESTAMP_TEMPLATES.into_iter().find(|format| {
                    texts
                        .iter()
                        .all(|text| special(text) || strptime_micros(text, format).is_ok())
                }) {
                    if found.contains('Z') || found.contains("%z") {
                        return zoned;
                    }
                    // the scan reads a form no cast reads with the format found; one such format for the file
                    if !found.contains('T') && formats.detected_timestamp.get().is_none_or(|known| known == found) {
                        formats.detected_timestamp.set(Some(found));
                    }
                    return LogicalType::TIMESTAMP;
                }
            } else if texts
                .iter()
                .all(|text| string_fits(text, &LogicalType::TIMESTAMP, formats))
            {
                // a format given makes only TIMESTAMPs, read with it
                return LogicalType::TIMESTAMP;
            }
            if texts.iter().all(|text| string_fits(text, &LogicalType::UUID, formats)) {
                return LogicalType::UUID;
            }
            ty
        }
        Id::BigInt => {
            if values
                .iter()
                .any(|value| matches!(value, Json::UInt(x) if *x > i64::MAX as u64))
            {
                LogicalType::HUGEINT
            } else {
                ty
            }
        }
        Id::Struct => {
            let children: Vec<(String, LogicalType)> = ty
                .struct_children()
                .iter()
                .map(|(name, child)| (name.clone(), refine_type(child.clone(), &parts(name), formats)))
                .collect();
            if formats
                .map_threshold
                .is_some_and(|threshold| children.len() >= threshold)
            {
                let first = children[0].1.clone();
                let same = children.iter().all(|(_, child)| *child == first);
                return LogicalType::map(LogicalType::VARCHAR, if same { first } else { json_type() });
            }
            LogicalType::struct_type(children)
        }
        Id::List => {
            let items: Vec<&Json> = values
                .iter()
                .filter_map(|value| match value {
                    Json::Array(items) => Some(items.iter()),
                    _ => None,
                })
                .flatten()
                .collect();
            let child = ty.child_type().cloned().unwrap_or(LogicalType::VARCHAR);
            LogicalType::list(refine_type(child, &items, formats))
        }
        _ => ty,
    }
}

/// How values of a file become columns.
#[derive(Debug, Clone, Default)]
pub struct Formats {
    pub date: Option<String>,
    pub timestamp: Option<String>,
    pub missing_keys_are_null: bool,
    pub case_insensitive: bool,
    /// `error_duplicate_key`: an object with a key twice is an error (the scan's, unless it ignores errors)
    pub error_duplicate_key: bool,
    /// objects with at least this many keys are MAPs (`map_inference_threshold`); `None` turns that off
    pub map_threshold: Option<usize>,
    /// the date format auto-detection settled on (`DateFormatMap`), which the scan then reads with
    pub detected_date: std::cell::Cell<Option<&'static str>>,
    /// the timestamp format it settled on
    pub detected_timestamp: std::cell::Cell<Option<&'static str>>,
}

/// The timestamp formats of `FORMAT_TEMPLATES`, from the last, as they are tried; the ISO ones a cast reads too.
const TIMESTAMP_TEMPLATES: [&str; 12] = [
    "%Y-%m-%dT%H:%M:%S.%f%z",
    "%Y-%m-%dT%H:%M:%S%z",
    "%Y-%m-%dT%H:%M:%S.%fZ",
    "%Y-%m-%dT%H:%M:%SZ",
    "%Y-%m-%dT%H:%M:%S",
    "%y-%m-%d %H:%M:%S",
    "%Y-%m-%d %H:%M:%S",
    "%d-%m-%y %H:%M:%S",
    "%d-%m-%Y %H:%M:%S",
    "%m-%d-%y %I:%M:%S %p",
    "%m-%d-%Y %I:%M:%S %p",
    "%Y-%m-%d %H:%M:%S.%f",
];

/// `FORMAT_TEMPLATES` of `JSONScanData::InitializeFormats`, in the order `EliminateCandidateFormats` tries them: from
/// the last.
const DATE_TEMPLATES: [&str; 6] = ["%y-%m-%d", "%Y-%m-%d", "%d-%m-%y", "%d-%m-%Y", "%m-%d-%y", "%m-%d-%Y"];

fn string_fits(text: &str, ty: &LogicalType, formats: &Formats) -> bool {
    let format = match ty.id() {
        pintaildb_common::types::LogicalTypeId::Date => formats.date.as_deref(),
        pintaildb_common::types::LogicalTypeId::Timestamp => formats.timestamp.as_deref(),
        _ => None,
    };
    if let Some(format) = format {
        return strptime_micros(text, format).is_ok();
    }
    // `DefaultTryCast(.., strict)`: a strict UUID is 32 digits and 4 hyphens (`BaseUUID::FromString`)
    if ty.id() == pintaildb_common::types::LogicalTypeId::Uuid {
        let bytes = text.as_bytes();
        if bytes.len() != 36 || [8, 13, 18, 23].iter().any(|&at| bytes[at] != b'-') {
            return false;
        }
    }
    let parsing = Parsing {
        decimal_separator: b'.',
        ..Parsing::default()
    };
    can_cast(text, ty, &parsing)
}

/// What a string with a format of its own is.
pub fn formatted_value(text: &str, ty: &LogicalType, formats: &Formats) -> Option<Value> {
    use pintaildb_common::types::LogicalTypeId as Id;
    match ty.id() {
        Id::Date => {
            let micros = strptime_micros(text, formats.date.as_deref()?).ok()?;
            Some(Value::date(match micros {
                i64::MAX => pintaildb_common::types::Date::INFINITY,
                m if m == -i64::MAX => pintaildb_common::types::Date::NINFINITY,
                m => Timestamp(m).date(),
            }))
        }
        Id::Timestamp => {
            let micros = strptime_micros(text, formats.timestamp.as_deref()?).ok()?;
            Some(Value::timestamp(Timestamp(micros)))
        }
        _ => None,
    }
}

/// How far a scan got.
#[derive(Debug, Default)]
pub struct JsonScanState {
    file: usize,
    data: Vec<u8>,
    records: Option<std::vec::IntoIter<Record>>,
    /// the format the file turned out to have, and how many of its records were read
    format: JsonFormat,
    record: usize,
    virtual_rows: crate::execution::multi_file::VirtualRows,
    /// of a file of lines, which is parsed as the scan gets to them and not all at once: where its next line starts
    lines: Option<usize>,
}

/// `JSONCommon::ValToString`: a value written, cut after `max_len` bytes.
fn val_to_string(value: &Json, max_len: usize) -> String {
    let text = value.text();
    if text.len() <= max_len {
        return text;
    }
    let mut end = max_len;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// `JSONReader::AddTransformError`: where in which file a record failed, with what to try.
fn transform_error(scan: &JsonScanData, path: &str, format: JsonFormat, record: usize, error: Error) -> Error {
    if error.kind != ErrorKind::InvalidInput && error.kind != ErrorKind::Conversion {
        return error;
    }
    let unit = if format == JsonFormat::NewlineDelimited {
        "line"
    } else {
        "record/value"
    };
    let hint = if scan.auto_detect {
        "\nTry increasing 'sample_size', reducing 'maximum_depth', specifying 'columns', 'format' or 'records' \
         manually, setting 'ignore_errors' to true, or setting 'union_by_name' to true when reading multiple files \
         with a different structure."
    } else {
        "\nTry setting 'auto_detect' to true, specifying 'format' or 'records' manually, or setting 'ignore_errors' \
         to true."
    };
    Error::new(
        ErrorKind::InvalidInput,
        format!(
            "JSON transform error in file \"{path}\", in {unit} {record}: {}{hint}",
            error.message
        ),
    )
}

fn record_row(
    scan: &JsonScanData,
    record: &Json,
    text: &[u8],
    formats: &Formats,
    strict: bool,
    wanted: &[bool],
) -> Result<Option<Vec<Value>>> {
    // `ReadJSONObjectsFunction`: the bytes of the record as they are
    if scan.objects {
        return Value::varchar(String::from_utf8_lossy(text).into_owned())
            .reinterpret(&json_type())
            .map(|v| Some(vec![v]));
    }
    if !scan.records {
        if !wanted[0] {
            return Ok(Some(vec![Value::null(scan.types[0].clone())]));
        }
        let value = transform_with(record, &scan.types[0], strict, formats)?;
        return Ok(Some(vec![value]));
    }
    let Json::Object(items) = record else {
        // `TransformObject`: with errors ignored, what is no object is a row of NULLs
        if scan.ignore_errors {
            return Ok(Some(scan.types.iter().map(|ty| Value::null(ty.clone())).collect()));
        }
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Expected OBJECT, but got {}: {}",
                record.kind_name(),
                val_to_string(record, 50)
            ),
        ));
    };
    let mut row = Vec::with_capacity(scan.names.len());
    for ((name, ty), &wanted) in scan.names.iter().zip(&scan.types).zip(wanted) {
        // projection pushdown: a column the scan does not output is not converted
        if !wanted {
            row.push(Value::null(ty.clone()));
            continue;
        }
        let found = crate::function::json::object_member(record, items, name, formats)?;
        let value = match found {
            Some(item) => match transform_with(item, ty, strict, formats) {
                Ok(value) => value,
                Err(_) if scan.ignore_errors => return Ok(None),
                Err(error) => return Err(error),
            },
            None => Value::null(ty.clone()),
        };
        row.push(value);
    }
    Ok(Some(row))
}

fn extra_columns(scan: &JsonScanData, path: &str, columns: &mut Vec<Vector>) -> Result<()> {
    // the same in every row of the chunk: a constant vector
    let constant = |ty: &LogicalType, value: &Value| -> Result<Vector> {
        let mut column = Vector::new(ty.clone(), 1);
        column.set_value(0, value)?;
        column.set_constant();
        Ok(column)
    };
    if scan.filename {
        columns.push(constant(&LogicalType::VARCHAR, &Value::varchar(path))?);
    }
    if !scan.hive.is_empty() {
        for (key, ty) in &scan.hive {
            let value = super::csv::hive_value(path, key, ty)?;
            columns.push(constant(ty, &value)?);
        }
    }
    Ok(())
}

/// The `read_json` table function.
#[derive(Debug)]
pub struct PhysicalJsonScan {
    pub types: Vec<LogicalType>,
    pub scan: Arc<JsonScanData>,
}

impl PhysicalOperator for PhysicalJsonScan {
    fn name(&self) -> &'static str {
        "READ_JSON"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(JsonScanState::default())
    }
    fn reports_bytes_scanned(&self) -> bool {
        true
    }
    /// `JSONScan`'s parallel scan: a file of lines is cut where lines start, into parts that threads read at once,
    /// in the order of the files and of their lines. A file of another format is one part.
    fn parallel_source(&self) -> Option<(super::physical::SharedSourceState, usize)> {
        use crate::execution::multi_file::VirtualColumn;
        let scan = &self.scan;
        // GeoJSON gathers its features from all of a file, and the rows of a file are numbered as they come: a scan
        // that puts out their numbers reads them in order (the virtual columns come after those of the file, its
        // name and its hive partitions)
        let first_virtual = scan.types.len() + usize::from(scan.filename) + scan.hive.len();
        let numbered = scan.virtual_columns.iter().enumerate().any(|(at, column)| {
            !matches!(column, VirtualColumn::Filename | VirtualColumn::FileIndex)
                && scan
                    .projection
                    .as_ref()
                    .is_none_or(|columns| columns.contains(&(first_virtual + at)))
        });
        if scan.geojson || scan.format == JsonFormat::Array || scan.format == JsonFormat::Unstructured || numbered {
            return None;
        }
        // files still listed from a remote glob: the threads read them, and cut them into parts, as they claim the
        // parts (`JSONGlobalTableFunctionState`), rather than all of them first
        if scan.files.listing() {
            let found = JsonParts::default();
            return Some((Box::new(ParallelJsonScan::open_ended(found)), 0));
        }
        // nothing is read before it is known that the files are read here: reading them is logged and counted
        let all = scan.files.all().ok()?;
        let mut total = 0u64;
        for path in &all {
            if matches!(scan.compression.for_path(path), Compression::Gzip | Compression::Zstd) {
                return None;
            }
            total += super::file_system::file_size(&super::file_system::expand_path(path))?;
        }
        if total < 2 * PARALLEL_PART_BYTES as u64 || total > PARALLEL_MAX_BYTES {
            return None;
        }
        let mut found = JsonParts::default();
        for (file, path) in all.iter().enumerate() {
            // a file that can't be read gives its error where the files are read in order
            self.add_file_parts(&mut found, file, path).ok()?;
        }
        found.done = true;
        let count = found.parts.len();
        Some((Box::new(ParallelJsonScan::fixed(found)), count))
    }
    fn parallel_chunks(
        &self,
        state: &super::physical::SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        self.read_parallel_part(state, index, emit).map(|_| ())
    }
    fn open_ended(&self, state: &super::physical::SharedSourceState) -> bool {
        let shared: &ParallelJsonScan = state.downcast_ref().expect("parallel json scan state");
        shared.open_ended
    }
    fn parallel_morsel(
        &self,
        state: &super::physical::SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        self.read_parallel_part(state, index, emit)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let state: &mut JsonScanState = state.downcast_mut().expect("json scan state");
        let scan = &self.scan;
        let convert = self.conversion();
        loop {
            let Some(path) = scan.files.get(state.file)? else {
                return Ok(None);
            };
            let path = &path;
            if state.records.is_none() && state.lines.is_none() {
                state.data = super::file_system::read_file_cached(path, scan.compression)?;
                // the buffers read all of the file
                let bytes = super::file_system::file_size(path).unwrap_or(state.data.len() as u64);
                if let Some(profiler) = super::profiler::current() {
                    profiler.add_bytes_scanned(self, bytes);
                }
                state.record = 0;
                let body = if state.data.starts_with(&[0xef, 0xbb, 0xbf]) {
                    3
                } else {
                    0
                };
                // a file of lines is parsed as the scan gets to them, so that only the records of a chunk are held
                let lines = !scan.geojson
                    && match scan.format {
                        JsonFormat::NewlineDelimited => true,
                        JsonFormat::Auto => detect_format(&state.data[body..]) == JsonFormat::NewlineDelimited,
                        _ => false,
                    };
                if lines {
                    state.lines = Some(body);
                    state.format = JsonFormat::NewlineDelimited;
                } else {
                    let (mut records, format) = read_records_with(&state.data, scan.format, convert.raw);
                    if scan.geojson {
                        records = geojson_records(records);
                    }
                    state.records = Some(records.into_iter());
                    state.format = format;
                }
            }
            let mut rows = Vec::with_capacity(STANDARD_VECTOR_SIZE);
            while rows.len() < STANDARD_VECTOR_SIZE {
                let want = STANDARD_VECTOR_SIZE - rows.len();
                let batch: Vec<Record> = match state.lines {
                    Some(at) => {
                        let (batch, next) = lines_in(&state.data, at, state.data.len(), want, convert.raw);
                        state.lines = Some(next);
                        batch
                    }
                    None => state.records.as_mut().expect("just read").take(want).collect(),
                };
                if batch.is_empty() {
                    break;
                }
                let (format, mut record) = (state.format, state.record);
                let converted = self.convert_records(
                    batch,
                    &state.data,
                    path,
                    format,
                    &mut record,
                    &|| 0,
                    &convert,
                    &mut rows,
                );
                state.record = record;
                converted?;
            }
            if rows.is_empty() {
                state.records = None;
                state.lines = None;
                state.file += 1;
                continue;
            }
            return self
                .rows_chunk(rows, path, state.file, &mut state.virtual_rows)
                .map(Some);
        }
    }
}

/// A part of at least this many bytes of a file of lines is what a thread of a parallel scan reads.
const PARALLEL_PART_BYTES: usize = 4 << 20;
/// A parallel scan holds the bytes of its files until their parts are read: above this many, they are read one
/// after the other.
const PARALLEL_MAX_BYTES: u64 = 4 << 30;

/// A part of a file of a parallel scan: the lines that start in `from..to`, or all of a file that is not lines.
#[derive(Clone, Copy)]
struct JsonPart {
    file: usize,
    from: usize,
    to: usize,
    /// where the file starts, after a byte order mark
    body: usize,
    lines: bool,
}

/// A file of a parallel scan: its bytes, until the last of its parts is read.
struct JsonPartFile {
    data: parking_lot::Mutex<Option<Arc<Vec<u8>>>>,
    left: std::sync::atomic::AtomicUsize,
}

/// What the threads of a parallel scan share: the parts of its files, of every file, or of those read so far, which
/// threads read more of as they claim parts.
struct ParallelJsonScan {
    found: parking_lot::Mutex<JsonParts>,
    open_ended: bool,
}

/// The parts of the files of a parallel scan found so far.
#[derive(Default)]
struct JsonParts {
    files: Vec<Arc<JsonPartFile>>,
    parts: Vec<JsonPart>,
    /// every file's are
    done: bool,
}

impl ParallelJsonScan {
    fn fixed(found: JsonParts) -> Self {
        Self {
            found: parking_lot::Mutex::new(found),
            open_ended: false,
        }
    }

    fn open_ended(found: JsonParts) -> Self {
        Self {
            found: parking_lot::Mutex::new(found),
            open_ended: true,
        }
    }
}

/// How the records of a scan become rows.
struct Conversion {
    formats: Formats,
    strict: bool,
    wanted: Vec<bool>,
    /// `JSONCommon::NumbersAsRaw`: a DECIMAL reads numbers from their text
    raw: bool,
}

impl PhysicalJsonScan {
    /// Reads file `file` at `path` and cuts it into the parts of a parallel scan: a file of lines where lines start,
    /// any other file whole.
    fn add_file_parts(&self, found: &mut JsonParts, file: usize, path: &str) -> Result<()> {
        let scan = &self.scan;
        let data = super::file_system::read_file_cached(path, scan.compression)?;
        if let Some(profiler) = super::profiler::current() {
            profiler.add_bytes_scanned(self, data.len() as u64);
        }
        let body = if data.starts_with(&[0xef, 0xbb, 0xbf]) { 3 } else { 0 };
        let lines =
            scan.format == JsonFormat::NewlineDelimited || detect_format(&data[body..]) == JsonFormat::NewlineDelimited;
        let before = found.parts.len();
        if lines {
            let mut from = body;
            while from < data.len() {
                // the part ends where the first line after its bytes starts
                let nominal = (from + PARALLEL_PART_BYTES).min(data.len());
                let to = data[nominal - 1..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(data.len(), |i| nominal + i);
                found.parts.push(JsonPart {
                    file,
                    from,
                    to,
                    body,
                    lines: true,
                });
                from = to;
            }
        } else {
            found.parts.push(JsonPart {
                file,
                from: 0,
                to: data.len(),
                body,
                lines: false,
            });
        }
        found.files.push(Arc::new(JsonPartFile {
            data: parking_lot::Mutex::new(Some(Arc::new(data))),
            left: std::sync::atomic::AtomicUsize::new(found.parts.len() - before),
        }));
        Ok(())
    }

    /// Part `index` of a parallel scan and its file: of an open-ended scan, the next files read and cut into parts
    /// as it takes; none past the last.
    fn parallel_part(&self, shared: &ParallelJsonScan, index: usize) -> Result<Option<(JsonPart, Arc<JsonPartFile>)>> {
        let mut found = shared.found.lock();
        while found.parts.len() <= index && !found.done {
            let file = found.files.len();
            let Some(path) = self.scan.files.get(file)? else {
                found.done = true;
                break;
            };
            // a file of no parts is empty: it is still a file, with no part of its own
            self.add_file_parts(&mut found, file, &path)?;
        }
        Ok(found
            .parts
            .get(index)
            .map(|part| (*part, Arc::clone(&found.files[part.file]))))
    }

    /// The chunks of part `index` of a parallel scan, and whether it was there.
    fn read_parallel_part(
        &self,
        state: &super::physical::SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        let shared: &ParallelJsonScan = state.downcast_ref().expect("parallel json scan state");
        let Some((part, file)) = self.parallel_part(shared, index)? else {
            return Ok(false);
        };
        let data = file.data.lock().clone();
        let result = match &data {
            Some(data) => self.read_part(&part, data, emit),
            None => Ok(()),
        };
        // the last part of a file lets its bytes go
        if file.left.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            *file.data.lock() = None;
        }
        result.map(|()| true)
    }

    fn conversion(&self) -> Conversion {
        let scan = &self.scan;
        Conversion {
            formats: Formats {
                date: scan.date_format.clone(),
                timestamp: scan.timestamp_format.clone(),
                missing_keys_are_null: true,
                case_insensitive: scan.case_insensitive,
                error_duplicate_key: !scan.ignore_errors,
                map_threshold: None,
                detected_date: Default::default(),
                detected_timestamp: Default::default(),
            },
            strict: !scan.ignore_errors,
            wanted: (0..scan.types.len())
                .map(|column| scan.projection.as_ref().is_none_or(|p| p.contains(&column)))
                .collect(),
            raw: scan.types.iter().any(crate::function::json::contains_decimal),
        }
    }

    /// The rows of `records` of `data`, onto `rows`. `record` counts the records of the file read so far, on top of
    /// the `before()` that a part of it starts after, for the errors that say which record they are about.
    #[allow(clippy::too_many_arguments)]
    fn convert_records(
        &self,
        records: Vec<Record>,
        data: &[u8],
        path: &str,
        format: JsonFormat,
        record: &mut usize,
        before: &dyn Fn() -> usize,
        convert: &Conversion,
        rows: &mut Vec<Vec<Value>>,
    ) -> Result<()> {
        let scan = &self.scan;
        for item in records {
            match item {
                Ok((value, span)) => {
                    *record += 1;
                    let text = &data[span];
                    let row = record_row(scan, &value, text, &convert.formats, convert.strict, &convert.wanted)
                        .map_err(|error| transform_error(scan, path, format, before() + *record, error))?;
                    if let Some(row) = row {
                        rows.push(row);
                    }
                }
                // a record that isn't JSON is a row of NULLs (the NULL value it is read as)
                // only lines can be skipped: elsewhere nothing says where the next record starts
                Err(_) if scan.ignore_errors && format == JsonFormat::NewlineDelimited => {
                    *record += 1;
                    rows.push(scan.types.iter().map(|ty| Value::null(ty.clone())).collect());
                }
                Err(error) => return Err(record_error(path, data, format, &error)),
            }
        }
        Ok(())
    }

    /// The chunk of `rows` of a file: their columns, those of the file and the virtual ones, and of all that the
    /// columns the scan puts out.
    fn rows_chunk(
        &self,
        rows: Vec<Vec<Value>>,
        path: &str,
        file: usize,
        virtual_rows: &mut crate::execution::multi_file::VirtualRows,
    ) -> Result<DataChunk> {
        let scan = &self.scan;
        let count = rows.len();
        let mut columns = Vec::with_capacity(scan.types.len() + 1 + scan.hive.len());
        for (index, ty) in scan.types.iter().enumerate() {
            let mut column = Vector::new(ty.clone(), count);
            for (row, values) in rows.iter().enumerate() {
                column.set_value(row, &values[index])?;
            }
            columns.push(column);
        }
        extra_columns(scan, path, &mut columns)?;
        let chunk = crate::execution::multi_file::append_virtual_columns(
            DataChunk::from_columns(columns, count),
            &scan.virtual_columns,
            path,
            file,
            virtual_rows,
            None,
        )?;
        Ok(match &scan.projection {
            Some(columns) => {
                let count = chunk.len();
                DataChunk::from_columns(columns.iter().map(|&c| chunk.column(c).clone()).collect(), count)
            }
            None => chunk,
        })
    }

    /// The chunks of a part of a file of a parallel scan, in the order of its records.
    fn read_part(&self, part: &JsonPart, data: &[u8], emit: &mut dyn FnMut(DataChunk) -> Result<()>) -> Result<()> {
        let scan = &self.scan;
        let path = &scan.files.path(part.file);
        let convert = self.conversion();
        let mut virtual_rows = crate::execution::multi_file::VirtualRows::default();
        let mut record = 0;
        if !part.lines {
            let (records, format) = read_records_with(data, scan.format, convert.raw);
            let mut records = records.into_iter();
            loop {
                let mut rows = Vec::with_capacity(STANDARD_VECTOR_SIZE);
                while rows.len() < STANDARD_VECTOR_SIZE {
                    let batch: Vec<Record> = records.by_ref().take(STANDARD_VECTOR_SIZE - rows.len()).collect();
                    if batch.is_empty() {
                        break;
                    }
                    self.convert_records(batch, data, path, format, &mut record, &|| 0, &convert, &mut rows)?;
                }
                if rows.is_empty() {
                    return Ok(());
                }
                emit(self.rows_chunk(rows, path, part.file, &mut virtual_rows)?)?;
            }
        }
        // the records of the file before this part, for an error that says which line it is about
        let before = || count_lines(data, part.body, part.from);
        let format = JsonFormat::NewlineDelimited;
        let mut at = part.from;
        loop {
            let mut rows = Vec::with_capacity(STANDARD_VECTOR_SIZE);
            while rows.len() < STANDARD_VECTOR_SIZE {
                let (batch, next) = lines_in(data, at, part.to, STANDARD_VECTOR_SIZE - rows.len(), convert.raw);
                at = next;
                if batch.is_empty() {
                    break;
                }
                self.convert_records(batch, data, path, format, &mut record, &before, &convert, &mut rows)?;
            }
            if rows.is_empty() {
                return Ok(());
            }
            emit(self.rows_chunk(rows, path, part.file, &mut virtual_rows)?)?;
        }
    }
}

/// `estimated_cardinality_per_file` of `ReadJSONBind`: the size of a file over the average size of
/// the records sampled from it (`JSONSchemaTask`). C++ samples whole vectors of records until it has
/// `sample_size`, and counts the bytes its buffer moved on by; for a file of lines whose last line
/// has no newline, that last line is read into a buffer of its own, and the count wraps around to
/// the size of that line alone.
pub fn estimate_per_file(
    data: &[u8],
    records: &[Record],
    format: JsonFormat,
    file_size: u64,
    sample_size: usize,
) -> Option<u64> {
    let count = records.len();
    let tuples = count.min(
        sample_size
            .div_ceil(STANDARD_VECTOR_SIZE)
            .saturating_mul(STANDARD_VECTOR_SIZE),
    );
    if tuples == 0 {
        return None;
    }
    let bytes = if tuples < count {
        match &records[tuples - 1] {
            Ok((_, span)) => (span.end + 1).min(data.len()),
            Err(error) => error.position.min(data.len()),
        }
    } else if format == JsonFormat::NewlineDelimited && data.last() != Some(&b'\n') {
        data.len() - data.iter().rposition(|&c| c == b'\n').map_or(0, |at| at + 1)
    } else {
        data.len()
    };
    let average = (bytes / tuples).max(1) as u64;
    Some(file_size / average)
}
