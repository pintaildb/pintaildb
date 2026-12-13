//! `pintaildb.Frame` and `pintaildb.Expr`: queries as method chains over typed expressions (`pintaildb::frame`),
//! as Polars writes them. A frame turns into SQL on its connection when its rows are asked for, and runs as a
//! `Relation` of that SQL, so every way a relation gives its rows works for a frame too.

use crate::error;
use crate::params::to_value;
use crate::pytypes::PyTypes;
use crate::relation::{self, PyRelation};
use crate::{PyConnection, sql_literal};
use pintaildb::frame::{self, AsofStrategy, ConcatHow, Expr, Frame, JoinHow, SampleSize, Selector, SortExpr};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use std::collections::HashMap;

/// An expression over the columns of a frame (`pintaildb.Expr`).
#[pyclass(frozen, module = "pintaildb", name = "Expr")]
#[derive(Clone)]
pub struct PyExpr(pub Expr);

/// A Python value as an expression: an `Expr` as it is, a string or any other value as a constant (`col("a") ==
/// "x"` compares with the text `x`).
fn operand(value: &Bound<'_, PyAny>) -> PyResult<Expr> {
    if let Ok(expr) = value.cast::<PyExpr>() {
        return Ok(expr.get().0.clone());
    }
    if let Ok(selector) = value.cast::<PySelector>() {
        return Ok(selector.get().0.clone().expr());
    }
    Ok(frame::lit(to_value(&PyTypes::new(value.py())?, value)?))
}

/// A Python value as an expression where a string names a column (`select("a", col("b"))`).
fn column_or_expr(value: &Bound<'_, PyAny>) -> PyResult<Expr> {
    if let Ok(name) = value.extract::<String>() {
        return Ok(frame::col(&name));
    }
    if let Ok(expr) = value.cast::<PyExpr>() {
        return Ok(expr.get().0.clone());
    }
    if let Ok(selector) = value.cast::<PySelector>() {
        return Ok(selector.get().0.clone().expr());
    }
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "expected a column name, an Expr or a selector, got {}",
        value.get_type().name()?
    )))
}

/// Positional arguments, each one a value or a list of them, flattened.
fn flattened<'py>(args: &Bound<'py, PyTuple>) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let mut out = Vec::new();
    for arg in args.iter() {
        if arg.cast::<PyList>().is_ok() || arg.cast::<PyTuple>().is_ok() {
            out.extend(arg.try_iter()?.collect::<PyResult<Vec<_>>>()?);
        } else {
            out.push(arg);
        }
    }
    Ok(out)
}

fn exprs(args: &Bound<'_, PyTuple>, named: Option<&Bound<'_, PyDict>>) -> PyResult<Vec<Expr>> {
    let mut out: Vec<Expr> = flattened(args)?.iter().map(column_or_expr).collect::<PyResult<_>>()?;
    if let Some(named) = named {
        for (name, value) in named.iter() {
            let name: String = name.extract()?;
            out.push(operand(&value)?.alias(&name));
        }
    }
    Ok(out)
}

fn engine_error(py: Python<'_>, e: &pintaildb::Error) -> PyErr {
    error::engine(py, e, None)
}

