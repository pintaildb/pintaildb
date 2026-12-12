//! Selectors: sets of columns picked by name or type when the frame runs, as Polars' `polars.selectors` picks them.
//!
//! `select([numeric()])` keeps the numeric columns; `select([Expr::from(numeric()).sum()])` sums each of them, each
//! result named after its column. Selectors combine: `numeric() | by_name(["id"])`, `all() - string()`, `!numeric()`.
//! They stand in `select`, `with_columns` and `agg`.

use super::expr::Expr;
use crate::{LogicalType, LogicalTypeId, Result};

/// The name an expression built from a selector has in the selector's place until the frame knows the columns.
pub(super) const PLACEHOLDER: &str = "\u{1}pintaildb_selector";

/// A set of columns, picked when the frame runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selector {
    /// Every column.
    All,
    /// These columns, in the input's order.
    ByName(Vec<String>),
    /// The columns whose names the regular expression matches somewhere.
    Matches(String),
    /// The columns whose names start with one of these.
    StartsWith(Vec<String>),
    /// The columns whose names end with one of these.
    EndsWith(Vec<String>),
    /// The columns whose names hold one of these.
    Contains(Vec<String>),
    /// Integer, floating-point and decimal columns.
    Numeric,
    /// Integer columns, signed or not.
    Integer,
    /// FLOAT and DOUBLE columns.
    Float,
    /// VARCHAR columns.
    String,
    /// Date, time, timestamp and interval columns.
    Temporal,
    /// BOOLEAN columns.
    Boolean,
    /// The columns in either.
    Union(Box<Selector>, Box<Selector>),
    /// The columns in both.
    Intersection(Box<Selector>, Box<Selector>),
    /// The columns in the first but not the second.
    Difference(Box<Selector>, Box<Selector>),
    /// The columns not in it.
    Complement(Box<Selector>),
}

/// Every column.
pub fn all() -> Selector {
    Selector::All
}
/// These columns, in the input's order.
pub fn by_name<'a>(names: impl IntoIterator<Item = &'a str>) -> Selector {
    Selector::ByName(names.into_iter().map(str::to_string).collect())
}
/// The columns whose names the regular expression `pattern` matches somewhere in (`"^price_"`).
pub fn matches(pattern: &str) -> Selector {
    Selector::Matches(pattern.to_string())
}
/// The columns whose names start with one of `prefixes`.
pub fn starts_with<'a>(prefixes: impl IntoIterator<Item = &'a str>) -> Selector {
    Selector::StartsWith(prefixes.into_iter().map(str::to_string).collect())
}
/// The columns whose names end with one of `suffixes`.
pub fn ends_with<'a>(suffixes: impl IntoIterator<Item = &'a str>) -> Selector {
    Selector::EndsWith(suffixes.into_iter().map(str::to_string).collect())
}
/// The columns whose names hold one of `parts`.
pub fn contains<'a>(parts: impl IntoIterator<Item = &'a str>) -> Selector {
    Selector::Contains(parts.into_iter().map(str::to_string).collect())
}
/// Integer, floating-point and decimal columns.
pub fn numeric() -> Selector {
    Selector::Numeric
}
/// Integer columns.
pub fn integer() -> Selector {
    Selector::Integer
}
/// FLOAT and DOUBLE columns.
pub fn float() -> Selector {
    Selector::Float
}
/// VARCHAR columns.
pub fn string() -> Selector {
    Selector::String
}
/// Date, time, timestamp and interval columns.
pub fn temporal() -> Selector {
    Selector::Temporal
}
/// BOOLEAN columns.
pub fn boolean() -> Selector {
    Selector::Boolean
}

impl Selector {
    /// The selector as an expression, to call functions on: `numeric().expr().sum()`.
    pub fn expr(self) -> Expr {
        Expr::from_selector(self)
    }

    /// Whether it picks a column of this name and type.
    fn picks(&self, name: &str, ty: &LogicalType) -> Result<bool> {
        use LogicalTypeId as T;
        Ok(match self {
            Selector::All => true,
            Selector::ByName(names) => names.iter().any(|n| n == name),
            Selector::Matches(pattern) => regex::Regex::new(pattern)
                .map_err(|e| crate::Error::new(crate::ErrorKind::InvalidInput, format!("selector pattern: {e}")))?
                .is_match(name),
            Selector::StartsWith(parts) => parts.iter().any(|p| name.starts_with(p.as_str())),
            Selector::EndsWith(parts) => parts.iter().any(|p| name.ends_with(p.as_str())),
            Selector::Contains(parts) => parts.iter().any(|p| name.contains(p.as_str())),
            Selector::Numeric => ty.is_numeric(),
            Selector::Integer => ty.is_integral(),
            Selector::Float => matches!(ty.id(), T::Float | T::Double),
            Selector::String => ty.id() == T::Varchar,
            Selector::Temporal => matches!(
                ty.id(),
                T::Date
                    | T::Time
                    | T::TimeTz
                    | T::Timestamp
                    | T::TimestampSec
                    | T::TimestampMs
                    | T::TimestampNs
                    | T::TimestampTz
                    | T::TimestampTzNs
                    | T::Interval
            ),
            Selector::Boolean => ty.id() == T::Boolean,
            Selector::Union(a, b) => a.picks(name, ty)? || b.picks(name, ty)?,
            Selector::Intersection(a, b) => a.picks(name, ty)? && b.picks(name, ty)?,
            Selector::Difference(a, b) => a.picks(name, ty)? && !b.picks(name, ty)?,
            Selector::Complement(a) => !a.picks(name, ty)?,
        })
    }

    /// The columns of `schema` it picks, in the schema's order. A name it lists that isn't there is an error.
    pub(super) fn resolve(&self, schema: &[(String, LogicalType)]) -> Result<Vec<String>> {
        self.check_names(schema)?;
        let mut out = Vec::new();
        for (name, ty) in schema {
            if self.picks(name, ty)? {
                out.push(name.clone());
            }
        }
        Ok(out)
    }

    fn check_names(&self, schema: &[(String, LogicalType)]) -> Result<()> {
        match self {
            Selector::ByName(names) => {
                for name in names {
                    if !schema.iter().any(|(n, _)| n == name) {
                        return Err(crate::Error::new(
                            crate::ErrorKind::Binder,
                            format!("by_name: no column \"{name}\""),
                        ));
                    }
                }
                Ok(())
            }
            Selector::Union(a, b) | Selector::Intersection(a, b) | Selector::Difference(a, b) => {
                a.check_names(schema)?;
                b.check_names(schema)
            }
            Selector::Complement(a) => a.check_names(schema),
            _ => Ok(()),
        }
    }
}

impl From<Selector> for Expr {
    fn from(selector: Selector) -> Self {
        selector.expr()
    }
}

impl std::ops::BitOr for Selector {
    type Output = Selector;
    fn bitor(self, other: Selector) -> Selector {
        Selector::Union(Box::new(self), Box::new(other))
    }
}

impl std::ops::BitAnd for Selector {
    type Output = Selector;
    fn bitand(self, other: Selector) -> Selector {
        Selector::Intersection(Box::new(self), Box::new(other))
    }
}

impl std::ops::Sub for Selector {
    type Output = Selector;
    fn sub(self, other: Selector) -> Selector {
        Selector::Difference(Box::new(self), Box::new(other))
    }
}

impl std::ops::Not for Selector {
    type Output = Selector;
    fn not(self) -> Selector {
        Selector::Complement(Box::new(self))
    }
}
