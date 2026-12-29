// The schema `read_json` infers from a sample of records: cpp-baseline/extension/json/json_schema_inference.cpp
// (`JSONStructureNode`, `JSONStructure::ExtractStructure`, `MergeNodes` and `StructureToType`). Each node counts the
// values it saw and the NULLs among them, which decides whether an object is a STRUCT or a MAP.

use super::json_scan::{Formats, refine_type};
use crate::function::json::json_type;
use crate::stack;
use pintaildb_common::json::Json;
use pintaildb_common::types::{LogicalType, LogicalTypeId};

/// How deep the type of a record goes at most; what is deeper is JSON. All that plans, runs, saves and copies a type
/// recurses over it, also on the 2 MiB stack of a server's thread, where a table of 600 levels did not fit. (C++ refuses
/// a record of 128 levels.)
const MAX_RECORD_DEPTH: usize = 128;

/// What [`infer`] infers with.
pub struct InferOptions {
    pub case_insensitive: bool,
    pub geojson: bool,
    /// `maximum_depth`: deeper values are JSON
    pub max_depth: usize,
    /// `field_appearance_threshold`
    pub field_appearance: f64,
    /// `map_inference_threshold`: `None` for -1, which makes no MAPs
    pub map_threshold: Option<usize>,
}

/// `LogicalTypeId`s of a `JSONStructureDescription`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Null,
    Boolean,
    UBigInt,
    BigInt,
    HugeInt,
    Double,
    Varchar,
    Geometry,
    List,
    Struct,
}

impl Kind {
    fn is_numeric(self) -> bool {
        matches!(self, Kind::Double | Kind::UBigInt | Kind::BigInt | Kind::HugeInt)
    }

    /// `MaxNumericType`
    fn max_numeric(a: Kind, b: Kind) -> Kind {
        if a == Kind::Double || b == Kind::Double {
            Kind::Double
        } else if a == Kind::HugeInt || b == Kind::HugeInt {
            Kind::HugeInt
        } else if matches!((a, b), (Kind::BigInt, Kind::UBigInt) | (Kind::UBigInt, Kind::BigInt)) {
            // a BIGINT and a UBIGINT need a HUGEINT for the range of both
            Kind::HugeInt
        } else {
            Kind::BigInt
        }
    }
}

/// `JSONStructureDescription`
#[derive(Debug, Clone)]
struct Description {
    kind: Kind,
    /// the element of a LIST (one), or the fields of a STRUCT
    children: Vec<Node>,
    has_large_ubigint: bool,
    /// the strings seen, which [`refine_type`] makes a DATE, a TIMESTAMP or a UUID if they all are one
    strings: Vec<Json>,
}

impl Description {
    fn new(kind: Kind) -> Self {
        Description {
            kind,
            children: Vec::new(),
            has_large_ubigint: false,
            strings: Vec::new(),
        }
    }

    /// `GetOrCreateChild()`: the element of a LIST
    fn element(&mut self) -> &mut Node {
        if self.children.is_empty() {
            self.children.push(Node::default());
        }
        &mut self.children[0]
    }

    /// `GetOrCreateChild(key)`: the field of a STRUCT, named by its first spelling when keys are case-insensitive
    fn field(&mut self, key: &str, case_insensitive: bool) -> &mut Node {
        let found = self.children.iter().position(|child| {
            let name = child.key.as_deref().unwrap_or_default();
            if case_insensitive {
                name.eq_ignore_ascii_case(key)
            } else {
                name == key
            }
        });
        let at = match found {
            Some(at) => at,
            None => {
                self.children.push(Node {
                    key: Some(key.to_string()),
                    ..Node::default()
                });
                self.children.len() - 1
            }
        };
        &mut self.children[at]
    }
}

/// `JSONStructureNode`
#[derive(Debug, Clone, Default)]
struct Node {
    key: Option<String>,
    count: u64,
    null_count: u64,
    descriptions: Vec<Description>,
}

