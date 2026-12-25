//! [`Expr`]: an expression of a [`Frame`](super::Frame), built in code (`col("price") * col("qty")`) rather than
//! written as SQL text.

use super::selectors::Selector;
use crate::ast::{self, ComparisonOp, ExprKind, FunctionExpr, Literal, OperatorType};
use crate::{LogicalType, LogicalTypeId, Result, Value};

/// An expression over the columns of a frame: a column, a constant, or a function, operator or aggregate of other
/// expressions. It is the parser's own expression ([`ast::Expr`]) with the name its result gets.
///
/// **Names.** An expression is named as Polars names it: a column keeps its name through functions and operators
/// (`col("price").sum()` is `price`, `col("a") + col("b")` is `a`), a constant is `literal`, and
/// [`Expr::alias`] names it outright. [`len`] is `len`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub(super) node: ast::Expr,
    /// The output name it gets where none is given: the column it starts from, or `literal`.
    pub(super) name: Option<String>,
    /// The columns it stands for, when it is built from a selector (`selectors::numeric()`): the frame repeats it
    /// for each of them, in place of [`SELECTOR`].
    pub(super) selector: Option<Selector>,
}

/// A column of the input, by its exact name (a `.` in it is part of the name).
pub fn col(name: &str) -> Expr {
    Expr {
        node: ast::Expr::column(vec![name.to_string()]),
        name: Some(name.to_string()),
        selector: None,
    }
}

/// A constant: `lit(1)`, `lit("text")`, `lit(2.5)`, `lit(true)`, or any [`Value`] (`lit(Value::date(...))`).
pub fn lit(value: impl Into<Literalish>) -> Expr {
    let node = match value.into().0 {
        Constant::Bool(b) => ast::Expr::constant(Literal::boolean(b)),
        Constant::Int(i) => ast::Expr::constant(Literal::integer(i)),
        Constant::Text(text) => ast::Expr::constant(Literal::string(text)),
        Constant::Value(value) => value_literal(&value),
    };
    Expr {
        node,
        name: Some("literal".into()),
        selector: None,
    }
}

/// An integer constant written as a plain number (`2`, not `CAST('2' AS BIGINT)`).
pub(super) fn int(n: i64) -> Expr {
    lit(Literalish(Constant::Int(n)))
}

/// Every column of the input (`*`).
pub fn all() -> Expr {
    Expr {
        node: ast::Expr::star(),
        name: None,
        selector: None,
    }
}

/// Every column of the input but `names` (`* EXCLUDE (...)`).
pub fn exclude<'a>(names: impl IntoIterator<Item = &'a str>) -> Expr {
    let star = ast::StarExpr {
        exclude_list: names
            .into_iter()
            .map(|name| ast::QualifiedColumnName {
                qualification: Vec::new(),
                column: name.to_string(),
            })
            .collect(),
        ..ast::StarExpr::default()
    };
    Expr {
        node: ExprKind::Star(star).into(),
        name: None,
        selector: None,
    }
}

/// The number of rows (`count(*)`), named `len`.
pub fn len() -> Expr {
    Expr {
        node: FunctionExpr::new("count_star", Vec::new()).into(),
        name: Some("len".into()),
        selector: None,
    }
}

/// A call of any function by name, scalar or aggregate: an engine function, an extension's, or a UDF. Named after
/// its first argument.
pub fn call(name: &str, args: impl IntoIterator<Item = Expr>) -> Expr {
    let args: Vec<Expr> = args.into_iter().collect();
    let first = args.first().and_then(|a| a.name.clone());
    Expr {
        node: FunctionExpr::new(name, args.into_iter().map(|a| a.node).collect()).into(),
        name: first,
        selector: None,
    }
}

/// An expression written as SQL (`"price * qty"`, `"sum(x) FILTER (WHERE y)"`), parsed now with the default parser
/// settings. An alias in it (`"a + 1 AS b"`) is its name.
pub fn sql_expr(text: &str) -> Result<Expr> {
    Ok(Expr::from_ast(pintaildb_parser::parse_expression(text)?))
}