#[pymethods]
impl PyExpr {
    fn __add__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() + operand(other)?))
    }
    fn __radd__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? + self.0.clone()))
    }
    fn __sub__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() - operand(other)?))
    }
    fn __rsub__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? - self.0.clone()))
    }
    fn __mul__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() * operand(other)?))
    }
    fn __rmul__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? * self.0.clone()))
    }
    fn __truediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() / operand(other)?))
    }
    fn __rtruediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? / self.0.clone()))
    }
    fn __floordiv__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(frame::call("//", [self.0.clone(), operand(other)?])))
    }
    fn __rfloordiv__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(frame::call("//", [operand(other)?, self.0.clone()])))
    }
    fn __mod__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() % operand(other)?))
    }
    fn __rmod__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? % self.0.clone()))
    }
    fn __neg__(&self) -> Self {
        Self(-self.0.clone())
    }
    fn __invert__(&self) -> Self {
        Self(!self.0.clone())
    }
    fn __and__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() & operand(other)?))
    }
    fn __rand__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? & self.0.clone()))
    }
    fn __or__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone() | operand(other)?))
    }
    fn __ror__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(operand(other)? | self.0.clone()))
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: pyo3::basic::CompareOp) -> PyResult<Self> {
        use pyo3::basic::CompareOp as Op;
        let (left, right) = (self.0.clone(), operand(other)?);
        Ok(Self(match op {
            Op::Eq => left.eq(right),
            Op::Ne => left.neq(right),
            Op::Lt => left.lt(right),
            Op::Le => left.lt_eq(right),
            Op::Gt => left.gt(right),
            Op::Ge => left.gt_eq(right),
        }))
    }

    /// An expression has no truth value: `a == b and c` would silently use one side. Use `&`, `|` and `~`.
    fn __bool__(&self) -> PyResult<bool> {
        Err(pyo3::exceptions::PyTypeError::new_err(
            "the truth value of an Expr is ambiguous: use & (and), | (or) and ~ (not) to combine expressions",
        ))
    }

    fn __repr__(&self) -> String {
        format!("<Expr {}>", self.0)
    }

    /// The expression as SQL.
    fn __str__(&self) -> String {
        self.0.to_string()
    }

    /// The same expression under another name.
    fn alias(&self, name: &str) -> Self {
        Self(self.0.clone().alias(name))
    }
    /// `CAST(self AS type)`, the type as SQL (`"BIGINT"`, `"DECIMAL(10, 2)"`).
    fn cast(&self, py: Python<'_>, dtype: &str) -> PyResult<Self> {
        Ok(Self(self.0.clone().cast_to(dtype).map_err(|e| engine_error(py, &e))?))
    }
    fn is_null(&self) -> Self {
        Self(self.0.clone().is_null())
    }
    fn is_not_null(&self) -> Self {
        Self(self.0.clone().is_not_null())
    }
    /// `self IN (values)`.
    fn is_in(&self, values: &Bound<'_, PyAny>) -> PyResult<Self> {
        let values: Vec<Expr> = values.try_iter()?.map(|v| operand(&v?)).collect::<PyResult<_>>()?;
        Ok(Self(self.0.clone().is_in(values)))
    }
    /// `self BETWEEN lower AND upper`.
    fn is_between(&self, lower: &Bound<'_, PyAny>, upper: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone().is_between(operand(lower)?, operand(upper)?)))
    }
    /// `other` where this is NULL.
    fn fill_null(&self, value: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(Self(self.0.clone().fill_null(operand(value)?)))
    }
    fn abs(&self) -> Self {
        Self(self.0.clone().abs())
    }
    #[pyo3(signature = (decimals = 0))]
    fn round(&self, decimals: i32) -> Self {
        Self(self.0.clone().round(decimals))
    }
    fn sum(&self) -> Self {
        Self(self.0.clone().sum())
    }
    fn mean(&self) -> Self {
        Self(self.0.clone().mean())
    }
    fn median(&self) -> Self {
        Self(self.0.clone().median())
    }
    fn min(&self) -> Self {
        Self(self.0.clone().min())
    }
    fn max(&self) -> Self {
        Self(self.0.clone().max())
    }
    /// The values that aren't NULL.
    fn count(&self) -> Self {
        Self(self.0.clone().count())
    }
    fn n_unique(&self) -> Self {
        Self(self.0.clone().n_unique())
    }
    fn first(&self) -> Self {
        Self(self.0.clone().first())
    }
    fn last(&self) -> Self {
        Self(self.0.clone().last())
    }
    fn std(&self) -> Self {
        Self(self.0.clone().std())
    }
    fn var(&self) -> Self {
        Self(self.0.clone().var())
    }
    /// The values as a list.
    fn implode(&self) -> Self {
        Self(self.0.clone().implode())
    }

    /// The aggregate or window function per partition, keeping every row (`OVER (PARTITION BY ...)`); `order_by`
    /// orders the rows of each partition for ranks, `shift` and the cumulative functions.
    #[pyo3(signature = (*partition_by, order_by = None, descending = None))]
    fn over(
        &self,
        partition_by: &Bound<'_, PyTuple>,
        order_by: Option<&Bound<'_, PyAny>>,
        descending: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let partitions: Vec<Expr> = flattened(partition_by)?
            .iter()
            .map(column_or_expr)
            .collect::<PyResult<_>>()?;
        let keys = match order_by {
            None => Vec::new(),
            Some(order_by) => {
                let py = order_by.py();
                let tuple = if order_by.cast::<PyList>().is_ok() || order_by.cast::<PyTuple>().is_ok() {
                    PyTuple::new(py, order_by.try_iter()?.collect::<PyResult<Vec<_>>>()?)?
                } else {
                    PyTuple::new(py, [order_by])?
                };
                sort_keys(&tuple, descending, false)?
            }
        };
        Ok(Self(self.0.clone().over_ordered(partitions, keys)))
    }
    /// The rank of the value, 1 for the smallest: `method="min"` (1, 1, 3), `"dense"` (1, 1, 2) or `"ordinal"`
    /// (1, 2, 3).
    #[pyo3(signature = (method = "min", descending = false))]
    fn rank(&self, method: &str, descending: bool) -> PyResult<Self> {
        let expr = self.0.clone();
        Ok(Self(match method {
            "min" => expr.rank(descending),
            "dense" => expr.dense_rank(descending),
            "ordinal" => {
                let name = expr.output_name().map(str::to_string);
                let key = if descending { expr.desc() } else { expr.asc() }.nulls_last();
                let numbered = frame::row_number().over_ordered(Vec::<Expr>::new(), [key]);
                match name {
                    Some(name) => numbered.alias(&name),
                    None => numbered,
                }
            }
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "rank method \"{other}\": use min, dense or ordinal"
                )));
            }
        }))
    }
    /// The value `n` rows before (after, when `n` is negative); give the order with `over(order_by=...)`.
    #[pyo3(signature = (n = 1))]
    fn shift(&self, n: i64) -> Self {
        Self(self.0.clone().shift(n))
    }
    /// The value minus the value `n` rows before.
    #[pyo3(signature = (n = 1))]
    fn diff(&self, n: i64) -> Self {
        Self(self.0.clone().diff(n))
    }
    /// The sum up to this row.
    fn cum_sum(&self) -> Self {
        Self(self.0.clone().cum_sum())
    }
    /// The number of values up to this row that aren't null.
    fn cum_count(&self) -> Self {
        Self(self.0.clone().cum_count())
    }
    /// The smallest value up to this row.
    fn cum_min(&self) -> Self {
        Self(self.0.clone().cum_min())
    }
    /// The largest value up to this row.
    fn cum_max(&self) -> Self {
        Self(self.0.clone().cum_max())
    }
    /// The last value up to this row that isn't null.
    fn forward_fill(&self) -> Self {
        Self(self.0.clone().forward_fill())
    }
    /// The next value from this row on that isn't null.
    fn backward_fill(&self) -> Self {
        Self(self.0.clone().backward_fill())
    }
    /// String functions.
    #[getter]
    fn str(&self) -> PyStrNamespace {
        PyStrNamespace(self.0.clone())
    }
    /// Date and time functions.
    #[getter]
    fn dt(&self) -> PyDtNamespace {
        PyDtNamespace(self.0.clone())
    }
    /// List functions.
    #[getter]
    fn list(&self) -> PyListNamespace {
        PyListNamespace(self.0.clone())
    }
}

/// A column by name.
#[pyfunction]
pub fn col(name: &str) -> PyExpr {
    PyExpr(frame::col(name))
}

/// A constant.
#[pyfunction]
pub fn lit(value: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
    Ok(PyExpr(frame::lit(to_value(&PyTypes::new(value.py())?, value)?)))
}

/// The number of rows, named `len`.
#[pyfunction]
pub fn len() -> PyExpr {
    PyExpr(frame::len())
}

/// Every column (`*`).
#[pyfunction]
pub fn all() -> PyExpr {
    PyExpr(frame::all())
}

/// Every column but these.
#[pyfunction]
#[pyo3(signature = (*names))]
pub fn exclude(names: Vec<String>) -> PyExpr {
    PyExpr(frame::exclude(names.iter().map(String::as_str)))
}

/// A call of any function by name: an engine function, an extension's, or one made with `create_function`.
#[pyfunction]
#[pyo3(signature = (name, *args))]
pub fn call(name: &str, args: &Bound<'_, PyTuple>) -> PyResult<PyExpr> {
    let args: Vec<Expr> = args.iter().map(|a| operand(&a)).collect::<PyResult<_>>()?;
    Ok(PyExpr(frame::call(name, args)))
}

/// An expression written as SQL (`"price * qty"`).
#[pyfunction]
pub fn sql_expr(py: Python<'_>, text: &str) -> PyResult<PyExpr> {
    Ok(PyExpr(frame::sql_expr(text).map_err(|e| engine_error(py, &e))?))
}

/// `when(cond).then(value)`, more `.when(...).then(...)`, then `.otherwise(value)`.
#[pyfunction]
pub fn when(condition: &Bound<'_, PyAny>) -> PyResult<PyWhen> {
    Ok(PyWhen {
        checks: Vec::new(),
        pending: operand(condition)?,
    })
}

