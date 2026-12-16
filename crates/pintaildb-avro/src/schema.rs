//! Avro schemas, parsed from the JSON a container file stores under `avro.schema`.
//!
//! The extension parses schemas with its fork of avro-c (`third_party/avro-c`), which also reads the attributes
//! Iceberg adds: `field-id` on record fields, `element-id` on arrays, `key-id`/`value-id` on maps, `adjust-to-utc`
//! on timestamps, and arrays of key/value records with `"logicalType": "map"`. This is the same reading, in Rust.

use std::collections::HashMap;

use pintaildb_common::json::Json;
use pintaildb_common::{Error, ErrorKind, Result};

/// The `logicalType` of a schema, with its parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct Logical {
    pub name: String,
    /// `precision` and `scale` of a decimal
    pub precision: i64,
    pub scale: i64,
    /// `adjust-to-utc` of a timestamp: `None` when the schema does not say
    pub adjust_to_utc: Option<bool>,
}

/// A field of a record.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub schema: Schema,
    /// `field-id`
    pub field_id: Option<i32>,
}

/// An Avro schema. Named types that a schema uses more than once are copied where they are used; a named type used
/// inside itself is [`Schema::Recursive`].
#[derive(Debug, Clone, PartialEq)]
pub enum Schema {
    Null,
    Boolean,
    Int(Option<Logical>),
    Long(Option<Logical>),
    Float(Option<Logical>),
    Double(Option<Logical>),
    Bytes(Option<Logical>),
    String(Option<Logical>),
    Fixed {
        name: String,
        size: usize,
        logical: Option<Logical>,
    },
    Enum {
        name: String,
        symbols: Vec<String>,
    },
    Record {
        name: String,
        fields: Vec<Field>,
    },
    Array {
        items: Box<Schema>,
        /// `element-id`
        element_id: Option<i32>,
        /// `"logicalType": "map"`: an array of key/value records that is a map
        is_map: bool,
    },
    Map {
        values: Box<Schema>,
        key_id: Option<i32>,
        value_id: Option<i32>,
    },
    Union(Vec<Schema>),
    /// a reference to the named type of this name from inside its own definition
    Recursive(String),
}

impl Schema {
    /// `avro_schema_name`: the name of a record, enum or fixed (without its namespace).
    pub fn name(&self) -> Option<&str> {
        match self {
            Schema::Fixed { name, .. } | Schema::Enum { name, .. } | Schema::Record { name, .. } => Some(name),
            _ => None,
        }
    }

    /// `avro_schema_type_name`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Schema::Null => "null",
            Schema::Boolean => "boolean",
            Schema::Int(_) => "int",
            Schema::Long(_) => "long",
            Schema::Float(_) => "float",
            Schema::Double(_) => "double",
            Schema::Bytes(_) => "bytes",
            Schema::String(_) => "string",
            Schema::Fixed { .. } => "fixed",
            Schema::Enum { .. } => "enum",
            Schema::Record { .. } => "record",
            Schema::Array { .. } => "array",
            Schema::Map { .. } => "map",
            Schema::Union(_) => "union",
            Schema::Recursive(_) => "link",
        }
    }

    /// `avro_schema_logical_type`, of the types that can have one.
    pub fn logical(&self) -> Option<&Logical> {
        match self {
            Schema::Int(l)
            | Schema::Long(l)
            | Schema::Float(l)
            | Schema::Double(l)
            | Schema::Bytes(l)
            | Schema::String(l)
            | Schema::Fixed { logical: l, .. } => l.as_ref(),
            _ => None,
        }
    }

    /// Parses the JSON text of a schema (`avro_schema_from_json_length`).
    pub fn parse(text: &str) -> Result<Schema> {
        let json = pintaildb_common::json::parse(text)
            .map_err(|error| invalid(format!("Error parsing JSON: {}", error.message)))?;
        Parser::default().parse(&json, "")
    }
}

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// `is_avro_id`: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_avro_id(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphabetic() || c == b'_' || (i > 0 && c.is_ascii_digit()))
}

#[derive(Default)]
struct Parser {
    /// the named types defined so far, by full name and by name
    named: HashMap<String, Schema>,
    /// the named types being defined, by full name
    defining: Vec<String>,
}