/// `when(cond).then(value)`, then more `.when(...).then(...)`, then `.otherwise(value)` (`CASE WHEN ...`).
pub fn when(condition: Expr) -> When {
    When {
        checks: Vec::new(),
        pending: condition,
    }
}

/// A `CASE` waiting for the value of its last condition.
#[derive(Debug, Clone)]
pub struct When {
    checks: Vec<(Expr, Expr)>,
    pending: Expr,
}

impl When {
    /// The value where the condition holds.
    pub fn then(mut self, value: Expr) -> Then {
        self.checks.push((self.pending, value));
        Then { checks: self.checks }
    }
}

/// A `CASE` whose conditions all have values.
#[derive(Debug, Clone)]
pub struct Then {
    checks: Vec<(Expr, Expr)>,
}

impl Then {
    /// Another condition, tried when the ones before don't hold.
    pub fn when(self, condition: Expr) -> When {
        When {
            checks: self.checks,
            pending: condition,
        }
    }

    /// The value where no condition holds.
    pub fn otherwise(self, value: Expr) -> Expr {
        self.finish(Some(value))
    }

    /// The `CASE` with NULL where no condition holds.
    pub fn end(self) -> Expr {
        self.finish(None)
    }

    fn finish(self, otherwise: Option<Expr>) -> Expr {
        let name = self.checks.first().and_then(|(_, value)| value.name.clone());
        let else_expr = otherwise.map_or_else(|| ast::Expr::constant(Literal::null()), |e| e.node);
        Expr {
            node: ExprKind::Case {
                checks: self.checks.into_iter().map(|(c, v)| (c.node, v.node)).collect(),
                else_expr: Box::new(else_expr),
                simple: Default::default(),
            }
            .into(),
            name,
            selector: None,
        }
    }
}

/// What [`lit`] takes.
#[derive(Debug, Clone)]
pub struct Literalish(Constant);

#[derive(Debug, Clone)]
enum Constant {
    Bool(bool),
    Int(i64),
    Text(String),
    Value(Value),
}

impl From<bool> for Literalish {
    fn from(v: bool) -> Self {
        Self(Constant::Bool(v))
    }
}
impl From<i32> for Literalish {
    fn from(v: i32) -> Self {
        Self(Constant::Int(i64::from(v)))
    }
}
impl From<i64> for Literalish {
    fn from(v: i64) -> Self {
        Self(Constant::Value(Value::bigint(v)))
    }
}
impl From<f64> for Literalish {
    fn from(v: f64) -> Self {
        Self(Constant::Value(Value::double(v)))
    }
}
impl From<&str> for Literalish {
    fn from(v: &str) -> Self {
        Self(Constant::Text(v.to_string()))
    }
}
impl From<String> for Literalish {
    fn from(v: String) -> Self {
        Self(Constant::Text(v))
    }
}
impl From<Value> for Literalish {
    fn from(v: Value) -> Self {
        Self(Constant::Value(v))
    }
}

/// A value as a constant of its own type: `CAST('text' AS type)`, which every type reads back from its text.
fn value_literal(value: &Value) -> ast::Expr {
    let ty = value.logical_type().clone();
    if value.is_null() {
        let null = ast::Expr::constant(Literal::null());
        return match ty.id() {
            LogicalTypeId::SqlNull => null,
            _ => ast::Expr::cast(null, ast::CastType::Resolved(ty)),
        };
    }
    match ty.id() {
        LogicalTypeId::Boolean => {
            ast::Expr::constant(Literal::boolean(value.try_to_string().is_ok_and(|t| t == "true")))
        }
        LogicalTypeId::Integer => ast::Expr::constant(Literal::number(value.try_to_string().unwrap_or_default())),
        LogicalTypeId::Varchar => ast::Expr::constant(Literal::string(value.try_to_string().unwrap_or_default())),
        _ => {
            let text = value.try_to_string().unwrap_or_default();
            ast::Expr::cast(ast::Expr::constant(Literal::string(text)), ast::CastType::Resolved(ty))
        }
    }
}