/// A `CASE` waiting for the value of its last condition.
#[pyclass(frozen, module = "pintaildb", name = "When")]
pub struct PyWhen {
    checks: Vec<(Expr, Expr)>,
    pending: Expr,
}

#[pymethods]
impl PyWhen {
    fn then(&self, value: &Bound<'_, PyAny>) -> PyResult<PyThen> {
        let mut checks = self.checks.clone();
        checks.push((self.pending.clone(), operand(value)?));
        Ok(PyThen { checks })
    }
}

/// A `CASE` whose conditions all have values: `.when(...)` adds one, `.otherwise(value)` ends it.
#[pyclass(frozen, module = "pintaildb", name = "Then")]
pub struct PyThen {
    checks: Vec<(Expr, Expr)>,
}

impl PyThen {
    fn build(&self, otherwise: Option<Expr>) -> Expr {
        let mut checks = self.checks.iter().cloned();
        let (condition, value) = checks.next().expect("a CASE has one condition at least");
        let mut then = frame::when(condition).then(value);
        for (condition, value) in checks {
            then = then.when(condition).then(value);
        }
        match otherwise {
            Some(value) => then.otherwise(value),
            None => then.end(),
        }
    }
}

#[pymethods]
impl PyThen {
    fn when(&self, condition: &Bound<'_, PyAny>) -> PyResult<PyWhen> {
        Ok(PyWhen {
            checks: self.checks.clone(),
            pending: operand(condition)?,
        })
    }
    fn otherwise(&self, value: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        Ok(PyExpr(self.build(Some(operand(value)?))))
    }
    /// The `CASE` with NULL where no condition holds.
    fn end(&self) -> PyExpr {
        PyExpr(self.build(None))
    }
    fn alias(&self, name: &str) -> PyExpr {
        PyExpr(self.build(None).alias(name))
    }
}

/// A query built a step at a time (`pintaildb.Frame`). Building one reads nothing; asking for its rows turns it
/// into SQL on its connection and runs it.
/// String functions of an expression (`Expr.str`).
#[pyclass(frozen, module = "pintaildb", name = "ExprStrNameSpace")]
pub struct PyStrNamespace(Expr);

#[pymethods]
impl PyStrNamespace {
    fn len_chars(&self) -> PyExpr {
        PyExpr(self.0.clone().str().len_chars())
    }
    fn len_bytes(&self) -> PyExpr {
        PyExpr(self.0.clone().str().len_bytes())
    }
    fn to_uppercase(&self) -> PyExpr {
        PyExpr(self.0.clone().str().to_uppercase())
    }
    fn to_lowercase(&self) -> PyExpr {
        PyExpr(self.0.clone().str().to_lowercase())
    }
    fn strip_chars(&self) -> PyExpr {
        PyExpr(self.0.clone().str().strip_chars())
    }
    fn strip_chars_start(&self) -> PyExpr {
        PyExpr(self.0.clone().str().strip_chars_start())
    }
    fn strip_chars_end(&self) -> PyExpr {
        PyExpr(self.0.clone().str().strip_chars_end())
    }
    fn starts_with(&self, prefix: &str) -> PyExpr {
        PyExpr(self.0.clone().str().starts_with(prefix))
    }
    fn ends_with(&self, suffix: &str) -> PyExpr {
        PyExpr(self.0.clone().str().ends_with(suffix))
    }
    /// Whether the regular expression `pattern` matches somewhere; `literal=True` looks for the text as it is.
    #[pyo3(signature = (pattern, *, literal = false))]
    fn contains(&self, pattern: &str, literal: bool) -> PyExpr {
        let s = self.0.clone().str();
        PyExpr(if literal {
            s.contains_literal(pattern)
        } else {
            s.contains(pattern)
        })
    }
    /// The first match of the regular expression `pattern` replaced by `value`.
    fn replace(&self, pattern: &str, value: &str) -> PyExpr {
        PyExpr(self.0.clone().str().replace(pattern, value))
    }
    /// Every match of `pattern` replaced by `value`; `literal=True` takes `pattern` as it is.
    #[pyo3(signature = (pattern, value, *, literal = false))]
    fn replace_all(&self, pattern: &str, value: &str, literal: bool) -> PyExpr {
        if literal {
            let name = self.0.output_name().map(str::to_string);
            let out = frame::call("replace", [self.0.clone(), frame::lit(pattern), frame::lit(value)]);
            return PyExpr(match name {
                Some(name) => out.alias(&name),
                None => out,
            });
        }
        PyExpr(self.0.clone().str().replace_all(pattern, value))
    }
    /// The group `group_index` of the first match of `pattern` (0 for the whole match).
    #[pyo3(signature = (pattern, group_index = 1))]
    fn extract(&self, pattern: &str, group_index: i32) -> PyExpr {
        PyExpr(self.0.clone().str().extract(pattern, group_index))
    }
    /// `length` characters from character `offset` (from 0).
    #[pyo3(signature = (offset, length = None))]
    fn slice(&self, offset: i64, length: Option<i64>) -> PyExpr {
        PyExpr(self.0.clone().str().slice(offset, length))
    }
    #[pyo3(signature = (n = 5))]
    fn head(&self, n: i64) -> PyExpr {
        PyExpr(self.0.clone().str().head(n))
    }
    #[pyo3(signature = (n = 5))]
    fn tail(&self, n: i64) -> PyExpr {
        PyExpr(self.0.clone().str().tail(n))
    }
    /// The pieces between the separators, as a list.
    fn split(&self, by: &str) -> PyExpr {
        PyExpr(self.0.clone().str().split(by))
    }
    #[pyo3(signature = (length, fill_char = " "))]
    fn pad_start(&self, length: i64, fill_char: &str) -> PyExpr {
        PyExpr(self.0.clone().str().pad_start(length, fill_char))
    }
    #[pyo3(signature = (length, fill_char = " "))]
    fn pad_end(&self, length: i64, fill_char: &str) -> PyExpr {
        PyExpr(self.0.clone().str().pad_end(length, fill_char))
    }
    /// The text as a timestamp in `format` (`%Y-%m-%d %H:%M:%S`).
    fn to_datetime(&self, format: &str) -> PyExpr {
        PyExpr(self.0.clone().str().to_datetime(format))
    }
    /// The text as a date in `format` (`%Y-%m-%d`).
    fn to_date(&self, format: &str) -> PyExpr {
        PyExpr(self.0.clone().str().to_date(format))
    }
}

/// Date and time functions of an expression (`Expr.dt`).
#[pyclass(frozen, module = "pintaildb", name = "ExprDateTimeNameSpace")]
pub struct PyDtNamespace(Expr);

