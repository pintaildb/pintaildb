// Ported from the C++ baseline's avro extension @ 4d95356, src/avro_copy.cpp and src/field_ids.cpp, with the schema text as avro-c
// (third_party/avro-c @ aad036b, lang/c/src/schema.c `avro_schema_to_json`) writes it into the file.

//! COPY ... TO with FORMAT avro: an object container of the rows, one block per chunk.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, NativeType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::file_system::OutputFile;
use pintaildb_core::function::udf::{CopyToBindInput, CopyToBound, CopyToSink, CopyToUdf};

use crate::container::{self, Codec, SYNC_SIZE, write_long};
use crate::schema::is_avro_id;

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}
fn binder(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}
fn internal(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Internal, message)
}

const FIELD_ID: &str = "__pintaildb_field_id";
const NULLABLE_ID: &str = "__pintaildb_nullable";
const EMPTY_STRUCT_MARKER: &str = "__pintaildb_empty_struct_marker";

//===--------------------------------------------------------------------===//
// Options
//===--------------------------------------------------------------------===//

/// The options of a COPY statement (`CopyOptions`): a bare option has no value.
struct CopyOptions {
    options: Vec<(String, Option<Value>)>,
    recognized: Vec<bool>,
}

impl CopyOptions {
    fn new(options: Vec<(String, Vec<Value>)>) -> Self {
        let options: Vec<_> = options
            .into_iter()
            .map(|(name, mut values)| {
                let value = match values.len() {
                    0 => None,
                    1 => values.pop(),
                    _ => Some(
                        Value::list(values[0].logical_type().clone(), values.clone())
                            .unwrap_or_else(|_| values.swap_remove(0)),
                    ),
                };
                (name, value)
            })
            .collect();
        let recognized = vec![false; options.len()];
        Self { options, recognized }
    }

    /// The option, marked recognized: `Some(None)` when it is given without a value.
    fn find(&mut self, name: &str) -> Option<Option<&Value>> {
        let index = self.options.iter().position(|(n, _)| n.eq_ignore_ascii_case(name))?;
        self.recognized[index] = true;
        Some(self.options[index].1.as_ref())
    }

    /// An option that needs a value.
    fn find_with_value(&mut self, name: &str) -> Result<Option<Value>> {
        match self.find(name) {
            None => Ok(None),
            Some(None) => Err(invalid(format!("{name} can not be provided without a value"))),
            Some(Some(value)) => Ok(Some(value.clone())),
        }
    }

    fn verify_all_recognized(&self) -> Result<()> {
        let mut unrecognized = Vec::new();
        for ((name, value), recognized) in self.options.iter().zip(&self.recognized) {
            if *recognized {
                continue;
            }
            let mut text = format!("key: \"{name}\"");
            if let Some(value) = value {
                text.push_str(&format!(" with value: '{}'", value.try_to_string()?));
            }
            unrecognized.push(text);
        }
        if unrecognized.is_empty() {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::InvalidConfiguration,
            format!(
                "The following option(s) are not recognized: {}",
                unrecognized.join(", ")
            ),
        ))
    }
}

//===--------------------------------------------------------------------===//
// Field ids
//===--------------------------------------------------------------------===//

/// `FieldID`: an id given in FIELD_IDS, whether its field may be NULL, and the ids of its children.
#[derive(Debug, Clone, Default)]
struct FieldId {
    id: Option<i32>,
    nullable: bool,
    children: ChildFieldIds,
}

impl FieldId {
    fn get(&self) -> Result<i32> {
        self.id.ok_or_else(|| internal("Field id of the field is not set"))
    }
}

/// `ChildFieldIDs`, by lowercase name.
#[derive(Debug, Clone, Default)]
struct ChildFieldIds(HashMap<String, FieldId>);

impl ChildFieldIds {
    fn find(&self, name: &str) -> Option<&FieldId> {
        self.0.get(&name.to_lowercase())
    }
}

/// `GetChildNameToTypeMap`.
fn child_types(ty: &LogicalType) -> Result<Vec<(String, LogicalType)>> {
    Ok(match ty.id() {
        LogicalTypeId::List => vec![("list".to_string(), ty.child_type().expect("LIST child").clone())],
        LogicalTypeId::Map => {
            let kv = ty.child_type().expect("MAP child").struct_children();
            vec![
                ("key".to_string(), kv[0].1.clone()),
                ("value".to_string(), kv[1].1.clone()),
            ]
        }
        LogicalTypeId::Struct => {
            let mut result = Vec::new();
            for (name, child) in ty.struct_children() {
                if name == FIELD_ID {
                    return Err(binder(format!(
                        "Cannot have column named \"{FIELD_ID}\" with FIELD_IDS"
                    )));
                }
                result.push((name.to_lowercase(), child.clone()));
            }
            result
        }
        _ => return Err(internal("Unexpected type in GetChildNameToTypeMap")),
    })
}