impl Node {
    /// `GetOrCreateDescription`
    fn description(&mut self, kind: Kind) -> &mut Description {
        if self.descriptions.is_empty() {
            self.descriptions.push(Description::new(kind));
            return self.descriptions.last_mut().expect("just pushed");
        }
        // only a NULL so far: it becomes this
        if self.descriptions.len() == 1 && self.descriptions[0].kind == Kind::Null {
            self.descriptions[0].kind = kind;
            return &mut self.descriptions[0];
        }
        if kind == Kind::Null {
            return self.descriptions.last_mut().expect("not empty");
        }
        let found = self
            .descriptions
            .iter()
            .position(|d| d.kind == kind || (kind.is_numeric() && d.kind.is_numeric()));
        match found {
            Some(at) => {
                let description = &mut self.descriptions[at];
                if description.kind != kind {
                    description.kind = Kind::max_numeric(kind, description.kind);
                }
                description
            }
            None => {
                self.descriptions.push(Description::new(kind));
                self.descriptions.last_mut().expect("just pushed")
            }
        }
    }

    /// `JSONStructure::ExtractStructure`, of a value `depth` levels into its record. Nodes that are merged later are
    /// all of one depth, so none of them has a description where the depth ends: they are JSON.
    fn extract(&mut self, json: &Json, options: &InferOptions, depth: usize) {
        self.count += 1;
        if depth >= options.max_depth.min(MAX_RECORD_DEPTH) {
            if matches!(json, Json::Null) {
                self.null_count += 1;
            }
            return;
        }
        match json {
            Json::Null => {
                self.null_count += 1;
                self.description(Kind::Null);
            }
            Json::Bool(_) => {
                self.description(Kind::Boolean);
            }
            Json::UInt(value) => {
                let description = self.description(Kind::UBigInt);
                if *value > i64::MAX as u64 {
                    description.has_large_ubigint = true;
                }
            }
            Json::Int(_) => {
                self.description(Kind::BigInt);
            }
            Json::Real(_) | Json::Raw(_) => {
                self.description(Kind::Double);
            }
            Json::Str(_) => self.description(Kind::Varchar).strings.push(json.clone()),
            Json::Array(items) => {
                let element = self.description(Kind::List).element();
                stack::ensure(|| {
                    for item in items {
                        element.extract(item, options, depth + 1);
                    }
                });
            }
            Json::Object(_) if options.geojson && pintaildb_common::geojson::is_geojson_geometry(json) => {
                self.description(Kind::Geometry);
            }
            Json::Object(items) => {
                let description = self.description(Kind::Struct);
                stack::ensure(|| {
                    for (key, value) in items {
                        description
                            .field(key, options.case_insensitive)
                            .extract(value, options, depth + 1);
                    }
                });
            }
        }
    }

    /// `JSONStructure::MergeNodes`
    fn merge(&mut self, node: &Node, case_insensitive: bool) {
        self.count += node.count;
        self.null_count += node.null_count;
        for child in &node.descriptions {
            match child.kind {
                Kind::List => {
                    let element = self.description(Kind::List).element();
                    for item in &child.children {
                        element.merge(item, case_insensitive);
                    }
                }
                Kind::Struct => {
                    let description = self.description(Kind::Struct);
                    for field in &child.children {
                        let key = field.key.as_deref().unwrap_or_default();
                        description.field(key, case_insensitive).merge(field, case_insensitive);
                    }
                }
                kind => {
                    let description = self.description(kind);
                    description.has_large_ubigint |= child.has_large_ubigint;
                    if description.kind == Kind::Varchar {
                        description.strings.extend(child.strings.iter().cloned());
                    }
                }
            }
        }
    }
}

/// The type `read_json` infers for `records` (`DetectStructure` and `StructureToType`).
pub fn infer(records: &[&Json], options: &InferOptions, formats: &Formats) -> LogicalType {
    let mut node = Node::default();
    for record in records {
        node.extract(record, options, 0);
    }
    to_type(&node, options, formats, 0, &json_type())
}