#[pymethods]
impl PyDtNamespace {
    fn year(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().year())
    }
    fn quarter(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().quarter())
    }
    fn month(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().month())
    }
    fn week(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().week())
    }
    fn day(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().day())
    }
    /// 1 (Monday) to 7 (Sunday).
    fn weekday(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().weekday())
    }
    fn ordinal_day(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().ordinal_day())
    }
    fn hour(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().hour())
    }
    fn minute(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().minute())
    }
    fn second(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().second())
    }
    /// The seconds since 1970-01-01.
    fn epoch(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().epoch())
    }
    fn date(&self) -> PyExpr {
        PyExpr(self.0.clone().dt().date())
    }
    /// Cut down to the start of its `every`: `"year"`, `"month"`, `"day"`, `"hour"`, ...
    fn truncate(&self, every: &str) -> PyExpr {
        PyExpr(self.0.clone().dt().truncate(every))
    }
    fn strftime(&self, format: &str) -> PyExpr {
        PyExpr(self.0.clone().dt().strftime(format))
    }
    fn to_string(&self, format: &str) -> PyExpr {
        PyExpr(self.0.clone().dt().strftime(format))
    }
}

/// List functions of an expression (`Expr.list`).
#[pyclass(frozen, module = "pintaildb", name = "ExprListNameSpace")]
pub struct PyListNamespace(Expr);

#[pymethods]
impl PyListNamespace {
    fn len(&self) -> PyExpr {
        PyExpr(self.0.clone().list().len())
    }
    /// The element at `index`, from 0; from the end when negative.
    fn get(&self, index: i64) -> PyExpr {
        PyExpr(self.0.clone().list().get(index))
    }
    fn first(&self) -> PyExpr {
        PyExpr(self.0.clone().list().first())
    }
    fn last(&self) -> PyExpr {
        PyExpr(self.0.clone().list().last())
    }
    fn contains(&self, item: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        Ok(PyExpr(self.0.clone().list().contains(operand(item)?)))
    }
    fn sum(&self) -> PyExpr {
        PyExpr(self.0.clone().list().sum())
    }
    fn mean(&self) -> PyExpr {
        PyExpr(self.0.clone().list().mean())
    }
    fn min(&self) -> PyExpr {
        PyExpr(self.0.clone().list().min())
    }
    fn max(&self) -> PyExpr {
        PyExpr(self.0.clone().list().max())
    }
    fn sort(&self) -> PyExpr {
        PyExpr(self.0.clone().list().sort())
    }
    fn unique(&self) -> PyExpr {
        PyExpr(self.0.clone().list().unique())
    }
    #[pyo3(signature = (separator))]
    fn join(&self, separator: &str) -> PyExpr {
        PyExpr(self.0.clone().list().join(separator))
    }
}

/// A set of columns picked by name or type when the frame runs (`pintaildb.selectors`).
#[pyclass(frozen, module = "pintaildb", name = "Selector")]
#[derive(Clone)]
pub struct PySelector(pub Selector);

impl PySelector {
    fn expr(&self) -> PyExpr {
        PyExpr(self.0.clone().expr())
    }
}

#[pymethods]
impl PySelector {
    /// The columns in either; with an expression, `|` is OR.
    fn __or__(&self, py: Python<'_>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if let Ok(other) = other.cast::<PySelector>() {
            return Ok(Bound::new(py, PySelector(self.0.clone() | other.get().0.clone()))?
                .into_any()
                .unbind());
        }
        Ok(Bound::new(py, self.expr().__or__(other)?)?.into_any().unbind())
    }
    /// The columns in both; with an expression, `&` is AND.
    fn __and__(&self, py: Python<'_>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if let Ok(other) = other.cast::<PySelector>() {
            return Ok(Bound::new(py, PySelector(self.0.clone() & other.get().0.clone()))?
                .into_any()
                .unbind());
        }
        Ok(Bound::new(py, self.expr().__and__(other)?)?.into_any().unbind())
    }
    /// The columns in the first but not the second; with a value, `-` subtracts.
    fn __sub__(&self, py: Python<'_>, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        if let Ok(other) = other.cast::<PySelector>() {
            return Ok(Bound::new(py, PySelector(self.0.clone() - other.get().0.clone()))?
                .into_any()
                .unbind());
        }
        Ok(Bound::new(py, self.expr().__sub__(other)?)?.into_any().unbind())
    }
    /// The columns not in it.
    fn __invert__(&self) -> Self {
        Self(!self.0.clone())
    }
    fn __add__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__add__(other)
    }
    fn __radd__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__radd__(other)
    }
    fn __rsub__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__rsub__(other)
    }
    fn __rand__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__rand__(other)
    }
    fn __ror__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__ror__(other)
    }
    fn __rtruediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__rtruediv__(other)
    }
    fn __mul__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__mul__(other)
    }
    fn __rmul__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__rmul__(other)
    }
    fn __truediv__(&self, other: &Bound<'_, PyAny>) -> PyResult<PyExpr> {
        self.expr().__truediv__(other)
    }
    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: pyo3::basic::CompareOp) -> PyResult<PyExpr> {
        self.expr().__richcmp__(other, op)
    }
    /// The selector as an expression.
    fn as_expr(&self) -> PyExpr {
        self.expr()
    }
    /// The methods of `Expr`: `numeric().sum()`.
    fn __getattr__<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        Bound::new(py, self.expr())?.getattr(name)
    }
    fn __repr__(&self) -> String {
        format!("<Selector {:?}>", self.0)
    }
}

/// A selector of `kind`, with `names` for the kinds that take them.
#[pyfunction]
#[pyo3(signature = (kind, names = Vec::new()))]
pub fn _selector(kind: &str, names: Vec<String>) -> PyResult<PySelector> {
    use pintaildb::frame::selectors as cs;
    let refs = names.iter().map(String::as_str);
    Ok(PySelector(match kind {
        "all" => cs::all(),
        "by_name" => cs::by_name(refs),
        "matches" => match names.as_slice() {
            [pattern] => cs::matches(pattern),
            _ => return Err(pyo3::exceptions::PyValueError::new_err("matches() takes one pattern")),
        },
        "starts_with" => cs::starts_with(refs),
        "ends_with" => cs::ends_with(refs),
        "contains" => cs::contains(refs),
        "numeric" => cs::numeric(),
        "integer" => cs::integer(),
        "float" => cs::float(),
        "string" => cs::string(),
        "temporal" => cs::temporal(),
        "boolean" => cs::boolean(),
        other => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "no selector \"{other}\""
            )));
        }
    }))
}

/// The row's number in its partition, from 1; give it a window with `over()`.
#[pyfunction]
pub fn row_number() -> PyExpr {
    PyExpr(frame::row_number())
}

#[pyclass(frozen, module = "pintaildb", name = "Frame")]
pub struct PyFrame {
    connection: Py<PyConnection>,
    frame: Frame,
    /// the Python objects (dataframes, ...) the query reads, by name
    objects: HashMap<String, Py<PyAny>>,
}

