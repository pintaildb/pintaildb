// Ported from the C++ baseline's avro extension @ 4d95356, src/avro_type.cpp (`TransformSchema`, `TransformAvroType`).

//! The SQL columns an Avro schema is read as, and how each value of it is decoded.

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::{Error, ErrorKind, Result};

use crate::schema::{Logical, Schema, invalid};

/// A schema node with what it is read as (`AvroType`). Unlike the extension, the physical Avro encoding is kept
/// next to the SQL type, as values are decoded straight from their bytes.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    /// `null`, or a record without fields: no bytes, always NULL
    Null,
    Boolean,
    Int,
    /// `date` on an int
    Date,
    /// `time-millis` on an int: TIME in microseconds
    TimeMillis,
    /// a long as it is: BIGINT, TIME (`time-micros`), the timestamps in micro- and nanoseconds
    Long(LogicalTypeId),
    /// `timestamp-millis` / `local-timestamp-millis` on a long: TIMESTAMP(_TZ) in microseconds
    LongMillis(LogicalTypeId),
    Float,
    Double,
    Bytes,
    String,
    /// a fixed read as a BLOB
    Fixed(usize),
    /// `uuid` on a fixed(16)
    Uuid,
    /// `decimal` on bytes (`None`) or a fixed of a size
    Decimal {
        width: u8,
        scale: u8,
        fixed: Option<usize>,
    },
    Enum(Vec<String>),
    /// a record with fields (name, node, field id)
    Record(Vec<(String, Node, Option<i32>)>),
    Array {
        items: Box<Node>,
        element_id: Option<i32>,
        /// an array of key/value records read as a MAP
        is_map: bool,
    },
    Map {
        values: Box<Node>,
        key_id: Option<i32>,
        value_id: Option<i32>,
    },
    /// the branches, and for each the member of the SQL UNION it is (`union_child_map`); `None` for a NULL branch
    Union {
        branches: Vec<Node>,
        members: Vec<Option<usize>>,
    },
}

impl Node {
    /// The SQL type id this node reads as (`AvroType::type_id`).
    pub fn type_id(&self) -> LogicalTypeId {
        use LogicalTypeId as T;
        match self {
            Node::Null => T::SqlNull,
            Node::Boolean => T::Boolean,
            Node::Int => T::Integer,
            Node::Date => T::Date,
            Node::TimeMillis => T::Time,
            Node::Long(id) | Node::LongMillis(id) => *id,
            Node::Float => T::Float,
            Node::Double => T::Double,
            Node::Bytes | Node::Fixed(_) => T::Blob,
            Node::String => T::Varchar,
            Node::Uuid => T::Uuid,
            Node::Decimal { .. } => T::Decimal,
            Node::Enum(_) => T::Enum,
            Node::Record(_) => T::Struct,
            Node::Array { is_map: false, .. } => T::List,
            Node::Array { is_map: true, .. } | Node::Map { .. } => T::Map,
            Node::Union { .. } => T::Union,
        }
    }

    /// The members of a union that are not NULL (`NonNullUnionChildCount`).
    pub fn non_null_members(&self) -> usize {
        match self {
            Node::Union { members, .. } => members.iter().flatten().count(),
            _ => 0,
        }
    }
}

/// A column, or a field inside one, as SQL sees it (`AvroColumn`): its children mirror the layout of its vector.
#[derive(Debug, Clone, PartialEq)]
pub struct AvroColumn {
    pub name: String,
    pub ty: LogicalType,
    pub children: Vec<AvroColumn>,
    pub field_id: Option<i32>,
}

fn not_implemented(message: String) -> Error {
    Error::new(ErrorKind::NotImplemented, message)
}