impl Expr {
    /// An expression of the parser's, named by its alias if it has one, else by the column it starts from.
    pub fn from_ast(node: ast::Expr) -> Self {
        let name = if node.alias.is_empty() {
            root_column(&node)
        } else {
            Some(node.alias.clone())
        };
        Self {
            node,
            name,
            selector: None,
        }
    }

    /// The parser's expression, without the name it would get.
    pub fn to_ast(&self) -> ast::Expr {
        self.node.clone()
    }

    /// The name the result gets: its alias, the column it starts from, or `literal`.
    pub fn output_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Names the result.
    pub fn alias(self, name: &str) -> Self {
        Self {
            node: self.node.with_alias(name),
            name: Some(name.to_string()),
            selector: self.selector,
        }
    }

    /// The expression as it stands in a select list: with its output name as alias where it has no alias, and isn't
    /// a bare column (which keeps its own name).
    pub(super) fn select_item(&self) -> ast::Expr {
        let mut node = self.node.clone();
        if node.alias.is_empty()
            && let Some(name) = &self.name
            && !matches!(&node.kind, ExprKind::ColumnRef(names) if names.last() == Some(name))
            && !matches!(node.kind, ExprKind::Star(_))
        {
            node.alias = name.clone();
        }
        node
    }

    fn unary(self, f: impl FnOnce(ast::Expr) -> ast::Expr) -> Self {
        Self {
            node: f(strip(self.node)),
            name: self.name,
            selector: self.selector,
        }
    }

    fn binary(self, other: Expr, f: impl FnOnce(ast::Expr, ast::Expr) -> ast::Expr) -> Self {
        Self {
            node: f(strip(self.node), strip(other.node)),
            name: self.name.or(other.name),
            selector: self.selector.or(other.selector),
        }
    }

    fn function(self, name: &str) -> Self {
        self.unary(|e| FunctionExpr::new(name, vec![e]).into())
    }

    fn operator(self, op: &str, other: Expr) -> Self {
        self.binary(other, |a, b| FunctionExpr::operator(op, vec![a, b]).into())
    }

    fn compare(self, op: ComparisonOp, other: Expr) -> Self {
        self.binary(other, |a, b| ast::Expr::comparison(op, a, b))
    }

    /// `self = other`.
    pub fn eq(self, other: Expr) -> Self {
        self.compare(ComparisonOp::Equal, other)
    }
    /// `self <> other`.
    pub fn neq(self, other: Expr) -> Self {
        self.compare(ComparisonOp::NotEqual, other)
    }
    /// `self < other`.
    pub fn lt(self, other: Expr) -> Self {
        self.compare(ComparisonOp::LessThan, other)
    }
    /// `self <= other`.
    pub fn lt_eq(self, other: Expr) -> Self {
        self.compare(ComparisonOp::LessThanOrEqual, other)
    }
    /// `self > other`.
    pub fn gt(self, other: Expr) -> Self {
        self.compare(ComparisonOp::GreaterThan, other)
    }
    /// `self >= other`.
    pub fn gt_eq(self, other: Expr) -> Self {
        self.compare(ComparisonOp::GreaterThanOrEqual, other)
    }
    /// `self IS NOT DISTINCT FROM other`: equal, with NULL equal to NULL.
    pub fn eq_missing(self, other: Expr) -> Self {
        self.compare(ComparisonOp::NotDistinctFrom, other)
    }

    fn conjunction(self, and: bool, other: Expr) -> Self {
        self.binary(other, |a, b| {
            ExprKind::Conjunction {
                and,
                children: vec![a, b],
            }
            .into()
        })
    }
    /// `self AND other`.
    pub fn and(self, other: Expr) -> Self {
        self.conjunction(true, other)
    }
    /// `self OR other`.
    pub fn or(self, other: Expr) -> Self {
        self.conjunction(false, other)
    }