impl PyFrame {
    pub fn new(connection: Py<PyConnection>, frame: Frame, objects: HashMap<String, Py<PyAny>>) -> Self {
        Self {
            connection,
            frame,
            objects,
        }
    }

    fn derive(&self, py: Python<'_>, frame: Frame, other: Option<&PyFrame>) -> PyResult<Self> {
        let mut objects: HashMap<String, Py<PyAny>> =
            self.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect();
        if let Some(other) = other {
            if !other.connection.is(&self.connection) {
                return Err(error::raise(
                    py,
                    "InvalidInputException",
                    "Frames of two connections can't be combined",
                ));
            }
            objects.extend(other.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))));
        }
        Ok(Self::new(self.connection.clone_ref(py), frame, objects))
    }

    /// The frame's SQL, made on its connection, and the objects that binding it read.
    fn lower(&self, py: Python<'_>) -> PyResult<(String, HashMap<String, Py<PyAny>>)> {
        let frame = self.frame.clone();
        let (outcome, captured) = self
            .connection
            .get()
            .engine(py, Some(&self.objects), move |c| frame.to_sql(c))?;
        let sql = outcome.map_err(|e| engine_error(py, &e))?;
        let mut objects: HashMap<String, Py<PyAny>> =
            self.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect();
        objects.extend(captured);
        Ok((sql, objects))
    }

    /// The frame's connection, its SQL and the objects that SQL reads, for a statement binding on the connection of
    /// `scans` that names the frame. That connection is busy binding, so when it is the frame's own, the frame is made
    /// SQL on a new connection to the same database: that sees the committed tables, not the busy connection's
    /// temporary tables or uncommitted changes.
    pub(crate) fn source_for(
        &self,
        py: Python<'_>,
        scans: &std::sync::Arc<crate::arrow_io::ScanState>,
    ) -> PyResult<(&Py<PyConnection>, String, crate::Objects)> {
        let own = self.connection.get();
        if !std::sync::Arc::ptr_eq(&own.scans, scans) {
            let (sql, objects) = self.lower(py)?;
            return Ok((&self.connection, sql, objects));
        }
        let sibling = own.cursor(py)?;
        let frame = self.frame.clone();
        let (outcome, captured) = sibling.engine(py, Some(&self.objects), move |c| frame.to_sql(c))?;
        let sql = outcome.map_err(|e| engine_error(py, &e))?;
        let mut objects: HashMap<String, Py<PyAny>> =
            self.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect();
        objects.extend(captured);
        Ok((&self.connection, sql, objects))
    }

    fn to_relation(&self, py: Python<'_>) -> PyResult<PyRelation> {
        let (sql, objects) = self.lower(py)?;
        relation::bind(
            py,
            self.connection.bind(py),
            pintaildb::Relation::from_sql(sql),
            relation::unnamed(),
            objects,
            Default::default(),
        )
        .map_err(|error| self.locate(py, error))
    }

    /// `error`, which binding the frame's SQL raised, as the step that causes it words it; `error` itself when every
    /// step binds.
    fn locate(&self, py: Python<'_>, error: PyErr) -> PyErr {
        let frame = self.frame.clone();
        match self
            .connection
            .get()
            .engine(py, Some(&self.objects), move |c| Ok(frame.diagnose(c)))
        {
            Ok((Ok(Some(located)), _)) => engine_error(py, &located),
            _ => error,
        }
    }

    /// Calls `method` of the frame's relation.
    fn relation_call<'py>(
        &self,
        py: Python<'py>,
        method: &str,
        args: impl pyo3::call::PyCallArgs<'py>,
        kwargs: Option<&Bound<'py, PyDict>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let relation = Bound::new(py, self.to_relation(py)?)?;
        relation.call_method(method, args, kwargs)
    }
}

fn sort_keys(
    by: &Bound<'_, PyTuple>,
    descending: Option<&Bound<'_, PyAny>>,
    nulls_last: bool,
) -> PyResult<Vec<SortExpr>> {
    let keys: Vec<Expr> = flattened(by)?.iter().map(column_or_expr).collect::<PyResult<_>>()?;
    let descending: Vec<bool> = match descending {
        None => vec![false; keys.len()],
        Some(flag) => match flag.extract::<bool>() {
            Ok(one) => vec![one; keys.len()],
            Err(_) => flag.extract()?,
        },
    };
    if descending.len() != keys.len() {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "descending has {} entries for {} sort keys",
            descending.len(),
            keys.len()
        )));
    }
    Ok(keys
        .into_iter()
        .zip(descending)
        .map(|(key, descending)| {
            let key = if descending { key.desc() } else { key.asc() };
            if nulls_last { key.nulls_last() } else { key }
        })
        .collect())
}

/// Join keys: a column name, an expression, or a list of them.
fn join_keys(value: &Bound<'_, PyAny>) -> PyResult<Vec<Expr>> {
    if value.cast::<PyList>().is_ok() || value.cast::<PyTuple>().is_ok() {
        return value.try_iter()?.map(|k| column_or_expr(&k?)).collect();
    }
    Ok(vec![column_or_expr(value)?])
}