/// What a logical type makes of a primitive (`AvroLogicalTypeToLogicalType`). A logical type on a primitive it does
/// not fit is ignored, as the Avro specification says; one this reader does not know is an error, as in the
/// extension.
fn logical_node(physical: &Schema, logical: &Logical) -> Result<Option<Node>> {
    use LogicalTypeId as T;
    let is = |name: &str| logical.name == name;
    let utc = logical.adjust_to_utc == Some(true);
    let node = match logical.name.as_str() {
        "date" => matches!(physical, Schema::Int(_)).then_some(Node::Date),
        "decimal" => {
            let fixed = match physical {
                Schema::Bytes(_) => None,
                Schema::Fixed { size, .. } => Some(*size),
                _ => return Ok(None),
            };
            let (Ok(width), Ok(scale)) = (u8::try_from(logical.precision), u8::try_from(logical.scale)) else {
                return Ok(None);
            };
            if width == 0 || width > 38 || scale > width {
                return Ok(None);
            }
            Some(Node::Decimal { width, scale, fixed })
        }
        "time-millis" => matches!(physical, Schema::Int(_)).then_some(Node::TimeMillis),
        "time-micros" => matches!(physical, Schema::Long(_)).then_some(Node::Long(T::Time)),
        "timestamp-micros" | "timestamp-millis" | "timestamp-nanos" | "local-timestamp-millis" => {
            if !matches!(physical, Schema::Long(_)) {
                return Ok(None);
            }
            Some(if is("timestamp-nanos") {
                Node::Long(if utc { T::TimestampTzNs } else { T::TimestampNs })
            } else if is("local-timestamp-millis") {
                Node::LongMillis(T::Timestamp)
            } else {
                let id = if utc { T::TimestampTz } else { T::Timestamp };
                if is("timestamp-millis") {
                    Node::LongMillis(id)
                } else {
                    Node::Long(id)
                }
            })
        }
        "uuid" => match physical {
            Schema::Fixed { size: 16, .. } => Some(Node::Uuid),
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidConfiguration,
                    "logical type is uuid, but size != 16",
                ));
            }
        },
        other => return Err(not_implemented(format!("Unknown Avro logical type {other}"))),
    };
    Ok(node)
}

/// `TransformSchema`: the node a schema is read as. `parents` are the names of the records it is inside.
pub fn transform_schema(schema: &Schema, parents: &mut Vec<String>) -> Result<Node> {
    if let Some(logical) = schema.logical()
        && let Some(node) = logical_node(schema, logical)?
    {
        return Ok(node);
    }
    Ok(match schema {
        Schema::Null => Node::Null,
        Schema::Boolean => Node::Boolean,
        Schema::Int(_) => Node::Int,
        Schema::Long(_) => Node::Long(LogicalTypeId::BigInt),
        Schema::Float(_) => Node::Float,
        Schema::Double(_) => Node::Double,
        Schema::Bytes(_) => Node::Bytes,
        Schema::String(_) => Node::String,
        Schema::Fixed { size, .. } => Node::Fixed(*size),
        Schema::Enum { symbols, .. } => Node::Enum(symbols.clone()),
        Schema::Union(branches) => {
            let mut nodes = Vec::with_capacity(branches.len());
            let mut members = Vec::with_capacity(branches.len());
            let mut next = 0;
            for branch in branches {
                let node = transform_schema(branch, parents)?;
                if node == Node::Null {
                    members.push(None);
                } else {
                    members.push(Some(next));
                    next += 1;
                }
                nodes.push(node);
            }
            Node::Union {
                branches: nodes,
                members,
            }
        }
        Schema::Record { name, fields } => {
            if parents.contains(name) {
                return Err(invalid(format!("Recursive Avro types not supported: {name}")));
            }
            if fields.is_empty() {
                // ignored, but kept as a marker so that the offsets stay right
                return Ok(Node::Null);
            }
            parents.push(name.clone());
            let mut children = Vec::with_capacity(fields.len());
            for field in fields {
                let node = transform_schema(&field.schema, parents)?;
                if field.name.is_empty() {
                    return Err(invalid("Empty avro field name"));
                }
                children.push((field.name.clone(), node, field.field_id));
            }
            parents.pop();
            Node::Record(children)
        }
        Schema::Array {
            items,
            element_id,
            is_map,
        } => Node::Array {
            items: Box::new(transform_schema(items, parents)?),
            element_id: *element_id,
            is_map: *is_map,
        },
        Schema::Map {
            values,
            key_id,
            value_id,
        } => Node::Map {
            values: Box::new(transform_schema(values, parents)?),
            key_id: *key_id,
            value_id: *value_id,
        },
        Schema::Recursive(name) => return Err(invalid(format!("Recursive Avro types not supported: {name}"))),
    })
}