fn cast_failed(error: Error) -> Error {
    invalid(format!("Failed to cast value: {}", error.message))
}

/// `GetFieldIDs`.
fn get_field_ids(
    value: &Value,
    result: &mut ChildFieldIds,
    unique: &mut HashSet<i32>,
    types: &[(String, LogicalType)],
) -> Result<()> {
    let ty = value.logical_type();
    let ValueData::Struct(children) = value.data() else {
        return Err(binder(format!(
            "Expected FIELD_IDS to be a STRUCT, e.g., {{col1: 42, col2: {{{FIELD_ID}: 43, nested_col: 44}}, col3: 44}}"
        )));
    };
    if ty.id() != LogicalTypeId::Struct {
        return Err(binder(format!(
            "Expected FIELD_IDS to be a STRUCT, e.g., {{col1: 42, col2: {{{FIELD_ID}: 43, nested_col: 44}}, col3: 44}}"
        )));
    }
    for ((name, _), child) in ty.struct_children().iter().zip(children) {
        let col_name = name.to_lowercase();
        if col_name == FIELD_ID || col_name == NULLABLE_ID {
            continue;
        }
        let Some((_, col_type)) = types.iter().find(|(n, _)| *n == col_name) else {
            let names: Vec<&str> = types.iter().map(|(n, _)| n.as_str()).collect();
            return Err(binder(format!(
                "Column name \"{col_name}\" specified in FIELD_IDS not found. Consider using WRITE_PARTITION_COLUMNS \
                 if this column is a partition column. Available column names: [{}]",
                names.join(", ")
            )));
        };
        let mut id_value = None;
        let mut nullable_value = None;
        let mut has_children = false;
        if child.logical_type().id() == LogicalTypeId::Struct
            && let ValueData::Struct(nested) = child.data()
        {
            for ((nested_name, _), nested_value) in child.logical_type().struct_children().iter().zip(nested) {
                if nested_name == FIELD_ID {
                    id_value = Some(nested_value.clone());
                } else if nested_name == NULLABLE_ID {
                    nullable_value = Some(nested_value.clone());
                } else {
                    has_children = true;
                }
            }
        } else {
            id_value = Some(child.clone());
        }
        let mut field_id = FieldId {
            id: None,
            nullable: true,
            children: ChildFieldIds::default(),
        };
        if let Some(id_value) = id_value {
            let id =
                pintaildb_core::function::cast::cast_value(&id_value, &LogicalType::INTEGER).map_err(cast_failed)?;
            let id = id.as_i128().map(|i| i as i32).unwrap_or_default();
            if !unique.insert(id) {
                return Err(binder(format!("Duplicate field_id {id} found in FIELD_IDS")));
            }
            field_id.id = Some(id);
            if let Some(nullable) = nullable_value {
                let nullable = pintaildb_core::function::cast::cast_value(&nullable, &LogicalType::BOOLEAN)
                    .map_err(cast_failed)?;
                field_id.nullable = matches!(nullable.data(), ValueData::Bool(true));
            }
        }
        let entry = result.0.entry(col_name.clone()).or_insert(field_id);
        if has_children {
            if !matches!(
                col_type.id(),
                LogicalTypeId::List | LogicalTypeId::Map | LogicalTypeId::Struct
            ) {
                return Err(binder(format!(
                    "Column \"{col_name}\" with type \"{col_type}\" cannot have a nested FIELD_IDS specification"
                )));
            }
            let nested_types = child_types(col_type)?;
            get_field_ids(child, &mut entry.children, unique, &nested_types)?;
        }
    }
    Ok(())
}

/// `FieldIDUtils::ParseFieldIds`.
fn parse_field_ids(value: &Value, names: &[String], types: &[LogicalType]) -> Result<ChildFieldIds> {
    let mut columns = Vec::with_capacity(names.len());
    for (name, ty) in names.iter().zip(types) {
        if name == FIELD_ID {
            return Err(binder(format!(
                "Cannot have a column named \"{FIELD_ID}\" when writing FIELD_IDS"
            )));
        }
        columns.push((name.to_lowercase(), ty.clone()));
    }
    let mut result = ChildFieldIds::default();
    get_field_ids(value, &mut result, &mut HashSet::new(), &columns)?;
    Ok(result)
}

//===--------------------------------------------------------------------===//
// Schema
//===--------------------------------------------------------------------===//

