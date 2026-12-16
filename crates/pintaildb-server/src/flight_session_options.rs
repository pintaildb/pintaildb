//! Flight's session actions (`Flight.proto`, which arrow-flight 60 does not carry yet, so its messages are written out
//! here with prost, field for field): `SetSessionOptions` and `GetSessionOptions`, the session's current `catalog`
//! (a database) and `schema`, which ADBC sets as its connection's current catalog and schema; and `CloseSession`,
//! which ends the session at once rather than when it has been idle for `session_idle_secs`.

use std::collections::HashMap;

pub(crate) const SET_SESSION_OPTIONS: &str = "SetSessionOptions";
pub(crate) const GET_SESSION_OPTIONS: &str = "GetSessionOptions";
pub(crate) const CLOSE_SESSION: &str = "CloseSession";

/// The options a session has: its current database and schema.
pub(crate) const CATALOG: &str = "catalog";
pub(crate) const SCHEMA: &str = "schema";

/// `SessionOptionValue`: one of a string, a bool, an int64, a double or a list of strings; none unsets the option.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct SessionOptionValue {
    #[prost(oneof = "OptionValue", tags = "1, 2, 3, 4, 5")]
    pub(crate) option_value: Option<OptionValue>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(crate) enum OptionValue {
    #[prost(string, tag = "1")]
    Text(String),
    #[prost(bool, tag = "2")]
    Bool(bool),
    #[prost(sfixed64, tag = "3")]
    Int64(i64),
    #[prost(double, tag = "4")]
    Double(f64),
    #[prost(message, tag = "5")]
    StringList(StringListValue),
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct StringListValue {
    #[prost(string, repeated, tag = "1")]
    pub(crate) values: Vec<String>,
}

impl SessionOptionValue {
    pub(crate) fn text(value: String) -> Self {
        SessionOptionValue {
            option_value: Some(OptionValue::Text(value)),
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct SetSessionOptionsRequest {
    #[prost(map = "string, message", tag = "1")]
    pub(crate) session_options: HashMap<String, SessionOptionValue>,
}

/// `SetSessionOptionsResult.ErrorValue`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetError {
    InvalidName = 1,
    InvalidValue = 2,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct SetSessionOptionsError {
    #[prost(int32, tag = "1")]
    pub(crate) value: i32,
}

/// Names only the options that were not set, each with why.
#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct SetSessionOptionsResult {
    #[prost(map = "string, message", tag = "1")]
    pub(crate) errors: HashMap<String, SetSessionOptionsError>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct GetSessionOptionsRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct GetSessionOptionsResult {
    #[prost(map = "string, message", tag = "1")]
    pub(crate) session_options: HashMap<String, SessionOptionValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct CloseSessionRequest {}

/// `CloseSessionResult.Status`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloseStatus {
    Closed = 1,
    Closing = 2,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct CloseSessionResult {
    #[prost(int32, tag = "1")]
    pub(crate) status: i32,
}

/// The SQL that makes `options` the session's current database and schema, with `current` the database it has:
/// the statements to run, in order, or the options refused, each with why. `quoted` quotes an identifier.
pub(crate) fn use_statements(
    options: &HashMap<String, SessionOptionValue>,
    current: &str,
    quoted: impl Fn(&str) -> String,
) -> (Vec<(String, String)>, HashMap<String, SetError>) {
    let mut refused = HashMap::new();
    let mut text = |name: &str| -> Option<String> {
        match options.get(name)?.option_value.clone() {
            Some(OptionValue::Text(value)) if !value.is_empty() => Some(value),
            _ => {
                refused.insert(name.to_string(), SetError::InvalidValue);
                None
            }
        }
    };
    let catalog = text(CATALOG);
    let schema = text(SCHEMA);
    let mut statements = Vec::new();
    if let Some(catalog) = &catalog {
        statements.push((CATALOG.to_string(), format!("USE {}", quoted(catalog))));
    }
    if let Some(schema) = &schema {
        let database = catalog.as_deref().unwrap_or(current);
        statements.push((
            SCHEMA.to_string(),
            format!("USE {}.{}", quoted(database), quoted(schema)),
        ));
    }
    for name in options.keys() {
        if name != CATALOG && name != SCHEMA {
            refused.insert(name.clone(), SetError::InvalidName);
        }
    }
    (statements, refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn quoted(name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
    }

    #[test]
    fn catalog_and_schema_become_use_statements() {
        let options = HashMap::from([
            (CATALOG.to_string(), SessionOptionValue::text("db2".into())),
            (SCHEMA.to_string(), SessionOptionValue::text("my \"s\"".into())),
        ]);
        let (statements, refused) = use_statements(&options, "memory", quoted);
        assert!(refused.is_empty());
        assert_eq!(
            statements,
            [
                (CATALOG.to_string(), "USE \"db2\"".to_string()),
                (SCHEMA.to_string(), "USE \"db2\".\"my \"\"s\"\"\"".to_string()),
            ]
        );
        // a schema alone is one of the current database
        let options = HashMap::from([(SCHEMA.to_string(), SessionOptionValue::text("s".into()))]);
        assert_eq!(
            use_statements(&options, "memory", quoted).0[0].1,
            "USE \"memory\".\"s\""
        );
    }

    #[test]
    fn other_names_and_values_are_refused() {
        let options = HashMap::from([
            ("timezone".to_string(), SessionOptionValue::text("UTC".into())),
            (
                CATALOG.to_string(),
                SessionOptionValue {
                    option_value: Some(OptionValue::Bool(true)),
                },
            ),
            (SCHEMA.to_string(), SessionOptionValue::default()),
        ]);
        let (statements, refused) = use_statements(&options, "memory", quoted);
        assert!(statements.is_empty());
        assert_eq!(refused["timezone"], SetError::InvalidName);
        assert_eq!(refused[CATALOG], SetError::InvalidValue);
        assert_eq!(refused[SCHEMA], SetError::InvalidValue);
    }

    #[test]
    fn messages_have_flight_protos_wire_form() {
        // field 1, a map entry: key "catalog" (field 1), value (field 2) holding string_value (field 1) "db"
        let request = SetSessionOptionsRequest {
            session_options: HashMap::from([(CATALOG.to_string(), SessionOptionValue::text("db".into()))]),
        };
        let bytes = request.encode_to_vec();
        assert_eq!(bytes, b"\x0a\x0f\x0a\x07catalog\x12\x04\x0a\x02db");
        // an int64 is sfixed64: wire type 1, eight bytes
        let value = SessionOptionValue {
            option_value: Some(OptionValue::Int64(1)),
        };
        assert_eq!(value.encode_to_vec(), b"\x19\x01\0\0\0\0\0\0\0");
        let closed = CloseSessionResult {
            status: CloseStatus::Closed as i32,
        };
        assert_eq!(closed.encode_to_vec(), b"\x08\x01");
    }
}