    /// `self IS NULL`.
    pub fn is_null(self) -> Self {
        self.unary(|e| ast::Expr::operator(OperatorType::IsNull, vec![e]))
    }
    /// `self IS NOT NULL`.
    pub fn is_not_null(self) -> Self {
        self.unary(|e| ast::Expr::operator(OperatorType::IsNotNull, vec![e]))
    }
    /// `self IN (values)`.
    pub fn is_in(self, values: impl IntoIterator<Item = Expr>) -> Self {
        let values: Vec<ast::Expr> = values.into_iter().map(|v| strip(v.node)).collect();
        self.unary(|e| {
            let mut children = vec![e];
            children.extend(values);
            ast::Expr::operator(OperatorType::In, children)
        })
    }
    /// `self BETWEEN low AND high`.
    pub fn is_between(self, low: Expr, high: Expr) -> Self {
        let (low, high) = (strip(low.node), strip(high.node));
        self.unary(|e| {
            ExprKind::Between {
                input: Box::new(e),
                lower: Box::new(low),
                upper: Box::new(high),
            }
            .into()
        })
    }
    /// `coalesce(self, other)`: `other` where `self` is NULL.
    pub fn fill_null(self, other: Expr) -> Self {
        self.binary(other, |a, b| ast::Expr::operator(OperatorType::Coalesce, vec![a, b]))
    }

    /// `CAST(self AS ty)`; an error when a value doesn't convert.
    pub fn cast(self, ty: LogicalType) -> Self {
        self.unary(|e| ast::Expr::cast(e, ast::CastType::Resolved(ty)))
    }
    /// `CAST(self AS type_name)`, with the type written as SQL (`"DECIMAL(10, 2)"`, `"INTEGER[]"`, a user type).
    pub fn cast_to(self, type_name: &str) -> Result<Self> {
        let parsed = pintaildb_parser::parse_expression(&format!("CAST(NULL AS {type_name})"))?;
        let ExprKind::Cast { target, .. } = parsed.kind else {
            return Err(crate::Error::new(
                crate::ErrorKind::InvalidInput,
                format!("\"{type_name}\" is not a type"),
            ));
        };
        Ok(self.unary(|e| ast::Expr::cast(e, target)))
    }

    /// `TRY_CAST(self AS ty)`: NULL where a value doesn't convert.
    pub fn try_cast(self, ty: LogicalType) -> Self {
        self.unary(|e| {
            ExprKind::Cast {
                child: Box::new(e),
                target: ast::CastType::Resolved(ty),
                try_cast: true,
            }
            .into()
        })
    }

    /// `abs(self)`.
    pub fn abs(self) -> Self {
        self.function("abs")
    }
    /// `round(self, decimals)`.
    pub fn round(self, decimals: i32) -> Self {
        self.unary(|e| {
            FunctionExpr::new("round", vec![e, ast::Expr::constant(Literal::integer(decimals.into()))]).into()
        })
    }