fn object_get<'a>(object: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    object.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn json_int(json: &Json) -> Option<i64> {
    match json {
        Json::Int(i) => Some(*i),
        Json::UInt(u) => i64::try_from(*u).ok(),
        _ => None,
    }
}

fn json_str(json: &Json) -> Option<&str> {
    match json {
        Json::Str(s) => Some(s),
        _ => None,
    }
}

/// An `*-id` attribute; one that does not fit an INT32 is none.
fn id_attribute(object: &[(String, Json)], key: &str) -> Option<i32> {
    object_get(object, key)
        .and_then(json_int)
        .and_then(|i| i32::try_from(i).ok())
}

impl Parser {
    fn parse(&mut self, json: &Json, namespace: &str) -> Result<Schema> {
        match json {
            Json::Str(name) => self.named_or_primitive(name, namespace, None),
            Json::Array(branches) => {
                let mut result = Vec::with_capacity(branches.len());
                for branch in branches {
                    result.push(self.parse(branch, namespace)?);
                }
                Ok(Schema::Union(result))
            }
            Json::Object(object) => self.parse_object(object, namespace),
            _ => Err(invalid("Invalid schema: expected a string, array or object")),
        }
    }

    fn logical(object: &[(String, Json)]) -> Option<Logical> {
        let name = object_get(object, "logicalType").and_then(json_str)?;
        Some(Logical {
            name: name.to_string(),
            precision: object_get(object, "precision").and_then(json_int).unwrap_or(0),
            scale: object_get(object, "scale").and_then(json_int).unwrap_or(0),
            adjust_to_utc: match object_get(object, "adjust-to-utc") {
                Some(Json::Bool(b)) => Some(*b),
                _ => None,
            },
        })
    }

    fn named_or_primitive(&mut self, name: &str, namespace: &str, logical: Option<Logical>) -> Result<Schema> {
        Ok(match name {
            "null" => Schema::Null,
            "boolean" => Schema::Boolean,
            "int" => Schema::Int(logical),
            "long" => Schema::Long(logical),
            "float" => Schema::Float(logical),
            "double" => Schema::Double(logical),
            "bytes" => Schema::Bytes(logical),
            "string" => Schema::String(logical),
            _ => {
                let full = full_name(name, namespace);
                if self.defining.contains(&full) {
                    return Ok(Schema::Recursive(short_name(name).to_string()));
                }
                match self.named.get(&full).or_else(|| self.named.get(name)) {
                    Some(schema) => schema.clone(),
                    None => return Err(invalid(format!("Unknown type name: {name}"))),
                }
            }
        })
    }

    fn name_of(object: &[(String, Json)], namespace: &str) -> Result<(String, String, String)> {
        let name = object_get(object, "name")
            .and_then(json_str)
            .ok_or_else(|| invalid("Named type has no name"))?;
        let namespace = match object_get(object, "namespace").and_then(json_str) {
            Some(ns) => ns.to_string(),
            None => namespace.to_string(),
        };
        let full = full_name(name, &namespace);
        // the namespace of the types inside: that of the full name
        let inner = match full.rfind('.') {
            Some(dot) => full[..dot].to_string(),
            None => String::new(),
        };
        Ok((short_name(name).to_string(), full, inner))
    }

    fn define(&mut self, full: &str, short: &str, schema: &Schema) {
        self.named.insert(full.to_string(), schema.clone());
        self.named.entry(short.to_string()).or_insert_with(|| schema.clone());
    }