/// A schema as avro-c holds it once it has parsed the one the extension generates.
#[derive(Debug, Clone)]
enum WSchema {
    Null,
    Boolean,
    Int(Option<&'static str>),
    Long(Option<&'static str>, Option<bool>),
    Float,
    Double,
    String,
    Bytes,
    Fixed {
        name: String,
        size: usize,
        logical: &'static str,
        precision_scale: Option<(u8, u8)>,
    },
    Record {
        name: String,
        fields: Vec<WField>,
    },
    Array {
        items: Box<WSchema>,
        element_id: Option<i32>,
        is_map: bool,
    },
    Union(Vec<WSchema>),
}

#[derive(Debug, Clone)]
struct WField {
    name: String,
    schema: WSchema,
    field_id: Option<i32>,
}

impl WSchema {
    /// `avro_schema_to_json`.
    fn to_json(&self, out: &mut String) {
        match self {
            WSchema::Null => out.push_str("\"null\""),
            WSchema::Boolean => out.push_str("{\"type\":\"boolean\"}"),
            WSchema::Float => out.push_str("{\"type\":\"float\"}"),
            WSchema::Double => out.push_str("{\"type\":\"double\"}"),
            WSchema::String => out.push_str("{\"type\":\"string\"}"),
            WSchema::Bytes => out.push_str("{\"type\":\"bytes\"}"),
            WSchema::Int(logical) => {
                out.push_str("{\"type\":\"int\"");
                if let Some(logical) = logical {
                    out.push_str(&format!(",\"logicalType\":\"{logical}\""));
                }
                out.push('}');
            }
            WSchema::Long(logical, utc) => {
                out.push_str("{\"type\":\"long\"");
                if let Some(logical) = logical {
                    out.push_str(&format!(",\"logicalType\":\"{logical}\""));
                }
                if let Some(utc) = utc {
                    out.push_str(&format!(",\"adjust-to-utc\":{utc}"));
                }
                out.push('}');
            }
            WSchema::Fixed {
                name,
                size,
                logical,
                precision_scale,
            } => {
                out.push_str(&format!(
                    "{{\"type\":\"fixed\",\"name\":\"{name}\",\"size\":{size},\"logicalType\":\"{logical}\""
                ));
                if let Some((precision, scale)) = precision_scale {
                    out.push_str(&format!(",\"precision\":{precision},\"scale\":{scale}"));
                }
                out.push('}');
            }
            WSchema::Record { name, fields } => {
                out.push_str(&format!("{{\"type\":\"record\",\"name\":\"{name}\",\"fields\":["));
                for (i, field) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!("{{\"name\":\"{}\",\"type\":", field.name));
                    field.schema.to_json(out);
                    if let Some(id) = field.field_id {
                        out.push_str(&format!(",\"field-id\":{id}"));
                    }
                    out.push('}');
                }
                out.push_str("]}");
            }
            WSchema::Array {
                items,
                element_id,
                is_map,
            } => {
                out.push_str("{\"type\":\"array\"");
                if let Some(id) = element_id {
                    out.push_str(&format!(",\"element-id\":{id}"));
                }
                if *is_map {
                    out.push_str(",\"logicalType\": \"map\"");
                }
                out.push_str(",\"items\":");
                items.to_json(out);
                out.push('}');
            }
            WSchema::Union(branches) => {
                out.push('[');
                for (i, branch) in branches.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    branch.to_json(out);
                }
                out.push(']');
            }
        }
    }
}

/// `ConvertTypeToAvro`: the Avro type name of a SQL type, or the error of one without.
fn avro_type_name(ty: &LogicalType) -> Result<&'static str> {
    use LogicalTypeId as T;
    Ok(match ty.id() {
        T::Varchar => "string",
        T::Blob => "bytes",
        T::Integer | T::Date => "int",
        T::BigInt | T::Time | T::Timestamp | T::TimestampNs | T::TimestampMs | T::TimestampTz | T::TimestampTzNs => {
            "long"
        }
        T::Float => "float",
        T::Double => "double",
        T::Boolean => "boolean",
        T::SqlNull => "null",
        T::Struct => "record",
        T::Uuid | T::Decimal => "fixed",
        T::List | T::Map => "array",
        _ => {
            return Err(Error::not_implemented(format!(
                "Can't convert logical type '{ty}' to Avro type"
            )));
        }
    })
}

/// `MinBytesRequiredForDecimal`.
fn decimal_bytes(precision: u8) -> usize {
    const BITS_REQUIRED: [u32; 39] = [
        0, 4, 7, 10, 14, 17, 20, 24, 27, 30, 34, 37, 40, 44, 47, 50, 54, 57, 60, 64, 67, 70, 74, 77, 80, 84, 87, 90,
        94, 97, 100, 103, 107, 110, 113, 117, 120, 123, 127,
    ];
    BITS_REQUIRED[usize::from(precision.min(38))].div_ceil(8) as usize
}