    fn aggregate(self, name: &str, distinct: bool) -> Self {
        self.unary(|e| {
            let mut f = FunctionExpr::new(name, vec![e]);
            f.distinct = distinct;
            f.into()
        })
    }
    /// `sum(self)`.
    pub fn sum(self) -> Self {
        self.aggregate("sum", false)
    }
    /// `avg(self)`.
    pub fn mean(self) -> Self {
        self.aggregate("avg", false)
    }
    /// `median(self)`.
    pub fn median(self) -> Self {
        self.aggregate("median", false)
    }
    /// `min(self)`.
    pub fn min(self) -> Self {
        self.aggregate("min", false)
    }
    /// `max(self)`.
    pub fn max(self) -> Self {
        self.aggregate("max", false)
    }
    /// `count(self)`: the values that aren't NULL.
    pub fn count(self) -> Self {
        self.aggregate("count", false)
    }
    /// `count(DISTINCT self)`.
    pub fn n_unique(self) -> Self {
        self.aggregate("count", true)
    }
    /// `first(self)`.
    pub fn first(self) -> Self {
        self.aggregate("first", false)
    }
    /// `last(self)`.
    pub fn last(self) -> Self {
        self.aggregate("last", false)
    }
    /// `stddev_samp(self)`.
    pub fn std(self) -> Self {
        self.aggregate("stddev_samp", false)
    }
    /// `var_samp(self)`.
    pub fn var(self) -> Self {
        self.aggregate("var_samp", false)
    }
    /// `list(self)`: the values as a list.
    pub fn implode(self) -> Self {
        self.aggregate("list", false)
    }

    /// Sorts by this expression, ascending.
    pub fn asc(self) -> SortExpr {
        SortExpr {
            expr: self,
            descending: false,
            nulls_last: false,
        }
    }
    /// Sorts by this expression, descending.
    pub fn desc(self) -> SortExpr {
        SortExpr {
            expr: self,
            descending: true,
            nulls_last: false,
        }
    }
}

/// The row's number in its partition, from 1 (`row_number()`). Give it a window with [`Expr::over`] or
/// [`Expr::over_ordered`]; without one it numbers every row.
pub fn row_number() -> Expr {
    Expr {
        node: window_of("row_number", Vec::new()),
        name: Some("row_number".into()),
        selector: None,
    }
}

/// A window function call with the frame the parser gives `OVER (...)` without a frame clause.
fn window_of(name: &str, args: Vec<ast::Expr>) -> ast::Expr {
    let window = ast::WindowExpr {
        name: ast::QualifiedName::new(name),
        args: args.into_iter().map(ast::FunctionArgument::positional).collect(),
        start: ast::WindowBoundary::UnboundedPreceding,
        end: ast::WindowBoundary::CurrentRowRange,
        ..ast::WindowExpr::default()
    };
    ExprKind::Window(Box::new(window)).into()
}

/// Makes a function call a window, in place: an aggregate (`sum(x)`) becomes `sum(x) OVER ()`; a window stays as it
/// is. False when `node` is neither.
fn as_window(node: &mut ast::Expr) -> bool {
    match &node.kind {
        ExprKind::Window(_) => return true,
        ExprKind::Function(f) if !f.is_operator => {}
        _ => return false,
    }
    let ExprKind::Function(f) = std::mem::replace(&mut node.kind, ExprKind::Default) else {
        return false;
    };
    let mut name = f.name.name.to_lowercase();
    if name == "first" || name == "last" {
        name += "_value";
    }
    let window = ast::WindowExpr {
        name: ast::QualifiedName {
            qualification: f.name.qualification,
            name,
        },
        args: f.args,
        filter: f.filter,
        arg_orders: f.order_by,
        distinct: f.distinct,
        start: ast::WindowBoundary::UnboundedPreceding,
        end: ast::WindowBoundary::CurrentRowRange,
        ..ast::WindowExpr::default()
    };
    node.kind = ExprKind::Window(Box::new(window));
    true
}