fn names(value: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<String>> {
    match value {
        None => Ok(Vec::new()),
        Some(value) => match value.extract::<String>() {
            Ok(name) => Ok(vec![name]),
            Err(_) => value.extract(),
        },
    }
}

#[pymethods]
impl PyFrame {
    /// The rows where every predicate holds.
    #[pyo3(signature = (*predicates))]
    fn filter(&self, py: Python<'_>, predicates: &Bound<'_, PyTuple>) -> PyResult<Self> {
        let predicate = flattened(predicates)?
            .iter()
            .map(operand)
            .collect::<PyResult<Vec<_>>>()?
            .into_iter()
            .reduce(|a, b| a & b)
            .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("filter() needs a predicate"))?;
        self.derive(py, self.frame.filter(predicate), None)
    }

    /// These columns or expressions, in this order; `name=expr` names one.
    #[pyo3(signature = (*exprs, **named))]
    fn select(&self, py: Python<'_>, exprs: &Bound<'_, PyTuple>, named: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        let exprs = self::exprs(exprs, named)?;
        self.derive(py, self.frame.select(exprs), None)
    }

    /// Adds columns, or replaces those of the same name in place; `name=expr` names one.
    #[pyo3(signature = (*exprs, **named))]
    fn with_columns(
        &self,
        py: Python<'_>,
        exprs: &Bound<'_, PyTuple>,
        named: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let exprs = self::exprs(exprs, named)?;
        self.derive(py, self.frame.with_columns(exprs), None)
    }

    /// Every column but these.
    #[pyo3(signature = (*columns))]
    fn drop(&self, py: Python<'_>, columns: &Bound<'_, PyTuple>) -> PyResult<Self> {
        let names: Vec<String> = flattened(columns)?
            .iter()
            .map(|c| c.extract())
            .collect::<PyResult<_>>()?;
        self.derive(py, self.frame.drop(names.iter().map(String::as_str)), None)
    }

    /// Renames columns, `{old: new}`, keeping their place.
    fn rename(&self, py: Python<'_>, mapping: HashMap<String, String>) -> PyResult<Self> {
        let pairs: Vec<(&str, &str)> = mapping.iter().map(|(o, n)| (o.as_str(), n.as_str())).collect();
        self.derive(py, self.frame.rename(pairs), None)
    }

    /// Groups the rows by these keys; `.agg(...)` gives one row per group, in the order the groups first come
    /// with `maintain_order=True`.
    #[pyo3(signature = (*keys, maintain_order = false))]
    fn group_by(&self, py: Python<'_>, keys: &Bound<'_, PyTuple>, maintain_order: bool) -> PyResult<PyGroupBy> {
        let keys = self::exprs(keys, None)?;
        Ok(PyGroupBy {
            frame: self.derive(py, self.frame.clone(), None)?,
            keys,
            maintain_order,
        })
    }

    /// The distinct rows of this frame and `other` (`UNION`); `concat` keeps every row.
    fn union(&self, py: Python<'_>, other: &PyFrame) -> PyResult<Self> {
        self.derive(py, self.frame.union(&other.frame), Some(other))
    }

    /// The distinct rows in both frames (`INTERSECT`).
    fn intersect(&self, py: Python<'_>, other: &PyFrame) -> PyResult<Self> {
        self.derive(py, self.frame.intersect(&other.frame), Some(other))
    }

    /// The distinct rows of this frame that aren't in `other` (`EXCEPT`).
    fn except_(&self, py: Python<'_>, other: &PyFrame) -> PyResult<Self> {
        self.derive(py, self.frame.except(&other.frame), Some(other))
    }

    /// Sorts by these keys; `descending` is one flag or one per key, NULLs come first unless `nulls_last`.
    #[pyo3(signature = (*by, descending = None, nulls_last = false))]
    fn sort(
        &self,
        py: Python<'_>,
        by: &Bound<'_, PyTuple>,
        descending: Option<&Bound<'_, PyAny>>,
        nulls_last: bool,
    ) -> PyResult<Self> {
        let keys = sort_keys(by, descending, nulls_last)?;
        self.derive(py, self.frame.sort(keys), None)
    }

    /// The first `n` rows.
    fn limit(&self, py: Python<'_>, n: u64) -> PyResult<Self> {
        self.derive(py, self.frame.limit(n), None)
    }

    /// The first `n` rows.
    #[pyo3(signature = (n = 5))]
    fn head(&self, py: Python<'_>, n: u64) -> PyResult<Self> {
        self.derive(py, self.frame.head(n), None)
    }

    /// `length` rows (or all) after the first `offset`.
    #[pyo3(signature = (offset, length = None))]
    fn slice(&self, py: Python<'_>, offset: u64, length: Option<u64>) -> PyResult<Self> {
        self.derive(py, self.frame.slice(offset, length), None)
    }

    /// The distinct rows, or one row per distinct value of `subset`.
    #[pyo3(signature = (subset = None))]
    fn unique(&self, py: Python<'_>, subset: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let subset = subset.map(|s| names(Some(s))).transpose()?;
        let refs: Option<Vec<&str>> = subset.as_ref().map(|s| s.iter().map(String::as_str).collect());
        self.derive(py, self.frame.unique(refs.as_deref()), None)
    }

    /// Joins `other` where `on` (or `left_on` and `right_on`) are equal. `how` is `inner`, `left`, `right`, `full`,
    /// `semi`, `anti` or `cross`; a right column whose name the left has gets `suffix`.
    #[pyo3(signature = (other, on = None, how = "inner", *, left_on = None, right_on = None, suffix = "_right"))]
    #[allow(clippy::too_many_arguments)]
    fn join(
        &self,
        py: Python<'_>,
        other: &PyFrame,
        on: Option<&Bound<'_, PyAny>>,
        how: &str,
        left_on: Option<&Bound<'_, PyAny>>,
        right_on: Option<&Bound<'_, PyAny>>,
        suffix: &str,
    ) -> PyResult<Self> {
        let refuse = |message: String| error::raise(py, "InvalidInputException", message);
        let how = match how.to_lowercase().as_str() {
            "inner" => JoinHow::Inner,
            "left" => JoinHow::Left,
            "right" => JoinHow::Right,
            "full" | "outer" => JoinHow::Full,
            "semi" => JoinHow::Semi,
            "anti" => JoinHow::Anti,
            "cross" => {
                if on.is_some() || left_on.is_some() || right_on.is_some() {
                    return Err(refuse("a cross join takes no keys".into()));
                }
                return self.derive(py, self.frame.cross_join(&other.frame), Some(other));
            }
            other => {
                return Err(refuse(format!(
                    "Unsupported join type \"{other}\": use inner, left, right, full, semi, anti or cross"
                )));
            }
        };
        let (left, right) = match (on, left_on, right_on) {
            (Some(on), None, None) => {
                let on = join_keys(on)?;
                (on.clone(), on)
            }
            (None, Some(l), Some(r)) => (join_keys(l)?, join_keys(r)?),
            _ => return Err(refuse("join needs on=, or left_on= and right_on=".into())),
        };
        let joined = self.frame.join_on(&other.frame, left, right, how, suffix);
        self.derive(py, joined, Some(other))
    }

    /// One row per distinct `index`, one column per distinct value of `on`, holding `aggregate_function` of
    /// `values`. The values of `on` are read when the frame is lowered.
    #[pyo3(signature = (on, *, index = None, values, aggregate_function = "first"))]
    fn pivot(
        &self,
        py: Python<'_>,
        on: &str,
        index: Option<&Bound<'_, PyAny>>,
        values: &Bound<'_, PyAny>,
        aggregate_function: &str,
    ) -> PyResult<Self> {
        let index = names(index)?;
        let values = names(Some(values))?;
        let index: Vec<&str> = index.iter().map(String::as_str).collect();
        let values: Vec<&str> = values.iter().map(String::as_str).collect();
        self.derive(py, self.frame.pivot(on, &index, &values, aggregate_function), None)
    }

    /// From wide to long: a row per row and column of `on` (every column but `index` when not given).
    #[pyo3(signature = (on = None, *, index = None, variable_name = "variable", value_name = "value"))]
    fn unpivot(
        &self,
        py: Python<'_>,
        on: Option<&Bound<'_, PyAny>>,
        index: Option<&Bound<'_, PyAny>>,
        variable_name: &str,
        value_name: &str,
    ) -> PyResult<Self> {
        let (on, index) = (names(on)?, names(index)?);
        let on: Vec<&str> = on.iter().map(String::as_str).collect();
        let index: Vec<&str> = index.iter().map(String::as_str).collect();
        self.derive(py, self.frame.unpivot(&on, &index, variable_name, value_name), None)
    }

    /// A row per element of these list columns.
    #[pyo3(signature = (*columns))]
    fn explode(&self, py: Python<'_>, columns: &Bound<'_, PyTuple>) -> PyResult<Self> {
        let columns: Vec<String> = flattened(columns)?
            .iter()
            .map(|c| c.extract())
            .collect::<PyResult<_>>()?;
        self.derive(py, self.frame.explode(columns.iter().map(String::as_str)), None)
    }

    /// Nulls replaced by `value`: in `subset`, or in every column whose type the value fits.
    #[pyo3(signature = (value, *, subset = None))]
    fn fill_null(&self, py: Python<'_>, value: &Bound<'_, PyAny>, subset: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let subset = subset.map(|s| names(Some(s))).transpose()?;
        let refs: Option<Vec<&str>> = subset.as_ref().map(|s| s.iter().map(String::as_str).collect());
        self.derive(py, self.frame.fill_null(operand(value)?, refs.as_deref()), None)
    }

    /// The rows with no null in `subset`, or in any column.
    #[pyo3(signature = (subset = None))]
    fn drop_nulls(&self, py: Python<'_>, subset: Option<&Bound<'_, PyAny>>) -> PyResult<Self> {
        let subset = subset.map(|s| names(Some(s))).transpose()?;
        let refs: Option<Vec<&str>> = subset.as_ref().map(|s| s.iter().map(String::as_str).collect());
        self.derive(py, self.frame.drop_nulls(refs.as_deref()), None)
    }

    /// A first column `name` numbering the rows from `offset`.
    #[pyo3(signature = (name = "index", offset = 0))]
    fn with_row_index(&self, py: Python<'_>, name: &str, offset: u64) -> PyResult<Self> {
        self.derive(py, self.frame.with_row_index(name, offset), None)
    }

    /// The last `n` rows.
    #[pyo3(signature = (n = 5))]
    fn tail(&self, py: Python<'_>, n: u64) -> PyResult<Self> {
        self.derive(py, self.frame.tail(n), None)
    }

    /// A random sample: `n` rows, or about a `fraction` of them. A `seed` repeats the sample.
    #[pyo3(signature = (n = None, *, fraction = None, seed = None))]
    fn sample(&self, py: Python<'_>, n: Option<u64>, fraction: Option<f64>, seed: Option<u64>) -> PyResult<Self> {
        let size = match (n, fraction) {
            (Some(n), None) => SampleSize::Rows(n),
            (None, Some(f)) if (0.0..=1.0).contains(&f) => SampleSize::Fraction(f),
            (None, Some(f)) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "fraction is {f}: give a share from 0 to 1"
                )));
            }
            _ => return Err(pyo3::exceptions::PyValueError::new_err("sample takes n or fraction")),
        };
        self.derive(py, self.frame.sample(size, seed), None)
    }

    /// For each row, the row of `other` whose key is nearest at or before it (`strategy="backward"`) or at or after
    /// it (`"forward"`), among the rows of the same `by` values.
    #[pyo3(signature = (other, on = None, *, left_on = None, right_on = None, by = None, by_left = None,
                        by_right = None, strategy = "backward", suffix = "_right"))]
    #[allow(clippy::too_many_arguments)]
    fn join_asof(
        &self,
        py: Python<'_>,
        other: &PyFrame,
        on: Option<&str>,
        left_on: Option<&str>,
        right_on: Option<&str>,
        by: Option<&Bound<'_, PyAny>>,
        by_left: Option<&Bound<'_, PyAny>>,
        by_right: Option<&Bound<'_, PyAny>>,
        strategy: &str,
        suffix: &str,
    ) -> PyResult<Self> {
        let refuse = |message: String| error::raise(py, "InvalidInputException", message);
        let (left_key, right_key) = match (on, left_on, right_on) {
            (Some(on), None, None) => (on, on),
            (None, Some(l), Some(r)) => (l, r),
            _ => return Err(refuse("join_asof needs on=, or left_on= and right_on=".into())),
        };
        let (bl, br) = match (by, by_left, by_right) {
            (Some(by), None, None) => {
                let by = names(Some(by))?;
                (by.clone(), by)
            }
            (None, l, r) => (names(l)?, names(r)?),
            _ => return Err(refuse("join_asof takes by=, or by_left= and by_right=".into())),
        };
        let strategy = match strategy {
            "backward" => AsofStrategy::Backward,
            "forward" => AsofStrategy::Forward,
            other => {
                return Err(refuse(format!(
                    "Unsupported strategy \"{other}\": use backward or forward"
                )));
            }
        };
        let bl: Vec<&str> = bl.iter().map(String::as_str).collect();
        let br: Vec<&str> = br.iter().map(String::as_str).collect();
        let joined = self
            .frame
            .join_asof(&other.frame, left_key, right_key, &bl, &br, strategy, suffix);
        self.derive(py, joined, Some(other))
    }

    /// Runs the query once into a temporary table, and gives a frame of it.
    fn cache(&self, py: Python<'_>) -> PyResult<Self> {
        let frame = self.frame.clone();
        let (outcome, _) = self
            .connection
            .get()
            .engine(py, Some(&self.objects), move |c| frame.cache(c))?;
        let cached = outcome.map_err(|e| engine_error(py, &e))?;
        Ok(Self::new(self.connection.clone_ref(py), cached, HashMap::new()))
    }

    /// The SQL the frame stands for.
    fn sql(&self, py: Python<'_>) -> PyResult<String> {
        Ok(self.lower(py)?.0)
    }

    /// The optimized plan.
    fn explain(&self, py: Python<'_>) -> PyResult<String> {
        let frame = self.frame.clone();
        let (outcome, _) = self
            .connection
            .get()
            .engine(py, Some(&self.objects), move |c| frame.explain(c))?;
        outcome.map_err(|e| engine_error(py, &e))
    }

    /// The names of the columns, found by binding the query, not running it.
    #[getter]
    fn columns(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        Ok(self.to_relation(py)?.names().to_vec())
    }

    /// The SQL types of the columns, by name.
    #[getter]
    fn schema<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let relation = self.to_relation(py)?;
        let schema = PyDict::new(py);
        for (name, ty) in relation.names().iter().zip(relation.logical_types()) {
            schema.set_item(name, ty.to_string())?;
        }
        Ok(schema)
    }

    /// A `Relation` of the frame's query, for everything a relation does (`write_parquet`, `create`, ...).
    fn relation(&self, py: Python<'_>) -> PyResult<PyRelation> {
        self.to_relation(py)
    }

    /// Runs the query: its rows as a pyarrow Table.
    fn collect<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.relation_call(py, "to_arrow_table", (), None)
    }

    /// The rows as a pyarrow Table.
    fn to_arrow<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.relation_call(py, "to_arrow_table", (), None)
    }

    /// The rows as a pandas DataFrame.
    fn to_pandas<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.relation_call(py, "df", (), None)
    }

    /// The rows as a Polars DataFrame.
    fn to_polars<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.relation_call(py, "pl", (), None)
    }

    /// The rows as tuples.
    fn fetchall<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.relation_call(py, "fetchall", (), None)
    }

    /// Prints the first rows as a table.
    #[pyo3(signature = (max_rows = 20))]
    fn show(&self, py: Python<'_>, max_rows: usize) -> PyResult<()> {
        self.relation_call(py, "show", (max_rows,), None).map(drop)
    }

    /// Writes the rows to a Parquet file; keyword arguments are `Relation.write_parquet`'s.
    #[pyo3(signature = (file_name, **options))]
    fn write_parquet(
        &self,
        py: Python<'_>,
        file_name: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        self.relation_call(py, "write_parquet", (file_name,), options).map(drop)
    }

    /// Writes the rows to a CSV file; keyword arguments are `Relation.write_csv`'s.
    #[pyo3(signature = (file_name, **options))]
    fn write_csv(
        &self,
        py: Python<'_>,
        file_name: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        self.relation_call(py, "write_csv", (file_name,), options).map(drop)
    }

    /// The Arrow PyCapsule stream of the rows, so pyarrow, Polars and pandas read a frame directly.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.relation_call(py, "__arrow_c_stream__", (requested_schema,), None)
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        match self.lower(py) {
            Ok((sql, _)) => format!("<Frame {sql}>"),
            Err(_) => "<Frame>".into(),
        }
    }
}