    fn parse_object(&mut self, object: &[(String, Json)], namespace: &str) -> Result<Schema> {
        let ty = object_get(object, "type").ok_or_else(|| invalid("Schema has no type"))?;
        let type_name = match ty {
            Json::Str(name) => name.as_str(),
            // `{"type": {...}}` or `{"type": [...]}`: the schema inside
            other => return self.parse(other, namespace),
        };
        match type_name {
            "record" | "error" => {
                let (short, full, inner) = Self::name_of(object, namespace)?;
                let Some(Json::Array(fields_json)) = object_get(object, "fields") else {
                    return Err(invalid("Record has no fields"));
                };
                self.defining.push(full.clone());
                let mut fields = Vec::with_capacity(fields_json.len());
                for field in fields_json {
                    let Json::Object(field) = field else {
                        return Err(invalid("Record field is not an object"));
                    };
                    let name = object_get(field, "name").and_then(json_str).unwrap_or_default();
                    let field_type = object_get(field, "type").ok_or_else(|| invalid("Record field has no type"))?;
                    let schema = self.parse(field_type, &inner)?;
                    fields.push(Field {
                        name: name.to_string(),
                        schema,
                        field_id: id_attribute(field, "field-id"),
                    });
                }
                self.defining.pop();
                let schema = Schema::Record {
                    name: short.clone(),
                    fields,
                };
                self.define(&full, &short, &schema);
                Ok(schema)
            }
            "enum" => {
                let (short, full, _) = Self::name_of(object, namespace)?;
                let Some(Json::Array(symbols)) = object_get(object, "symbols") else {
                    return Err(invalid("Enum has no symbols"));
                };
                let symbols = symbols
                    .iter()
                    .map(|s| {
                        json_str(s)
                            .map(str::to_string)
                            .ok_or_else(|| invalid("Enum symbol is not a string"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let schema = Schema::Enum {
                    name: short.clone(),
                    symbols,
                };
                self.define(&full, &short, &schema);
                Ok(schema)
            }
            "fixed" => {
                let (short, full, _) = Self::name_of(object, namespace)?;
                let size = object_get(object, "size")
                    .and_then(json_int)
                    .and_then(|s| usize::try_from(s).ok())
                    .ok_or_else(|| invalid("Fixed type has no size"))?;
                let schema = Schema::Fixed {
                    name: short.clone(),
                    size,
                    logical: Self::logical(object),
                };
                self.define(&full, &short, &schema);
                Ok(schema)
            }
            "array" => {
                let items = object_get(object, "items").ok_or_else(|| invalid("Array has no items"))?;
                let items = self.parse(items, namespace)?;
                let is_map = object_get(object, "logicalType").and_then(json_str) == Some("map");
                Ok(Schema::Array {
                    items: Box::new(items),
                    element_id: id_attribute(object, "element-id"),
                    is_map,
                })
            }
            "map" => {
                let values = object_get(object, "values").ok_or_else(|| invalid("Map has no values"))?;
                let values = self.parse(values, namespace)?;
                Ok(Schema::Map {
                    values: Box::new(values),
                    key_id: id_attribute(object, "key-id"),
                    value_id: id_attribute(object, "value-id"),
                })
            }
            name => self.named_or_primitive(name, namespace, Self::logical(object)),
        }
    }
}

fn full_name(name: &str, namespace: &str) -> String {
    if name.contains('.') || namespace.is_empty() {
        name.to_string()
    } else {
        format!("{namespace}.{name}")
    }
}

fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_records_unions_and_references() {
        let schema = Schema::parse(
            r#"{"type":"record","name":"r","namespace":"ns","fields":[
                {"name":"a","type":["null","int"],"field-id":3},
                {"name":"v","type":{"type":"record","name":"V","fields":[{"name":"x","type":"long"}]}},
                {"name":"w","type":"ns.V"},
                {"name":"m","type":{"type":"array","logicalType":"map","items":{"type":"record","name":"kv",
                    "fields":[{"name":"key","type":"int"},{"name":"value","type":"string"}]}}}
            ]}"#,
        )
        .unwrap();
        let Schema::Record { name, fields } = schema else {
            panic!()
        };
        assert_eq!(name, "r");
        assert_eq!(fields[0].field_id, Some(3));
        assert_eq!(fields[1].schema, fields[2].schema);
        assert!(matches!(fields[3].schema, Schema::Array { is_map: true, .. }));
    }

    #[test]
    fn recursion_is_marked() {
        let schema = Schema::parse(
            r#"{"type":"record","name":"LongList","fields":[{"name":"value","type":"long"},
                {"name":"next","type":["null","LongList"]}]}"#,
        )
        .unwrap();
        let Schema::Record { fields, .. } = schema else {
            panic!()
        };
        assert_eq!(
            fields[1].schema,
            Schema::Union(vec![Schema::Null, Schema::Recursive("LongList".into())])
        );
    }
}