/// Calls `f` on each expression directly inside `node`.
pub(super) fn for_each_child_mut(node: &mut ast::Expr, f: &mut dyn FnMut(&mut ast::Expr)) {
    match &mut node.kind {
        ExprKind::Function(func) => {
            func.args.iter_mut().for_each(|a| f(&mut a.expr));
            if let Some(filter) = &mut func.filter {
                f(filter);
            }
            func.order_by.iter_mut().for_each(|o| f(&mut o.expr));
        }
        ExprKind::Window(w) => {
            w.args.iter_mut().for_each(|a| f(&mut a.expr));
            w.partitions.iter_mut().for_each(&mut *f);
            w.orders.iter_mut().for_each(|o| f(&mut o.expr));
            if let Some(filter) = &mut w.filter {
                f(filter);
            }
        }
        ExprKind::Comparison { left, right, .. } => {
            f(left);
            f(right);
        }
        ExprKind::Conjunction { children, .. }
        | ExprKind::Operator { children, .. }
        | ExprKind::Concatenation(children) => children.iter_mut().for_each(f),
        ExprKind::Between { input, lower, upper } => {
            f(input);
            f(lower);
            f(upper);
        }
        ExprKind::Case { checks, else_expr, .. } => {
            for (check, value) in checks {
                f(check);
                f(value);
            }
            f(else_expr);
        }
        ExprKind::Cast { child, .. } | ExprKind::Collate { child, .. } => f(child),
        ExprKind::Lambda { expr, .. } => f(expr),
        _ => {}
    }
}

/// Makes the window functions and aggregates at the top of `node`, or under its operators, windows, and calls `set`
/// on each.
fn set_windows(node: &mut ast::Expr, set: &mut dyn FnMut(&mut ast::WindowExpr)) {
    if as_window(node) {
        if let ExprKind::Window(w) = &mut node.kind {
            set(w);
        }
    } else {
        for_each_child_mut(node, &mut |child| set_windows(child, set));
    }
}

impl Expr {
    /// Computes the aggregate or window function per partition, keeping every row (`OVER (PARTITION BY ...)`):
    /// `col("price").sum().over(["region"])` is each row's region total. Aggregates under operators get the window
    /// too (`(col("x") - col("x").mean()).over(["g"])`).
    pub fn over<E: Into<Expr>>(self, partition_by: impl IntoIterator<Item = E>) -> Self {
        self.over_ordered(partition_by, Vec::<SortExpr>::new())
    }

    /// [`Expr::over`], with the rows of each partition in this order (`OVER (PARTITION BY ... ORDER BY ...)`): the
    /// order ranks, [`Expr::shift`] and the cumulative functions follow.
    pub fn over_ordered<E: Into<Expr>, S: Into<SortExpr>>(
        mut self,
        partition_by: impl IntoIterator<Item = E>,
        order_by: impl IntoIterator<Item = S>,
    ) -> Self {
        let partitions: Vec<ast::Expr> = partition_by.into_iter().map(|e| strip(e.into().node)).collect();
        let orders: Vec<ast::OrderByNode> = order_by.into_iter().map(|s| s.into().to_ast()).collect();
        let alias = std::mem::take(&mut self.node.alias);
        set_windows(&mut self.node, &mut |w| {
            w.partitions = partitions.clone();
            if !orders.is_empty() {
                w.orders = orders.clone();
            }
        });
        self.node.alias = alias;
        self
    }

    fn ranking(self, name: &str, descending: bool) -> Self {
        self.unary(|e| {
            let mut node = window_of(name, Vec::new());
            if let ExprKind::Window(w) = &mut node.kind {
                w.orders = vec![ast::OrderByNode {
                    order: if descending {
                        ast::OrderType::Descending
                    } else {
                        ast::OrderType::Ascending
                    },
                    nulls: ast::NullOrder::NullsLast,
                    expr: e,
                }];
            }
            node
        })
    }
    /// The rank of the value, 1 for the smallest (`rank() OVER (ORDER BY self)`): equal values share a rank, and
    /// the next rank skips (1, 1, 3). `.over([...])` ranks within partitions.
    pub fn rank(self, descending: bool) -> Self {
        self.ranking("rank", descending)
    }
    /// The rank of the value without gaps (1, 1, 2) (`dense_rank() OVER (ORDER BY self)`).
    pub fn dense_rank(self, descending: bool) -> Self {
        self.ranking("dense_rank", descending)
    }