/// `JSONSchemaGenerator`: the schema of the file, from the columns and the options.
struct SchemaGenerator<'a> {
    names: &'a [String],
    types: &'a [LogicalType],
    sanitize_field_names: bool,
    root_name: String,
    field_ids: ChildFieldIds,
    generated_name_id: usize,
    named_schemas: HashSet<String>,
    /// the first field name avro-c would refuse, which fails once the whole schema is generated
    invalid_identifier: bool,
}

impl SchemaGenerator<'_> {
    fn parse_field_ids(&mut self, options: &mut CopyOptions) -> Result<()> {
        if let Some(value) = options.find_with_value("FIELD_IDS")? {
            self.field_ids = parse_field_ids(&value, self.names, self.types)?;
        }
        Ok(())
    }

    fn parse_root_name(&mut self, options: &mut CopyOptions) -> Result<()> {
        let Some(value) = options.find_with_value("ROOT_NAME")? else {
            return Ok(());
        };
        if value.logical_type().id() != LogicalTypeId::Varchar {
            return Err(invalid(
                "'ROOT_NAME' is expected to be provided as VARCHAR, this is used for the name of the top level 'record'",
            ));
        }
        self.root_name = value.try_to_string()?;
        Ok(())
    }

    fn parse_sanitize_field_names(&mut self, options: &mut CopyOptions) -> Result<()> {
        let Some(value) = options.find("SANITIZE_FIELD_NAMES") else {
            return Ok(());
        };
        self.sanitize_field_names = match value {
            // given without a value, it reads as true
            None => true,
            Some(value) => match value.data() {
                ValueData::Bool(b) if value.logical_type().id() == LogicalTypeId::Boolean => *b,
                _ => return Err(invalid("SANITIZE_FIELD_NAMES requires a non-NULL BOOLEAN value")),
            },
        };
        Ok(())
    }

    fn generate(&mut self) -> Result<WSchema> {
        let root_name = self.root_name.clone();
        self.verify_avro_name(&root_name)?;
        self.verify_unique(&root_name)?;
        let mut field_names = HashMap::new();
        let mut fields = Vec::with_capacity(self.names.len());
        let field_ids = std::mem::take(&mut self.field_ids);
        for (name, ty) in self.names.iter().zip(self.types) {
            fields.push(self.struct_field(name, ty, field_ids.find(name), &mut field_names)?);
        }
        Ok(WSchema::Record {
            name: root_name,
            fields,
        })
    }

    fn verify_avro_name(&self, name: &str) -> Result<()> {
        // an empty name has no character that fails the check
        if !name.is_empty() && !is_avro_id(name) {
            return Err(invalid(format!(
                "'{name}' is not a valid Avro identifier\nThe identifier has to match the regex: [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        Ok(())
    }

    fn verify_unique(&mut self, name: &str) -> Result<()> {
        if !self.named_schemas.insert(name.to_string()) {
            return Err(binder(format!(
                "Avro schema by the name of '{name}' already exists, names of 'record', 'enum' and 'fixed' types \
                 have to be distinct"
            )));
        }
        Ok(())
    }

    fn generate_schema_name(&mut self, base: &str) -> Result<String> {
        let name = format!("{base}{}", self.generated_name_id);
        self.generated_name_id += 1;
        self.verify_avro_name(&name)?;
        self.verify_unique(&name)?;
        Ok(name)
    }

    /// `MakeNullable`: a union with null, unless the type is null already.
    fn make_nullable(schema: WSchema) -> WSchema {
        match schema {
            WSchema::Null => WSchema::Null,
            other => WSchema::Union(vec![WSchema::Null, other]),
        }
    }

    /// `CreateJSONType`.
    fn create_type(
        &mut self,
        ty: &LogicalType,
        field_id: Option<&FieldId>,
        preset_name: Option<&str>,
    ) -> Result<WSchema> {
        use LogicalTypeId as T;
        let type_name = avro_type_name(ty)?;
        let schema = match ty.id() {
            T::Struct => {
                let mut fields = Vec::new();
                let mut field_names = HashMap::new();
                for (child_name, child_type) in ty.struct_children() {
                    if child_name == EMPTY_STRUCT_MARKER {
                        continue;
                    }
                    let child_id = field_id.and_then(|f| f.children.find(child_name));
                    fields.push(self.struct_field(child_name, child_type, child_id, &mut field_names)?);
                }
                // named after its fields are made, as the extension names them
                let name = self.schema_name(type_name, preset_name)?;
                return Ok(WSchema::Record { name, fields });
            }
            T::List => {
                let child = ty.child_type().expect("LIST child");
                let element_id = field_id.and_then(|f| f.children.find("list"));
                let mut items = if child.id() == T::Struct
                    && let Some(element) = element_id
                {
                    let name = format!("r{}", element.get()?);
                    self.create_type(child, element_id, Some(&name))?
                } else {
                    self.create_type(child, element_id, None)?
                };
                if element_id.is_none_or(|e| e.nullable) {
                    items = Self::make_nullable(items);
                }
                WSchema::Array {
                    items: Box::new(items),
                    element_id: element_id.map(FieldId::get).transpose()?,
                    is_map: false,
                }
            }
            T::Map => {
                let entry = ty.child_type().expect("MAP child");
                let key_value = LogicalType::struct_type(vec![
                    ("key".to_string(), entry.struct_children()[0].1.clone()),
                    ("value".to_string(), entry.struct_children()[1].1.clone()),
                ]);
                let ids = field_id.and_then(|f| Some((f.children.find("key")?, f.children.find("value")?)));
                let items = match ids {
                    Some((key, value)) => {
                        let name = format!("k{}_v{}", key.get()?, value.get()?);
                        self.create_type(&key_value, field_id, Some(&name))?
                    }
                    None => self.create_type(&key_value, field_id, None)?,
                };
                WSchema::Array {
                    items: Box::new(items),
                    element_id: None,
                    is_map: true,
                }
            }
            T::Date => WSchema::Int(Some("date")),
            T::Time => WSchema::Long(Some("time-micros"), None),
            T::Timestamp | T::TimestampMs => WSchema::Long(Some("timestamp-micros"), None),
            T::TimestampTz => WSchema::Long(Some("timestamp-micros"), Some(true)),
            T::TimestampNs => WSchema::Long(Some("timestamp-nanos"), None),
            T::TimestampTzNs => WSchema::Long(Some("timestamp-nanos"), Some(true)),
            T::Decimal => {
                let (width, scale) = ty.decimal_properties().expect("DECIMAL has a width");
                WSchema::Fixed {
                    name: self.schema_name(type_name, preset_name)?,
                    size: decimal_bytes(width),
                    logical: "decimal",
                    precision_scale: Some((width, scale)),
                }
            }
            T::Uuid => WSchema::Fixed {
                name: self.schema_name(type_name, preset_name)?,
                size: 16,
                logical: "uuid",
                precision_scale: None,
            },
            T::Varchar => WSchema::String,
            T::Blob => WSchema::Bytes,
            T::Integer => WSchema::Int(None),
            T::BigInt => WSchema::Long(None, None),
            T::Float => WSchema::Float,
            T::Double => WSchema::Double,
            T::Boolean => WSchema::Boolean,
            T::SqlNull => WSchema::Null,
            _ => unreachable!("avro_type_name refused {ty}"),
        };
        Ok(schema)
    }

    /// The name of a record or fixed: the one it is given, or one made up from its kind.
    fn schema_name(&mut self, type_name: &str, preset: Option<&str>) -> Result<String> {
        match preset {
            Some(name) => {
                self.verify_avro_name(name)?;
                self.verify_unique(name)?;
                Ok(name.to_string())
            }
            None => self.generate_schema_name(type_name),
        }
    }

    /// `SanitizeFieldName`: Iceberg's escaping of what Avro names do not allow.
    fn sanitize_field_name(&self, name: &str, field_names: &mut HashMap<String, String>) -> Result<String> {
        if !self.sanitize_field_names {
            return Ok(name.to_string());
        }
        if name.is_empty() {
            return Err(invalid("Cannot sanitize an empty Avro field name"));
        }
        let mut result = String::with_capacity(name.len());
        for (i, c) in name.bytes().enumerate() {
            let digit = c.is_ascii_digit();
            if c.is_ascii_alphabetic() || c == b'_' || (i > 0 && digit) {
                result.push(c as char);
            } else if digit {
                result.push('_');
                result.push(c as char);
            } else {
                result.push_str(&format!("_x{c:X}"));
            }
        }
        if let Some(previous) = field_names.get(&result) {
            return Err(binder(format!(
                "SANITIZE_FIELD_NAMES maps both '{previous}' and '{name}' to '{result}' in the same Avro record"
            )));
        }
        field_names.insert(result.clone(), name.to_string());
        Ok(result)
    }

    /// `CreateStructField`.
    fn struct_field(
        &mut self,
        name: &str,
        ty: &LogicalType,
        field_id: Option<&FieldId>,
        field_names: &mut HashMap<String, String>,
    ) -> Result<WField> {
        let output_name = self.sanitize_field_name(name, field_names)?;
        let schema_name = match field_id {
            Some(id) if ty.id() == LogicalTypeId::Struct => format!("r{}", id.get()?),
            _ => output_name.clone(),
        };
        let mut schema = self.create_type(ty, field_id, Some(&schema_name))?;
        if field_id.is_none_or(|f| f.nullable) {
            schema = Self::make_nullable(schema);
        }
        if !is_avro_id(&output_name) {
            self.invalid_identifier = true;
        }
        Ok(WField {
            name: output_name,
            schema,
            field_id: field_id.map(FieldId::get).transpose()?,
        })
    }
}

/// `CreateJSONMetadata`: METADATA, a STRUCT of key-value strings.
fn parse_metadata(options: &mut CopyOptions) -> Result<Vec<(String, String)>> {
    let Some(value) = options.find_with_value("METADATA")? else {
        return Ok(Vec::new());
    };
    let (LogicalTypeId::Struct, ValueData::Struct(children)) = (value.logical_type().id(), value.data()) else {
        return Err(invalid(
            "'METADATA' is expected to be provided as a STRUCT of key-value string metadata",
        ));
    };
    let mut result: Vec<(String, String)> = Vec::new();
    for ((key, _), child) in value.logical_type().struct_children().iter().zip(children) {
        let text = child.try_to_string()?;
        // a key given twice keeps its last value, in the place of its first (`json_object_set_new`)
        match result.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = text,
            None => result.push((key.clone(), text)),
        }
    }
    Ok(result)
}

/// `ParseCodec`: the lowercase codec name; none when not given.
fn parse_codec(options: &mut CopyOptions) -> Result<Option<String>> {
    let Some(value) = options.find_with_value("CODEC")? else {
        return Ok(None);
    };
    if value.logical_type().id() != LogicalTypeId::Varchar || value.is_null() {
        return Err(invalid(
            "'CODEC' is expected to be provided as VARCHAR (e.g. 'deflate', 'null')",
        ));
    }
    Ok(Some(value.try_to_string()?.to_lowercase()))
}

//===--------------------------------------------------------------------===//
// Bind
//===--------------------------------------------------------------------===//

/// `WriteAvroBindData`.
pub struct WriteAvroBound {
    types: Vec<LogicalType>,
    schema: WSchema,
    schema_json: String,
    metadata: Vec<(String, String)>,
    codec: Option<String>,
}

/// The copy function's COPY TO.
pub struct WriteAvro;

impl CopyToUdf for WriteAvro {
    fn bind(&self, input: CopyToBindInput) -> Result<Arc<dyn CopyToBound>> {
        Ok(Arc::new(WriteAvroBound::new(input.names, input.types, input.options)?))
    }
}

impl WriteAvroBound {
    /// Binds a write of columns `names` of `types` with COPY options `options` (each with its values; none for an
    /// option given bare).
    pub fn new(names: Vec<String>, types: Vec<LogicalType>, options: Vec<(String, Vec<Value>)>) -> Result<Self> {
        let mut options = CopyOptions::new(options);
        let metadata = parse_metadata(&mut options)?;
        let mut generator = SchemaGenerator {
            names: &names,
            types: &types,
            sanitize_field_names: false,
            root_name: "root".to_string(),
            field_ids: ChildFieldIds::default(),
            generated_name_id: 0,
            named_schemas: HashSet::new(),
            invalid_identifier: false,
        };
        generator.parse_field_ids(&mut options)?;
        generator.parse_root_name(&mut options)?;
        generator.parse_sanitize_field_names(&mut options)?;
        let schema = generator.generate()?;
        let invalid_identifier = generator.invalid_identifier;
        let codec = parse_codec(&mut options)?;
        options.verify_all_recognized()?;
        // what avro-c refuses when it parses the schema
        if invalid_identifier {
            return Err(invalid("Invalid Avro identifier"));
        }
        let mut schema_json = String::new();
        schema.to_json(&mut schema_json);
        Ok(Self {
            types,
            schema,
            schema_json,
            metadata,
            codec,
        })
    }

    /// The schema the file is written with, as its header holds it.
    pub fn schema_json(&self) -> &str {
        &self.schema_json
    }
}

impl CopyToBound for WriteAvroBound {
    fn initialize(&self, path: &str) -> Result<Box<dyn CopyToSink>> {
        let codec = match &self.codec {
            Some(name) => Codec::from_name(name)?,
            None => Codec::Null,
        };
        let WSchema::Record { fields, .. } = &self.schema else {
            return Err(internal("the root of an Avro schema is a record"));
        };
        let encoders = fields
            .iter()
            .zip(&self.types)
            .map(|(field, ty)| Encoder::new(&field.schema, ty))
            .collect::<Result<Vec<_>>>()?;
        let sync = container::new_sync_marker();
        let mut file = OutputFile::create(path)?;
        let mut sink = WriteAvroSink {
            path: path.to_string(),
            file: None,
            codec,
            sync,
            encoders,
            rows: Vec::new(),
            row_count: 0,
        };
        let header = container::header(&self.schema_json, codec, &self.metadata, &sync);
        if let Err(error) = file.write_all(&header) {
            drop(file);
            sink.remove_file();
            return Err(write_failed(&sink.path, error));
        }
        sink.file = Some(file);
        Ok(Box::new(sink))
    }
}

fn write_failed(path: &str, error: std::io::Error) -> Error {
    pintaildb_core::execution::file_system::write_error(error, |e| {
        container::io_error(format!("Could not write file \"{path}\": {e}"))
    })
}

//===--------------------------------------------------------------------===//
// Encoding
//===--------------------------------------------------------------------===//

#[derive(Debug)]
enum Kind {
    /// a `null` schema: nothing is written
    Null,
    Boolean,
    Int,
    Long,
    Float,
    Double,
    Str,
    Uuid,
    Decimal(usize),
    Struct(Vec<(usize, Encoder)>),
    List(Box<Encoder>),
}

/// Writes the values of a column (`AvroColumnWriter`), from a flat copy of its vector.
#[derive(Debug)]
struct Encoder {
    kind: Kind,
    /// the schema is a union with null first
    nullable: bool,
    type_name: String,
    vector: Option<Vector>,
}

impl Encoder {
    fn new(schema: &WSchema, ty: &LogicalType) -> Result<Encoder> {
        let (nullable, schema) = match schema {
            WSchema::Union(branches) => (true, &branches[1]),
            other => (false, other),
        };
        use LogicalTypeId as T;
        let kind = match ty.id() {
            T::SqlNull => Kind::Null,
            T::Boolean => Kind::Boolean,
            T::Integer | T::Date => Kind::Int,
            T::BigInt
            | T::Time
            | T::Timestamp
            | T::TimestampMs
            | T::TimestampNs
            | T::TimestampTz
            | T::TimestampTzNs => Kind::Long,
            T::Float => Kind::Float,
            T::Double => Kind::Double,
            T::Varchar | T::Blob => Kind::Str,
            T::Uuid => Kind::Uuid,
            T::Decimal => Kind::Decimal(decimal_bytes(ty.decimal_properties().expect("width").0)),
            T::Struct => {
                let WSchema::Record { fields, .. } = schema else {
                    return Err(internal("STRUCT written as a record"));
                };
                let mut children = Vec::new();
                let mut fields = fields.iter();
                for (index, (name, child)) in ty.struct_children().iter().enumerate() {
                    if name == EMPTY_STRUCT_MARKER {
                        continue;
                    }
                    let field = fields.next().ok_or_else(|| internal("record field per STRUCT child"))?;
                    children.push((index, Encoder::new(&field.schema, child)?));
                }
                Kind::Struct(children)
            }
            T::List | T::Map => {
                let WSchema::Array { items, .. } = schema else {
                    return Err(internal("LIST written as an array"));
                };
                Kind::List(Box::new(Encoder::new(items, ty.child_type().expect("child"))?))
            }
            _ => {
                return Err(Error::not_implemented(format!(
                    "PopulateValue not implemented for type {ty}"
                )));
            }
        };
        Ok(Encoder {
            kind,
            nullable,
            type_name: ty.to_string(),
            vector: None,
        })
    }

    /// `Prepare`: a flat copy of the vector, and of its children.
    fn prepare(&mut self, vector: &Vector, count: usize) {
        let mut flat = vector.clone();
        flat.flatten(count);
        match &mut self.kind {
            Kind::Struct(children) => {
                for (index, child) in children {
                    child.prepare(&flat.struct_children()[*index], count);
                }
            }
            Kind::List(child) => {
                let size = flat.list_size();
                child.prepare(flat.list_child(), size);
            }
            _ => {}
        }
        self.vector = Some(flat);
    }

    fn data<T: NativeType>(&self, row: usize) -> T {
        self.vector.as_ref().expect("prepared").data::<T>()[row]
    }

    /// `Write`: the value at `row`, in the union with null when the field is nullable.
    fn encode(&self, out: &mut Vec<u8>, row: usize) -> Result<()> {
        let vector = self.vector.as_ref().expect("prepared");
        if matches!(self.kind, Kind::Null) {
            return Ok(());
        }
        if !vector.is_valid(row) {
            if !self.nullable {
                return Err(invalid(format!(
                    "Cannot insert NULL to non-nullable field of type {}",
                    self.type_name
                )));
            }
            write_long(out, 0);
            return Ok(());
        }
        if self.nullable {
            write_long(out, 1);
        }
        match &self.kind {
            Kind::Null => {}
            Kind::Boolean => out.push(u8::from(self.data::<bool>(row))),
            Kind::Int => write_long(out, i64::from(self.data::<i32>(row))),
            Kind::Long => write_long(out, self.data::<i64>(row)),
            Kind::Float => out.extend_from_slice(&self.data::<f32>(row).to_le_bytes()),
            Kind::Double => out.extend_from_slice(&self.data::<f64>(row).to_le_bytes()),
            Kind::Str => container::write_bytes(out, vector.str_at(row).unwrap_or_default()),
            Kind::Uuid => {
                let stored = self.data::<i128>(row) as u128 ^ (1u128 << 127);
                out.extend_from_slice(&stored.to_be_bytes());
            }
            Kind::Decimal(size) => {
                let value: i128 = match vector.logical_type().physical_type().size() {
                    2 => self.data::<i16>(row).into(),
                    4 => self.data::<i32>(row).into(),
                    8 => self.data::<i64>(row).into(),
                    _ => self.data::<i128>(row),
                };
                out.extend_from_slice(&value.to_be_bytes()[16 - size..]);
            }
            Kind::Struct(children) => {
                for (_, child) in children {
                    child.encode(out, row)?;
                }
            }
            Kind::List(child) => {
                let entry: ListEntry = self.data(row);
                if entry.length > 0 {
                    write_long(out, entry.length as i64);
                    for i in 0..entry.length {
                        child.encode(out, (entry.offset + i) as usize)?;
                    }
                }
                write_long(out, 0);
            }
        }
        Ok(())
    }
}

/// `WriteAvroGlobalState`: the file being written.
struct WriteAvroSink {
    path: String,
    file: Option<OutputFile>,
    codec: Codec,
    sync: [u8; SYNC_SIZE],
    encoders: Vec<Encoder>,
    rows: Vec<u8>,
    row_count: u64,
}

impl WriteAvroSink {
    /// A failed COPY leaves no file behind.
    fn remove_file(&mut self) {
        self.file = None;
        if !pintaildb_common::file_system::is_remote(&self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn write_chunk(&mut self, chunk: &DataChunk) -> Result<()> {
        let count = chunk.len();
        if count == 0 {
            return Ok(());
        }
        for (encoder, column) in self.encoders.iter_mut().zip(chunk.columns()) {
            encoder.prepare(column, count);
        }
        self.rows.clear();
        for row in 0..count {
            for encoder in &self.encoders {
                encoder.encode(&mut self.rows, row)?;
            }
        }
        let block = container::block(count, &self.rows, self.codec, &self.sync)?;
        let file = self.file.as_mut().ok_or_else(|| internal("the Avro file is closed"))?;
        file.write_all(&block).map_err(|e| write_failed(&self.path, e))?;
        self.row_count += count as u64;
        Ok(())
    }
}

impl CopyToSink for WriteAvroSink {
    fn sink(&mut self, chunk: &DataChunk) -> Result<()> {
        let result = self.write_chunk(chunk);
        if result.is_err() {
            self.remove_file();
        }
        result
    }

    fn finalize(&mut self) -> Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        let result = file
            .flush()
            .map_err(|e| write_failed(&self.path, e))
            .and_then(|()| file.finish());
        if result.is_err() {
            self.remove_file();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema_of(names: &[&str], types: Vec<LogicalType>, options: Vec<(String, Vec<Value>)>) -> Result<String> {
        let names = names.iter().map(|s| s.to_string()).collect();
        Ok(WriteAvroBound::new(names, types, options)?.schema_json)
    }

    #[test]
    fn schema_text_is_avro_c_s() {
        assert_eq!(
            schema_of(&["a"], vec![LogicalType::INTEGER], vec![]).unwrap(),
            r#"{"type":"record","name":"root","fields":[{"name":"a","type":["null",{"type":"int"}]}]}"#
        );
        let list_of_struct = LogicalType::list(LogicalType::struct_type(vec![("x".into(), LogicalType::DATE)]));
        assert_eq!(
            schema_of(&["l"], vec![list_of_struct], vec![]).unwrap(),
            r#"{"type":"record","name":"root","fields":[{"name":"l","type":["null",{"type":"array","items":["null",{"type":"record","name":"record0","fields":[{"name":"x","type":["null",{"type":"int","logicalType":"date"}]}]}]}]}]}"#
        );
    }

    #[test]
    fn identifiers() {
        let error = schema_of(&["a b"], vec![LogicalType::INTEGER], vec![]).unwrap_err();
        assert_eq!(error.message, "Invalid Avro identifier");
        let sanitized = schema_of(
            &["a b", "1col", "é"],
            vec![LogicalType::INTEGER; 3],
            vec![("sanitize_field_names".into(), vec![])],
        )
        .unwrap();
        assert!(
            sanitized.contains("\"a_x20b\"") && sanitized.contains("\"_1col\"") && sanitized.contains("\"_xC3_xA9\"")
        );
    }

    #[test]
    fn decimal_sizes() {
        assert_eq!(decimal_bytes(1), 1);
        assert_eq!(decimal_bytes(9), 4);
        assert_eq!(decimal_bytes(18), 8);
        assert_eq!(decimal_bytes(38), 16);
    }
}
