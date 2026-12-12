//! The functions of one kind of value, grouped as Polars groups them: [`Expr::str`], [`Expr::dt`] and
//! [`Expr::list`]. Each keeps the name of the expression it starts from.

use super::expr::{Expr, int, lit};

/// String functions of an expression: [`Expr::str`].
#[derive(Debug, Clone)]
pub struct StrExpr(pub(super) Expr);

impl StrExpr {
    fn call(self, name: &str, args: Vec<Expr>) -> Expr {
        self.0.apply(name, args)
    }

    /// The number of characters (`length`).
    pub fn len_chars(self) -> Expr {
        self.call("length", vec![])
    }
    /// The number of bytes (`strlen`).
    pub fn len_bytes(self) -> Expr {
        self.call("strlen", vec![])
    }
    /// `upper(self)`.
    pub fn to_uppercase(self) -> Expr {
        self.call("upper", vec![])
    }
    /// `lower(self)`.
    pub fn to_lowercase(self) -> Expr {
        self.call("lower", vec![])
    }
    /// Without spaces at both ends (`trim`).
    pub fn strip_chars(self) -> Expr {
        self.call("trim", vec![])
    }
    /// Without spaces at the start (`ltrim`).
    pub fn strip_chars_start(self) -> Expr {
        self.call("ltrim", vec![])
    }
    /// Without spaces at the end (`rtrim`).
    pub fn strip_chars_end(self) -> Expr {
        self.call("rtrim", vec![])
    }
    /// Whether it starts with `prefix`.
    pub fn starts_with(self, prefix: &str) -> Expr {
        self.call("starts_with", vec![lit(prefix)])
    }
    /// Whether it ends with `suffix`.
    pub fn ends_with(self, suffix: &str) -> Expr {
        self.call("ends_with", vec![lit(suffix)])
    }
    /// Whether the regular expression `pattern` matches somewhere in it (`regexp_matches`).
    pub fn contains(self, pattern: &str) -> Expr {
        self.call("regexp_matches", vec![lit(pattern)])
    }
    /// Whether it holds `text` as it is, not as a pattern (`contains`).
    pub fn contains_literal(self, text: &str) -> Expr {
        self.call("contains", vec![lit(text)])
    }
    /// The first match of the regular expression `pattern` replaced by `value` (`regexp_replace`).
    pub fn replace(self, pattern: &str, value: &str) -> Expr {
        self.call("regexp_replace", vec![lit(pattern), lit(value)])
    }
    /// Every match of `pattern` replaced by `value` (`regexp_replace(..., 'g')`).
    pub fn replace_all(self, pattern: &str, value: &str) -> Expr {
        self.call("regexp_replace", vec![lit(pattern), lit(value), lit("g")])
    }
    /// The first match of `pattern`, or its group `group` (0 for the whole match) (`regexp_extract`).
    pub fn extract(self, pattern: &str, group: i32) -> Expr {
        self.call("regexp_extract", vec![lit(pattern), int(i64::from(group))])
    }
    /// `length` characters from character `offset`, counted from 0; to the end when `length` is `None`.
    pub fn slice(self, offset: i64, length: Option<i64>) -> Expr {
        let mut args = vec![int(offset + 1)];
        args.extend(length.map(int));
        self.call("substring", args)
    }
    /// The first `n` characters (`left`).
    pub fn head(self, n: i64) -> Expr {
        self.call("left", vec![int(n)])
    }
    /// The last `n` characters (`right`).
    pub fn tail(self, n: i64) -> Expr {
        self.call("right", vec![int(n)])
    }
    /// The pieces between the `separator`s, as a list (`string_split`).
    pub fn split(self, separator: &str) -> Expr {
        self.call("string_split", vec![lit(separator)])
    }
    /// Padded at the start with `fill` to `width` characters (`lpad`).
    pub fn pad_start(self, width: i64, fill: &str) -> Expr {
        self.call("lpad", vec![int(width), lit(fill)])
    }
    /// Padded at the end with `fill` to `width` characters (`rpad`).
    pub fn pad_end(self, width: i64, fill: &str) -> Expr {
        self.call("rpad", vec![int(width), lit(fill)])
    }
    /// The text as a timestamp in `format` (`strptime`, `%Y-%m-%d %H:%M:%S`).
    pub fn to_datetime(self, format: &str) -> Expr {
        self.call("strptime", vec![lit(format)])
    }
    /// The text as a date in `format` (`strptime(...)::DATE`).
    pub fn to_date(self, format: &str) -> Expr {
        self.to_datetime(format)
            .cast(crate::LogicalType::new(crate::LogicalTypeId::Date))
    }
}