    /// The value `n` rows before (`lag`), or `-n` rows after when `n` is negative (`lead`); NULL past the edge. Give
    /// it an order with [`Expr::over_ordered`].
    pub fn shift(self, n: i64) -> Self {
        let (name, by) = if n >= 0 { ("lag", n) } else { ("lead", -n) };
        self.unary(|e| window_of(name, vec![e, ast::Expr::constant(Literal::integer(by))]))
    }
    /// `self - self.shift(n)`.
    pub fn diff(self, n: i64) -> Self {
        let shifted = self.clone().shift(n);
        self - shifted
    }

    fn cumulative(self, name: &str) -> Self {
        self.unary(|e| {
            let mut node = window_of(name, vec![e]);
            if let ExprKind::Window(w) = &mut node.kind {
                w.end = ast::WindowBoundary::CurrentRowRows;
            }
            node
        })
    }
    /// The sum of the values up to this row (`sum(self) OVER (ROWS UNBOUNDED PRECEDING)`).
    pub fn cum_sum(self) -> Self {
        self.cumulative("sum")
    }
    /// The number of values up to this row that aren't NULL.
    pub fn cum_count(self) -> Self {
        self.cumulative("count")
    }
    /// The smallest value up to this row.
    pub fn cum_min(self) -> Self {
        self.cumulative("min")
    }
    /// The largest value up to this row.
    pub fn cum_max(self) -> Self {
        self.cumulative("max")
    }

    /// The last value up to this row that isn't NULL (`last_value(self IGNORE NULLS) OVER (...)`).
    pub fn forward_fill(self) -> Self {
        self.unary(|e| {
            let mut node = window_of("last_value", vec![e]);
            if let ExprKind::Window(w) = &mut node.kind {
                w.end = ast::WindowBoundary::CurrentRowRows;
                w.ignore_nulls = true;
                w.has_ignore_nulls = true;
            }
            node
        })
    }
    /// The next value from this row on that isn't NULL (`first_value(self IGNORE NULLS) OVER (...)`).
    pub fn backward_fill(self) -> Self {
        self.unary(|e| {
            let mut node = window_of("first_value", vec![e]);
            if let ExprKind::Window(w) = &mut node.kind {
                w.start = ast::WindowBoundary::CurrentRowRows;
                w.end = ast::WindowBoundary::UnboundedFollowing;
                w.ignore_nulls = true;
                w.has_ignore_nulls = true;
            }
            node
        })
    }

    /// String functions: `col("name").str().to_uppercase()`.
    pub fn str(self) -> super::namespaces::StrExpr {
        super::namespaces::StrExpr(self)
    }
    /// Date and time functions: `col("at").dt().year()`.
    pub fn dt(self) -> super::namespaces::DtExpr {
        super::namespaces::DtExpr(self)
    }
    /// List functions: `col("tags").list().len()`.
    pub fn list(self) -> super::namespaces::ListExpr {
        super::namespaces::ListExpr(self)
    }

    /// `name(self, args...)`, keeping self's name.
    pub(super) fn apply(self, name: &str, args: Vec<Expr>) -> Self {
        let args: Vec<ast::Expr> = args.into_iter().map(|a| strip(a.node)).collect();
        self.unary(|e| {
            let mut all = vec![e];
            all.extend(args);
            FunctionExpr::new(name, all).into()
        })
    }

    /// The selector this expression is built from, if any.
    pub(super) fn selector(&self) -> Option<&Selector> {
        self.selector.as_ref()
    }

    /// The expression for one column a selector picked: the selector's place holds that column, and the result
    /// is named after it (unless aliased).
    pub(super) fn for_column(&self, column: &str) -> Self {
        let mut node = self.node.clone();
        substitute(&mut node, column);
        let name = if node.alias.is_empty() {
            Some(column.to_string())
        } else {
            Some(node.alias.clone())
        };
        Self {
            node,
            name,
            selector: None,
        }
    }

    pub(super) fn from_selector(selector: Selector) -> Self {
        Self {
            node: ast::Expr::column(vec![super::selectors::PLACEHOLDER.to_string()]),
            name: None,
            selector: Some(selector),
        }
    }
}