/// A `group_by` waiting for its aggregates.
#[pyclass(frozen, module = "pintaildb", name = "GroupBy")]
pub struct PyGroupBy {
    frame: PyFrame,
    keys: Vec<Expr>,
    maintain_order: bool,
}

#[pymethods]
impl PyGroupBy {
    /// One row per group: the keys, then these aggregates; `name=expr` names one.
    #[pyo3(signature = (*aggregates, **named))]
    fn agg(
        &self,
        py: Python<'_>,
        aggregates: &Bound<'_, PyTuple>,
        named: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<PyFrame> {
        let aggregates = exprs(aggregates, named)?;
        let mut grouped = self.frame.frame.group_by(self.keys.clone());
        if self.maintain_order {
            grouped = grouped.maintain_order();
        }
        let frame = grouped.agg(aggregates);
        self.frame.derive(py, frame, None)
    }
}

/// These frames' rows one after the other: `how="vertical"` matches columns by position, `"diagonal"` by name.
#[pyfunction]
#[pyo3(signature = (frames, how = "vertical"))]
pub fn concat(py: Python<'_>, frames: Vec<Bound<'_, PyFrame>>, how: &str) -> PyResult<PyFrame> {
    let how = match how {
        "vertical" => ConcatHow::Vertical,
        "diagonal" => ConcatHow::Diagonal,
        other => {
            return Err(error::raise(
                py,
                "InvalidInputException",
                format!("Unsupported concat \"{other}\": use vertical or diagonal"),
            ));
        }
    };
    let Some((first, rest)) = frames.split_first() else {
        return Err(pyo3::exceptions::PyValueError::new_err(
            "concat() needs one frame at least",
        ));
    };
    let first = first.get();
    let mut objects: HashMap<String, Py<PyAny>> = first
        .objects
        .iter()
        .map(|(k, v)| (k.clone(), v.clone_ref(py)))
        .collect();
    for frame in rest {
        let frame = frame.get();
        if !frame.connection.is(&first.connection) {
            return Err(error::raise(
                py,
                "InvalidInputException",
                "Frames of two connections can't be combined",
            ));
        }
        objects.extend(frame.objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))));
    }
    let combined = Frame::concat(frames.iter().map(|f| f.get().frame.clone()), how);
    Ok(PyFrame::new(first.connection.clone_ref(py), combined, objects))
}