/// Date and time functions of an expression: [`Expr::dt`].
#[derive(Debug, Clone)]
pub struct DtExpr(pub(super) Expr);

impl DtExpr {
    fn call(self, name: &str) -> Expr {
        self.0.apply(name, vec![])
    }

    /// `year(self)`.
    pub fn year(self) -> Expr {
        self.call("year")
    }
    /// The quarter, 1 to 4.
    pub fn quarter(self) -> Expr {
        self.call("quarter")
    }
    /// The month, 1 to 12.
    pub fn month(self) -> Expr {
        self.call("month")
    }
    /// The ISO week, 1 to 53.
    pub fn week(self) -> Expr {
        self.call("week")
    }
    /// The day of the month.
    pub fn day(self) -> Expr {
        self.call("day")
    }
    /// The day of the week, 1 (Monday) to 7 (Sunday) (`isodow`).
    pub fn weekday(self) -> Expr {
        self.call("isodow")
    }
    /// The day of the year, from 1 (`dayofyear`).
    pub fn ordinal_day(self) -> Expr {
        self.call("dayofyear")
    }
    /// `hour(self)`.
    pub fn hour(self) -> Expr {
        self.call("hour")
    }
    /// `minute(self)`.
    pub fn minute(self) -> Expr {
        self.call("minute")
    }
    /// `second(self)`.
    pub fn second(self) -> Expr {
        self.call("second")
    }
    /// The seconds since 1970-01-01 (`epoch`).
    pub fn epoch(self) -> Expr {
        self.call("epoch")
    }
    /// The date part (`CAST(self AS DATE)`).
    pub fn date(self) -> Expr {
        self.0.cast(crate::LogicalType::new(crate::LogicalTypeId::Date))
    }
    /// Cut down to the start of its `unit`: `"year"`, `"month"`, `"week"`, `"day"`, `"hour"`, ... (`date_trunc`).
    pub fn truncate(self, unit: &str) -> Expr {
        // date_trunc takes the unit first; keep self's name
        let name = self.0.name.clone();
        let mut out = super::expr::call("date_trunc", [lit(unit), self.0]);
        out.name = name;
        out
    }
    /// The value as text in `format` (`strftime`, `%Y-%m-%d`).
    pub fn strftime(self, format: &str) -> Expr {
        self.0.apply("strftime", vec![lit(format)])
    }
}

/// List functions of an expression: [`Expr::list`].
#[derive(Debug, Clone)]
pub struct ListExpr(pub(super) Expr);

impl ListExpr {
    fn call(self, name: &str, args: Vec<Expr>) -> Expr {
        self.0.apply(name, args)
    }

    /// The number of elements (`len`).
    pub fn len(self) -> Expr {
        self.call("len", vec![])
    }
    /// The element at `index`, counted from 0; from the end when negative (-1 is the last). NULL past the end.
    pub fn get(self, index: i64) -> Expr {
        let index = if index >= 0 { index + 1 } else { index };
        self.call("list_extract", vec![int(index)])
    }
    /// The first element.
    pub fn first(self) -> Expr {
        self.get(0)
    }
    /// The last element.
    pub fn last(self) -> Expr {
        self.get(-1)
    }
    /// Whether `item` is an element (`list_contains`).
    pub fn contains(self, item: Expr) -> Expr {
        self.call("list_contains", vec![item])
    }
    /// The sum of the elements.
    pub fn sum(self) -> Expr {
        self.call("list_sum", vec![])
    }
    /// The mean of the elements.
    pub fn mean(self) -> Expr {
        self.call("list_avg", vec![])
    }
    /// The smallest element.
    pub fn min(self) -> Expr {
        self.call("list_min", vec![])
    }
    /// The largest element.
    pub fn max(self) -> Expr {
        self.call("list_max", vec![])
    }
    /// The elements in ascending order.
    pub fn sort(self) -> Expr {
        self.call("list_sort", vec![])
    }
    /// The distinct elements, in no set order (`list_distinct`).
    pub fn unique(self) -> Expr {
        self.call("list_distinct", vec![])
    }
    /// The elements as text with `separator` between them (`array_to_string`).
    pub fn join(self, separator: &str) -> Expr {
        self.call("array_to_string", vec![lit(separator)])
    }
}