/// `JSONStructure::StructureToType`
fn to_type(
    node: &Node,
    options: &InferOptions,
    formats: &Formats,
    depth: usize,
    null_type: &LogicalType,
) -> LogicalType {
    if depth >= options.max_depth {
        return json_type();
    }
    // nothing seen, or values of more than one kind
    let [description] = node.descriptions.as_slice() else {
        return json_type();
    };
    match description.kind {
        Kind::List => LogicalType::list(stack::ensure(|| {
            to_type(&description.children[0], options, formats, depth + 1, null_type)
        })),
        Kind::Struct => stack::ensure(|| object_type(node, description, options, formats, depth, null_type)),
        Kind::Varchar => {
            let strings: Vec<&Json> = description.strings.iter().collect();
            refine_type(LogicalType::VARCHAR, &strings, formats)
        }
        Kind::UBigInt if description.has_large_ubigint => LogicalType::HUGEINT,
        Kind::UBigInt | Kind::BigInt => LogicalType::BIGINT,
        Kind::HugeInt => LogicalType::HUGEINT,
        Kind::Double => LogicalType::DOUBLE,
        Kind::Boolean => LogicalType::BOOLEAN,
        Kind::Null => LogicalType::SQLNULL,
        Kind::Geometry => LogicalType::new(LogicalTypeId::Geometry),
    }
}

/// `IsStructureInconsistent`: the fields appear, on average, in fewer of the objects than the threshold.
fn inconsistent(description: &Description, node: &Node, threshold: f64) -> bool {
    let objects = node.count.saturating_sub(node.null_count);
    if objects == 0 {
        return false;
    }
    let total: f64 = description
        .children
        .iter()
        .map(|child| child.count as f64 / objects as f64)
        .sum();
    total / (description.children.len() as f64) < threshold
}

/// `GetMergedType`: the type of all the fields of an object merged into one node.
fn merged_type(
    description: &Description,
    options: &InferOptions,
    formats: &Formats,
    depth: usize,
    null_type: &LogicalType,
) -> LogicalType {
    let mut merged = Node::default();
    for child in &description.children {
        merged.merge(child, options.case_insensitive);
    }
    to_type(&merged, options, formats, depth + 1, null_type)
}

/// `StructureToTypeObject`
fn object_type(
    node: &Node,
    description: &Description,
    options: &InferOptions,
    formats: &Formats,
    depth: usize,
    null_type: &LogicalType,
) -> LogicalType {
    if description.children.is_empty() {
        return match options.map_threshold {
            // an empty object is a MAP of what it could hold
            Some(_) => LogicalType::map(LogicalType::VARCHAR, json_type()),
            None => json_type(),
        };
    }
    // an empty key can't name a field: such objects are MAPs, or JSON
    let empty_key = description
        .children
        .iter()
        .any(|child| child.key.as_deref() == Some(""));
    if empty_key && options.map_threshold.is_none() {
        return json_type();
    }
    if empty_key || (options.map_threshold.is_some() && inconsistent(description, node, options.field_appearance)) {
        return LogicalType::map(
            LogicalType::VARCHAR,
            merged_type(description, options, formats, depth + 1, null_type),
        );
    }
    let children: Vec<(String, LogicalType)> = description
        .children
        .iter()
        .map(|child| {
            (
                child.key.clone().unwrap_or_default(),
                to_type(child, options, formats, depth + 1, null_type),
            )
        })
        .collect();
    // many fields, all of similar enough types: a MAP
    if let Some(threshold) = options.map_threshold
        && children.len() >= threshold
    {
        let value = merged_type(description, options, formats, depth + 1, &LogicalType::SQLNULL);
        let mut total = 0.0;
        for (_, child) in &children {
            let similarity = similarity(&value, child, options.max_depth, depth + 1);
            if similarity < 0.0 {
                total = similarity;
                break;
            }
            total += similarity;
        }
        if total / children.len() as f64 >= 0.8 {
            let value = if null_type.id() != LogicalTypeId::SqlNull {
                merged_type(description, options, formats, depth + 1, null_type)
            } else {
                value
            };
            return LogicalType::map(LogicalType::VARCHAR, value);
        }
    }
    LogicalType::struct_type(children)
}

fn is_json(ty: &LogicalType) -> bool {
    *ty == json_type()
}

/// `CalculateMapAndStructSimilarity`
fn map_struct_similarity(
    map: &LogicalType,
    fields: &LogicalType,
    swapped: bool,
    max_depth: usize,
    depth: usize,
) -> f64 {
    let value = map_value(map);
    let children = fields.struct_children();
    let mut total = 0.0;
    for (_, child) in children {
        let s = if swapped {
            similarity(child, &value, max_depth, depth + 1)
        } else {
            similarity(&value, child, max_depth, depth + 1)
        };
        if s < 0.0 {
            return s;
        }
        total += s;
    }
    total / children.len() as f64
}