fn named_type(id: LogicalTypeId, children: &[AvroColumn]) -> LogicalType {
    let members = children.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    if id == LogicalTypeId::Union {
        LogicalType::union_type(members)
    } else {
        LogicalType::struct_type(members)
    }
}

/// `TransformAvroType`: the column a node is read into. A union with NULL does not have NULL as a member, and one
/// with a single other member is that member.
pub fn transform_column(name: &str, node: &Node, field_id: Option<i32>) -> Result<AvroColumn> {
    let column = |ty: LogicalType, children: Vec<AvroColumn>| AvroColumn {
        name: name.to_string(),
        ty,
        children,
        field_id,
    };
    Ok(match node {
        Node::Record(fields) => {
            let children = fields
                .iter()
                .map(|(child, node, id)| transform_column(child, node, *id))
                .collect::<Result<Vec<_>>>()?;
            column(named_type(LogicalTypeId::Struct, &children), children)
        }
        Node::Array {
            items,
            element_id,
            is_map,
        } => {
            let element = transform_column("list", items, *element_id)?;
            if !is_map {
                return Ok(column(LogicalType::list(element.ty.clone()), vec![element]));
            }
            if element.ty.id() != LogicalTypeId::Struct || element.children.len() != 2 {
                return Err(invalid(
                    "Avro array with logical type 'map' must contain key/value records",
                ));
            }
            map_column(column, element.children)
        }
        Node::Map {
            values,
            key_id,
            value_id,
        } => {
            let key = AvroColumn {
                name: "key".to_string(),
                ty: LogicalType::VARCHAR,
                children: Vec::new(),
                field_id: *key_id,
            };
            let value = transform_column("value", values, *value_id)?;
            map_column(column, vec![key, value])
        }
        Node::Union { branches, members } => {
            let mut children = Vec::new();
            for (index, (branch, member)) in branches.iter().zip(members).enumerate() {
                if member.is_some() {
                    children.push(transform_column(&format!("u{index}"), branch, None)?);
                }
            }
            match children.len() {
                1 => {
                    let mut child = children.pop().expect("one member");
                    child.name = name.to_string();
                    if field_id.is_some() {
                        child.field_id = field_id;
                    }
                    child
                }
                0 => {
                    if branches.is_empty() {
                        return Err(invalid("Empty union type"));
                    }
                    column(LogicalType::SQLNULL, Vec::new())
                }
                _ => column(named_type(LogicalTypeId::Union, &children), children),
            }
        }
        Node::Decimal { width, scale, .. } => column(LogicalType::decimal(*width, *scale), Vec::new()),
        Node::Enum(symbols) => column(LogicalType::enum_type(symbols.clone()), Vec::new()),
        other => column(LogicalType::new(other.type_id()), Vec::new()),
    })
}

fn map_column(column: impl FnOnce(LogicalType, Vec<AvroColumn>) -> AvroColumn, mut kv: Vec<AvroColumn>) -> AvroColumn {
    kv[0].name = "key".to_string();
    kv[1].name = "value".to_string();
    let ty = LogicalType::map(kv[0].ty.clone(), kv[1].ty.clone());
    let entry = AvroColumn {
        name: "key_value".to_string(),
        ty: named_type(LogicalTypeId::Struct, &kv),
        children: kv,
        field_id: None,
    };
    column(ty, vec![entry])
}