fn substitute(node: &mut ast::Expr, column: &str) {
    if let ExprKind::ColumnRef(names) = &mut node.kind
        && names.len() == 1
        && names[0] == super::selectors::PLACEHOLDER
    {
        names[0] = column.to_string();
        return;
    }
    for_each_child_mut(node, &mut |child| substitute(child, column));
}

/// An expression inside another loses its alias: only the outermost one names the result.
fn strip(mut node: ast::Expr) -> ast::Expr {
    node.alias.clear();
    node
}

/// The first column an expression reads, walking down first arguments.
fn root_column(node: &ast::Expr) -> Option<String> {
    match &node.kind {
        ExprKind::ColumnRef(names) => names.last().cloned(),
        ExprKind::Constant(_) => Some("literal".into()),
        ExprKind::Function(f) => f.args.first().and_then(|a| root_column(&a.expr)),
        ExprKind::Window(w) => w.args.first().and_then(|a| root_column(&a.expr)),
        ExprKind::Comparison { left, .. } => root_column(left),
        ExprKind::Conjunction { children, .. } | ExprKind::Operator { children, .. } => {
            children.first().and_then(root_column)
        }
        ExprKind::Between { input, .. } => root_column(input),
        ExprKind::Case { checks, .. } => checks.first().and_then(|(_, value)| root_column(value)),
        ExprKind::Cast { child, .. } | ExprKind::Collate { child, .. } => root_column(child),
        _ => None,
    }
}

/// A sort key: an expression and its direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortExpr {
    pub(super) expr: Expr,
    pub(super) descending: bool,
    pub(super) nulls_last: bool,
}

impl SortExpr {
    /// NULLs after the other values.
    pub fn nulls_last(mut self) -> Self {
        self.nulls_last = true;
        self
    }
    /// NULLs before the other values.
    pub fn nulls_first(mut self) -> Self {
        self.nulls_last = false;
        self
    }

    pub(super) fn to_ast(&self) -> ast::OrderByNode {
        ast::OrderByNode {
            order: if self.descending {
                ast::OrderType::Descending
            } else {
                ast::OrderType::Ascending
            },
            nulls: if self.nulls_last {
                ast::NullOrder::NullsLast
            } else {
                ast::NullOrder::NullsFirst
            },
            expr: strip(self.expr.node.clone()),
        }
    }
}

impl From<Expr> for SortExpr {
    fn from(expr: Expr) -> Self {
        expr.asc()
    }
}

impl From<&str> for SortExpr {
    fn from(name: &str) -> Self {
        col(name).asc()
    }
}

macro_rules! arithmetic {
    ($trait:ident, $method:ident, $op:literal) => {
        impl std::ops::$trait for Expr {
            type Output = Expr;
            fn $method(self, other: Expr) -> Expr {
                self.operator($op, other)
            }
        }
    };
}

arithmetic!(Add, add, "+");
arithmetic!(Sub, sub, "-");
arithmetic!(Mul, mul, "*");
arithmetic!(Div, div, "/");
arithmetic!(Rem, rem, "%");

impl std::ops::Neg for Expr {
    type Output = Expr;
    fn neg(self) -> Expr {
        self.unary(|e| FunctionExpr::operator("-", vec![e]).into())
    }
}

impl std::ops::Not for Expr {
    type Output = Expr;
    /// `NOT self`.
    fn not(self) -> Expr {
        self.unary(ast::Expr::not_op)
    }
}

impl std::ops::BitAnd for Expr {
    type Output = Expr;
    fn bitand(self, other: Expr) -> Expr {
        self.and(other)
    }
}

impl std::ops::BitOr for Expr {
    type Output = Expr;
    fn bitor(self, other: Expr) -> Expr {
        self.or(other)
    }
}

impl std::fmt::Display for Expr {
    /// The expression as SQL.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.select_item())
    }
}