/// `CalculateTypeSimilarity`: how well `ty` fits in `merged`, from 0 to 1, or -1 if it doesn't.
fn similarity(merged: &LogicalType, ty: &LogicalType, max_depth: usize, depth: usize) -> f64 {
    if depth >= max_depth || merged.id() == LogicalTypeId::SqlNull || ty.id() == LogicalTypeId::SqlNull {
        return 1.0;
    }
    if is_json(merged) {
        return -1.0;
    }
    if is_json(ty) || merged == ty {
        return 1.0;
    }
    match merged.id() {
        LogicalTypeId::Struct => match ty.id() {
            LogicalTypeId::Map => map_struct_similarity(ty, merged, true, max_depth, depth),
            LogicalTypeId::Struct => {
                let merged_children = merged.struct_children();
                let mut total = 0.0;
                for (name, child) in ty.struct_children() {
                    let Some((_, merged_child)) = merged_children.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))
                    else {
                        return -1.0;
                    };
                    let s = similarity(merged_child, child, max_depth, depth + 1);
                    if s < 0.0 {
                        return s;
                    }
                    total += s;
                }
                total / merged_children.len() as f64
            }
            _ => -1.0,
        },
        LogicalTypeId::Map => match ty.id() {
            LogicalTypeId::Map => similarity(&map_value(merged), &map_value(ty), max_depth, depth + 1),
            LogicalTypeId::Struct => map_struct_similarity(merged, ty, false, max_depth, depth),
            _ => -1.0,
        },
        LogicalTypeId::List => match ty.id() {
            LogicalTypeId::List => similarity(
                merged.child_type().unwrap_or(&LogicalType::SQLNULL),
                ty.child_type().unwrap_or(&LogicalType::SQLNULL),
                max_depth,
                depth + 1,
            ),
            _ => -1.0,
        },
        // reached when the candidate types of the strings differ between the values of a map
        _ => 1.0,
    }
}

/// `MapType::ValueType`: the second field of a MAP's entry struct.
fn map_value(map: &LogicalType) -> LogicalType {
    map.child_type()
        .and_then(|entry| entry.struct_children().get(1))
        .map_or_else(json_type, |(_, value)| value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn infer_text(lines: &[&str], map_threshold: Option<usize>, case_insensitive: bool) -> LogicalType {
        let values: Vec<Json> = lines
            .iter()
            .map(|line| pintaildb_common::json::parse(line).expect("valid JSON"))
            .collect();
        let references: Vec<&Json> = values.iter().collect();
        let options = InferOptions {
            case_insensitive,
            geojson: false,
            max_depth: usize::MAX,
            field_appearance: 0.1,
            map_threshold,
        };
        infer(&references, &options, &Formats::default())
    }

    #[test]
    fn integers_of_both_signs_are_hugeints() {
        let ty = infer_text(&[r#"{"a": 1}"#, r#"{"a": -1}"#], Some(200), false);
        assert_eq!(ty, LogicalType::struct_type(vec![("a".into(), LogicalType::HUGEINT)]));
        let ty = infer_text(&[r#"{"a": 1}"#, r#"{"a": 2}"#], Some(200), false);
        assert_eq!(ty, LogicalType::struct_type(vec![("a".into(), LogicalType::BIGINT)]));
    }

    #[test]
    fn fields_that_rarely_appear_make_a_map() {
        let lines: Vec<String> = (0..11).map(|i| format!(r#"{{"o": {{"k{i}": {i}}}}}"#)).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let ty = infer_text(&lines, Some(200), false);
        let map = LogicalType::map(LogicalType::VARCHAR, LogicalType::BIGINT);
        assert_eq!(ty, LogicalType::struct_type(vec![("o".into(), map)]));
    }

    #[test]
    fn fields_of_dissimilar_types_stay_a_struct() {
        // with case-insensitive keys, Id and ID are one field of two types: the objects are not one map
        let ty = infer_text(&[r#"{"a": {"Id": 1}, "b": {"ID": "s"}}"#], Some(1), true);
        let a = LogicalType::map(LogicalType::VARCHAR, LogicalType::BIGINT);
        let b = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
        assert_eq!(ty, LogicalType::struct_type(vec![("a".into(), a), ("b".into(), b)]));
    }
}