/// A frame over the source of a connection: a table or view by name (`"schema.name"` too), a `Relation`, or an
/// object that can be read as Arrow (pyarrow, pandas, Polars, ...).
pub fn frame_of(connection: &Bound<'_, PyConnection>, source: &Bound<'_, PyAny>) -> PyResult<PyFrame> {
    let py = connection.py();
    let unbound = connection.clone().unbind();
    if let Ok(name) = source.extract::<String>() {
        let frame = match name.split_once('.') {
            Some((schema, table)) => Frame::table_in(&[schema], table),
            None => Frame::table(&name),
        };
        return Ok(PyFrame::new(unbound, frame, HashMap::new()));
    }
    if let Ok(relation) = source.cast::<PyRelation>() {
        let (_, sql, objects, has_values) = relation.get().source();
        if has_values {
            return Err(error::not_supported(
                py,
                "A relation made with params= can't become a frame: run it, or give the values in the SQL",
            ));
        }
        let frame = Frame::sql(sql).map_err(|e| engine_error(py, &e))?;
        let objects = objects.iter().map(|(k, v)| (k.clone(), v.clone_ref(py))).collect();
        return Ok(PyFrame::new(unbound, frame, objects));
    }
    if crate::arrow_io::readable(source) {
        let alias = relation::unnamed();
        let objects = HashMap::from([(alias.clone(), source.clone().unbind())]);
        return Ok(PyFrame::new(unbound, Frame::table(&alias), objects));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "a frame reads a table name, a Relation or an Arrow-readable object, not a {}",
        source.get_type().name()?
    )))
}

/// A frame of the table function `function` over `paths`, with `options` (`name := value`).
pub fn scan_of(
    connection: &Bound<'_, PyConnection>,
    function: &str,
    paths: &Bound<'_, PyAny>,
    options: Option<&Bound<'_, PyDict>>,
) -> PyResult<PyFrame> {
    let py = connection.py();
    let mut arguments = vec![sql_literal(paths)?];
    if let Some(options) = options {
        for (name, value) in options.iter() {
            let name: String = name.extract()?;
            arguments.push(format!("{} := {}", name, sql_literal(&value)?));
        }
    }
    let frame =
        Frame::sql(&format!("SELECT * FROM {function}({})", arguments.join(", "))).map_err(|e| engine_error(py, &e))?;
    Ok(PyFrame::new(connection.clone().unbind(), frame, HashMap::new()))
}
