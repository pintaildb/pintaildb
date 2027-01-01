// Ported from cpp-baseline/src/function/aggregate/distributive/{count,minmax,first_last_any}.cpp and
// cpp-baseline/extension/core_functions/aggregate/{distributive/sum,algebraic/avg}.cpp
// @ rust-port-baseline
//
//! The aggregate functions: `count`, `count_star`, `sum`, `avg`, `min`, `max`, `first`, `last`
//! and `any_value`. A function has a state per group; `update` feeds it a chunk's rows and
//! `finalize` turns the states into a result column.

use super::buffered_states::BufferedStates;
use super::cast::{int_to_double, uhuge_to_double};
use super::exact_sum::ExactSum;
use super::holistic::{Holistic, finish};
use super::holistic_states::{Dev, is_deviation};
use super::kept::{CountedValues, Joined, KeptColumn, KeptQuantile, KeptRows, QuantileArguments};
use pintaildb_common::alloc::{grow_list, list_bytes};
use pintaildb_common::comparison::DuckOrd;
use pintaildb_common::serializer::{BinaryDeserializer, BinarySerializer, SerializationOptions};
use pintaildb_common::sort_key::{OrderModifiers, SortKeys, create_sort_keys};
use pintaildb_common::types::{
    Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType, StringT, bignum,
};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{SelectionVector, UnifiedFormat, ValidityMask, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use std::cmp::Ordering::{Equal, Greater, Less};
use std::fmt;
use std::sync::Arc;

/// What an aggregate computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AggregateKind {
    CountStar,
    Count,
    SumInteger,
    /// `sum_no_overflow` of INTEGER or BIGINT: an `int64_t` accumulator (`IntegerSumOperation`)
    SumNoOverflow,
    SumDouble,
    SumDecimal,
    SumBignum,
    List,
    AvgInteger,
    AvgDouble,
    AvgDecimal,
    Min,
    Max,
    First,
    Last,
    AnyValue,
    Holistic(Holistic),
    /// a user-defined aggregate ([`AggregateFunction::user`])
    User,
}

/// What a Parquet scan worked out for the rows of a row group by their groups, rather than giving out the rows
/// (`docs/PARQUET_DECODER.md`): row `r` of the chunk it comes with has the values of the groups of `rows[r]` rows, and
/// of each column the aggregates read, the sum of its values in those rows and how many are not NULL. A scan attaches
/// it to the vectors of such a chunk ([`GroupTotals::of`]), for the aggregate above.
#[derive(Debug, Default)]
pub struct GroupTotals {
    pub rows: Vec<u64>,
    /// by column read: the sums of each row of the chunk, and the values that are not NULL
    pub sums: Vec<Vec<i128>>,
    pub valid: Vec<Vec<u64>>,
    /// by aggregate: the column it reads, of `sums` and `valid` (none for `count(*)`)
    pub of_aggregate: Vec<Option<usize>>,
    /// set by the aggregate when it has no room for more groups: totals can't spill, so the scan gives the rows of
    /// the row groups it starts from then on, which can
    pub rows_only: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl GroupTotals {
    /// The totals attached to a vector of `chunk`, if the chunk is of them.
    pub fn of(chunk: &pintaildb_common::vector::DataChunk) -> Option<Arc<GroupTotals>> {
        (0..chunk.column_count()).find_map(|column| {
            let auxiliary = chunk.column(column).auxiliary()?;
            Arc::clone(&auxiliary.0).downcast::<GroupTotals>().ok()
        })
    }
}

/// The aggregates [`AggregateFunction::add_totals`] takes totals of.
pub fn takes_totals(kind: AggregateKind) -> bool {
    use AggregateKind::*;
    matches!(
        kind,
        CountStar | Count | SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal
    )
}

/// One overload of an aggregate function (`AggregateFunction`).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct AggregateFunction {
    pub name: String,
    pub arguments: Vec<LogicalType>,
    pub return_type: LogicalType,
    pub kind: AggregateKind,
    /// `EXPORT_STATE`: the result is the state, of this type
    pub export: Option<LogicalType>,
    /// the callbacks of a user-defined aggregate ([`AggregateKind::User`])
    #[serde(with = "crate::planner::fragment::none")]
    pub user: Option<super::udf::UserAggregate>,
    /// a `sum_no_overflow` that statistics proved fits in an `int64_t` (`SumPropagateStats`): its
    /// partial sums do too, so it adds in 64 bits and checks nothing
    pub proven_no_overflow: bool,
}

impl fmt::Display for AggregateFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let args: Vec<String> = self.arguments.iter().map(|a| a.to_string()).collect();
        write!(f, "{}({}) -> {}", self.name, args.join(", "), self.return_type)
    }
}

impl AggregateFunction {
    /// The bind callbacks: the return type for an argument of the given type.
    pub fn resolve_return_type(&self, input: Option<&LogicalType>) -> LogicalType {
        match (self.kind, input) {
            (AggregateKind::Min | AggregateKind::Max | AggregateKind::First | AggregateKind::Last, Some(ty))
            | (AggregateKind::AnyValue, Some(ty)) => ty.clone(),
            // the sum of a DECIMAL is a DECIMAL(38)
            (AggregateKind::List, Some(ty)) => LogicalType::list(ty.clone()),
            (AggregateKind::SumDecimal, Some(ty)) => {
                let (_, scale) = ty.decimal_properties().expect("a DECIMAL argument");
                LogicalType::decimal(pintaildb_common::types::decimal::MAX_WIDTH, scale)
            }
            _ => self.return_type.clone(),
        }
    }
}

/// All overloads of an aggregate function name (`AggregateFunctionSet`).
#[derive(Debug)]
pub struct AggregateFunctionSet {
    pub name: String,
    pub functions: Vec<Arc<AggregateFunction>>,
}

impl AggregateFunctionSet {
    fn new(name: &str, overloads: Vec<(Vec<LogicalType>, LogicalType, AggregateKind)>) -> Self {
        let functions = overloads
            .into_iter()
            .map(|(arguments, return_type, kind)| {
                Arc::new(AggregateFunction {
                    name: name.to_string(),
                    arguments,
                    return_type,
                    kind,
                    export: None,
                    user: None,
                    proven_no_overflow: false,
                })
            })
            .collect();
        Self {
            name: name.to_string(),
            functions,
        }
    }
}

/// The built-in aggregates, with the overloads of `SumFun`, `AvgFun` and friends (the
/// temporal, INTERVAL and BIGNUM ones come later).
pub(super) fn aggregate_functions() -> Vec<AggregateFunctionSet> {
    use AggregateKind::*;
    let any = || LogicalType::new(LogicalTypeId::Any);
    let decimal = || LogicalType::new(LogicalTypeId::Decimal);
    let sum = || {
        let mut overloads = vec![(vec![decimal()], decimal(), SumDecimal)];
        for ty in [
            LogicalType::BOOLEAN,
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
        ] {
            overloads.push((vec![ty], LogicalType::HUGEINT, SumInteger));
        }
        overloads.push((vec![LogicalType::DOUBLE], LogicalType::DOUBLE, SumDouble));
        let bignum = LogicalType::new(LogicalTypeId::Bignum);
        overloads.push((vec![bignum.clone()], bignum, SumBignum));
        overloads
    };
    let avg = || {
        let mut overloads = vec![(vec![decimal()], LogicalType::DOUBLE, AvgDecimal)];
        for ty in [
            LogicalType::SMALLINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
        ] {
            overloads.push((vec![ty], LogicalType::DOUBLE, AvgInteger));
        }
        overloads.push((vec![LogicalType::DOUBLE], LogicalType::DOUBLE, AvgDouble));
        overloads.push((
            vec![LogicalType::INTERVAL],
            LogicalType::INTERVAL,
            AggregateKind::Holistic(super::holistic::Holistic::AvgInterval),
        ));
        // TIME averages like the timestamps (`DiscreteAverageOperation`), without infinities
        for ty in [
            LogicalType::TIMESTAMP,
            LogicalType::new(LogicalTypeId::TimestampTz),
            LogicalType::new(LogicalTypeId::TimestampNs),
            LogicalType::new(LogicalTypeId::TimestampTzNs),
            LogicalType::TIME,
        ] {
            overloads.push((
                vec![ty.clone()],
                ty,
                AggregateKind::Holistic(super::holistic::Holistic::AvgTimestamp),
            ));
        }
        let time_tz = LogicalType::new(LogicalTypeId::TimeTz);
        overloads.push((
            vec![time_tz.clone()],
            time_tz,
            AggregateKind::Holistic(super::holistic::Holistic::AvgTimeTz),
        ));
        overloads
    };
    let unary = |kind| vec![(vec![any()], any(), kind)];
    vec![
        AggregateFunctionSet::new("count_star", vec![(vec![], LogicalType::BIGINT, CountStar)]),
        AggregateFunctionSet::new(
            "count",
            vec![
                (vec![any()], LogicalType::BIGINT, Count),
                (vec![], LogicalType::BIGINT, CountStar),
            ],
        ),
        AggregateFunctionSet::new("sum", sum()),
        AggregateFunctionSet::new("avg", avg()),
        AggregateFunctionSet::new("mean", avg()),
        // `SumNoOverflowFun`: INTEGER, BIGINT and DECIMAL
        AggregateFunctionSet::new(
            "sum_no_overflow",
            vec![
                (vec![LogicalType::INTEGER], LogicalType::HUGEINT, SumNoOverflow),
                (vec![LogicalType::BIGINT], LogicalType::HUGEINT, SumNoOverflow),
                (vec![decimal()], decimal(), SumDecimal),
            ],
        ),
        AggregateFunctionSet::new(
            "variant_group_object",
            vec![(
                vec![LogicalType::VARCHAR, LogicalType::new(LogicalTypeId::Variant)],
                LogicalType::new(LogicalTypeId::Variant),
                AggregateKind::Holistic(super::holistic::Holistic::VariantGroupObject),
            )],
        ),
        AggregateFunctionSet::new(
            "decimal_average",
            vec![(
                vec![decimal()],
                decimal(),
                AggregateKind::Holistic(super::holistic::Holistic::DecimalAverage),
            )],
        ),
        AggregateFunctionSet::new("min", with_count(unary(Min), super::holistic::Holistic::MinN)),
        AggregateFunctionSet::new("max", with_count(unary(Max), super::holistic::Holistic::MaxN)),
        AggregateFunctionSet::new("list", unary(List)),
        AggregateFunctionSet::new("array_agg", unary(List)),
        AggregateFunctionSet::new("first", unary(First)),
        AggregateFunctionSet::new("arbitrary", unary(First)),
        AggregateFunctionSet::new("last", unary(Last)),
        AggregateFunctionSet::new("any_value", unary(AnyValue)),
    ]
    .into_iter()
    .chain(holistic_functions())
    .collect()
}

/// `min(x, n)`: the overload beside `min(x)`.
fn with_count(
    mut overloads: Vec<(Vec<LogicalType>, LogicalType, AggregateKind)>,
    kind: Holistic,
) -> Vec<(Vec<LogicalType>, LogicalType, AggregateKind)> {
    let any = || LogicalType::new(LogicalTypeId::Any);
    overloads.push((vec![any(), LogicalType::BIGINT], any(), AggregateKind::Holistic(kind)));
    overloads
}

fn holistic_functions() -> Vec<AggregateFunctionSet> {
    use Holistic::*;
    use LogicalType as L;
    let any = || LogicalType::new(LogicalTypeId::Any);
    let (v, d, b) = (L::VARCHAR, L::DOUBLE, L::BOOLEAN);
    let kind = AggregateKind::Holistic;
    let of = |names: &[&str], overloads: Vec<(Vec<LogicalType>, LogicalType, AggregateKind)>| {
        names
            .iter()
            .map(|name| AggregateFunctionSet::new(name, overloads.clone()))
            .collect::<Vec<_>>()
    };
    let unary_double = |h| vec![(vec![d.clone()], d.clone(), kind(h))];
    let binary_double = |h| vec![(vec![d.clone(), d.clone()], d.clone(), kind(h))];
    let same = |h| vec![(vec![any()], any(), kind(h))];
    // `BitAndFun::GetFunctions` and its kin: the integers (`LogicalType::Integral`) and BIT
    let bits = |h| {
        [
            L::TINYINT,
            L::SMALLINT,
            L::INTEGER,
            L::BIGINT,
            L::HUGEINT,
            L::UTINYINT,
            L::USMALLINT,
            L::UINTEGER,
            L::UBIGINT,
            L::UHUGEINT,
            L::new(LogicalTypeId::Bit),
        ]
        .map(|ty| (vec![ty.clone()], ty, kind(h)))
        .to_vec()
    };
    let quantile = |h| vec![(vec![any()], any(), kind(h)), (vec![any(), any()], any(), kind(h))];
    let groups = vec![
        of(
            &["string_agg", "listagg", "group_concat"],
            vec![
                (vec![any()], v.clone(), kind(StringAgg)),
                (vec![any(), v.clone()], v.clone(), kind(StringAgg)),
            ],
        ),
        of(&["bool_and"], vec![(vec![b.clone()], b.clone(), kind(BoolAnd))]),
        of(&["bool_or"], vec![(vec![b.clone()], b.clone(), kind(BoolOr))]),
        of(&["bit_and"], bits(BitAnd)),
        of(&["bit_or"], bits(BitOr)),
        of(&["bit_xor"], bits(BitXor)),
        of(&["product"], unary_double(Product)),
        of(&["mode"], same(Mode)),
        of(&["median"], same(Median)),
        of(&["quantile_cont"], quantile(QuantileCont)),
        of(&["quantile_disc", "quantile"], quantile(QuantileDisc)),
        of(
            &["approx_quantile"],
            vec![(vec![any(), any()], any(), kind(ApproxQuantile))],
        ),
        of(
            &["reservoir_quantile"],
            vec![(vec![any(), any()], any(), kind(QuantileDisc))],
        ),
        of(&["mad"], {
            // `MadFun::GetFunctions`: the temporal types deviate by an INTERVAL
            let mut overloads = unary_double(Mad);
            for ty in [
                L::DATE,
                L::TIMESTAMP,
                L::TIME,
                LogicalType::new(LogicalTypeId::TimestampTz),
                LogicalType::new(LogicalTypeId::TimeTz),
            ] {
                overloads.push((vec![ty], L::INTERVAL, kind(Mad)));
            }
            overloads
        }),
        of(&["stddev_samp", "stddev"], unary_double(StddevSamp)),
        of(&["stddev_pop"], unary_double(StddevPop)),
        of(&["var_samp", "variance"], unary_double(VarSamp)),
        of(&["var_pop"], unary_double(VarPop)),
        of(&["skewness"], unary_double(Skewness)),
        of(&["kurtosis"], unary_double(Kurtosis)),
        of(&["kurtosis_pop"], unary_double(KurtosisPop)),
        of(&["sem"], unary_double(Sem)),
        of(&["entropy"], vec![(vec![any()], d.clone(), kind(Entropy))]),
        of(
            &["arg_min", "argmin", "min_by"],
            vec![
                (vec![any(), any()], any(), kind(ArgMin)),
                (vec![any(), any(), any()], any(), kind(ArgMinN)),
            ],
        ),
        of(
            &["arg_max", "argmax", "max_by"],
            vec![
                (vec![any(), any()], any(), kind(ArgMax)),
                (vec![any(), any(), any()], any(), kind(ArgMaxN)),
            ],
        ),
        of(&["arg_min_null"], vec![(vec![any(), any()], any(), kind(ArgMinNull))]),
        of(&["arg_max_null"], vec![(vec![any(), any()], any(), kind(ArgMaxNull))]),
        of(
            &["arg_min_nulls_last"],
            vec![
                (vec![any(), any()], any(), kind(ArgMinNullsLast)),
                (vec![any(), any(), any()], any(), kind(ArgMinNullsLastN)),
            ],
        ),
        of(
            &["arg_max_nulls_last"],
            vec![
                (vec![any(), any()], any(), kind(ArgMaxNullsLast)),
                (vec![any(), any(), any()], any(), kind(ArgMaxNullsLastN)),
            ],
        ),
        of(
            &["combine_aggr"],
            vec![
                (vec![any()], any(), kind(CombineAggr)),
                (vec![any(), L::BIGINT], any(), kind(CombineAggr)),
            ],
        ),
        of(
            &["approx_top_k"],
            vec![(vec![any(), L::BIGINT], any(), kind(ApproxTopK))],
        ),
        of(&["lttb"], {
            // `LttbFun::GetFunctions`: x is a number or a timestamp, y a number; the result lists the points
            let mut overloads = Vec::new();
            for x in [
                L::FLOAT,
                d.clone(),
                L::TIMESTAMP,
                L::new(LogicalTypeId::TimestampSec),
                L::new(LogicalTypeId::TimestampMs),
                L::new(LogicalTypeId::TimestampNs),
                L::new(LogicalTypeId::TimestampTz),
                L::new(LogicalTypeId::TimestampTzNs),
            ] {
                for y in [L::FLOAT, d.clone()] {
                    let point = L::struct_type(vec![("x".into(), x.clone()), ("y".into(), y.clone())]);
                    overloads.push((vec![x.clone(), y, L::BIGINT], L::list(point), kind(Lttb)));
                }
            }
            overloads
        }),
        of(
            &["bitstring_agg"],
            vec![
                (vec![any()], L::new(LogicalTypeId::Bit), kind(BitstringAgg)),
                (
                    vec![any(), any(), any()],
                    L::new(LogicalTypeId::Bit),
                    kind(BitstringAgg),
                ),
            ],
        ),
        of(
            &["count_if", "countif"],
            // (`GetSumAggregate(PhysicalType::BOOL)`)
            vec![(vec![b.clone()], L::HUGEINT, AggregateKind::SumInteger)],
        ),
        of(
            &["histogram"],
            vec![
                (vec![any()], any(), kind(Histogram)),
                (vec![any(), any()], any(), kind(HistogramBins)),
            ],
        ),
        of(
            &["histogram_exact"],
            vec![(vec![any(), any()], any(), kind(HistogramExact))],
        ),
        of(
            &["approx_count_distinct"],
            vec![(vec![any()], L::BIGINT, kind(ApproxCountDistinct))],
        ),
        of(&["fsum", "sumkahan", "kahan_sum"], unary_double(Fsum)),
        of(&["favg"], unary_double(Favg)),
        of(&["geomean", "geometric_mean"], unary_double(GeoMean)),
        of(&["corr"], binary_double(Corr)),
        of(&["covar_pop"], binary_double(CovarPop)),
        of(&["covar_samp"], binary_double(CovarSamp)),
        of(
            &["regr_count"],
            vec![(vec![d.clone(), d.clone()], L::UINTEGER, kind(RegrCount))],
        ),
        of(&["regr_slope"], binary_double(RegrSlope)),
        of(&["regr_intercept"], binary_double(RegrIntercept)),
        of(&["regr_r2"], binary_double(RegrR2)),
        of(&["regr_avgx"], binary_double(RegrAvgX)),
        of(&["regr_avgy"], binary_double(RegrAvgY)),
        of(&["regr_sxx"], binary_double(RegrSxx)),
        of(&["regr_syy"], binary_double(RegrSyy)),
        of(&["regr_sxy"], binary_double(RegrSxy)),
    ];
    groups.into_iter().flatten().collect()
}

/// The state of one aggregate in one group.
#[derive(Debug, Clone)]
pub enum AggregateState {
    Count(i64),
    Integer {
        sum: i128,
        count: u64,
    },
    Double {
        sum: Box<ExactSum>,
        count: u64,
    },
    /// the sort key of the current minimum or maximum, and its value; behind a pointer, like the
    /// value below, so that a state is no larger than a sum, which is what most states are
    Extreme(Option<Box<(Vec<u8>, Value)>>),
    /// whether a value was taken, and the value
    Value(Option<Box<Value>>),
    /// the values, NULLs included; `None` before the first row
    List(Option<Vec<Value>>),
    /// what a [`Holistic`] aggregate computes its result from
    Rows(Vec<Value>),
    /// the state of the variances and standard deviations, from their first rows on ([`Self::Rows`] until then)
    Deviation(super::holistic_states::Dev),
    /// of an `arg_min` or `arg_max` ([`AggregateKind::keeps_best_row`]), from its first row on ([`Self::Rows`] until
    /// then): the one row of its rows that decides its result, as [`Self::Rows`] holds it, and the sort key of the
    /// row's second argument (`None` for a row of `arg_min_nulls_last` without one, kept until a row has one)
    Best(Box<(Option<Vec<u8>>, Value)>),
    /// the values of a quantile, from its first value on ([`Self::Rows`] until then)
    Quantile(Box<KeptQuantile>),
    /// the values of a list, from its first row on ([`Self::List`] until then)
    Listed(Box<KeptColumn>),
    /// the values of a list without GROUP BY that threads made, in the parts they come in: put together only for the
    /// result ([`AggregateFunction::lists_in_parts`])
    Parts(Vec<KeptColumn>),
    /// of a `combine_aggr`: the values of nested types that the states of its rows list, from the first on
    /// ([`Self::Rows`] until then)
    Nested(Box<super::buffered_states::NestedValues>),
    /// the points of an `lttb`, from its first one on ([`Self::Rows`] until then)
    Points(Box<super::lttb::Points>),
    /// the texts of a `string_agg`, from its first text on ([`Self::Rows`] until then)
    Joined(Joined),
    /// the values of an `approx_top_k`, from its first value on ([`Self::Rows`] until then)
    Counted(Box<CountedValues>),
    /// of an aggregate that folds its rows into a state of a fixed size, once it had many ([`Self::Rows`] until then)
    Folding(Box<super::holistic_states::Folding>),
    /// of an `approx_quantile` on many threads: the values a thread collects of a morsel
    /// ([`AggregateFunction::collects_values`]), which the sink takes out at its end
    Collecting(Box<super::holistic_states::DigestInput>),
    /// the state of a [`Holistic`] aggregate as C++ keeps it, read from an `AGGREGATE_STATE`
    /// ([`super::holistic_states`]), as a value of its layout
    Exported(Box<Value>),
    /// the state of a user-defined aggregate, `None` until the group's first row
    User(Option<super::udf::UserAggregateState>),
}

impl AggregateState {
    /// Whether it keeps the values of a list, to be written as they are.
    fn is_listed(&self) -> bool {
        matches!(
            self,
            Self::Listed(_) | Self::Parts(_) | Self::Nested(_) | Self::Points(_)
        )
    }

    /// Makes the values of a list the first of its [`Self::Parts`].
    pub fn start_parts(&mut self) {
        match std::mem::replace(self, Self::List(None)) {
            Self::Listed(column) => *self = Self::Parts(vec![*column]),
            other => *self = other,
        }
    }

    /// How many values its result is worked out from, each time it is asked for: of a state that keeps its values, all
    /// of them. `None` for a user-defined aggregate, whose function alone knows.
    pub fn values_per_result(&self) -> Option<usize> {
        match self {
            Self::Rows(values) | Self::List(Some(values)) => Some(values.len()),
            Self::Quantile(kept) => Some(kept.len()),
            Self::Listed(column) => Some(column.len()),
            Self::Parts(parts) => Some(parts.iter().map(KeptColumn::len).sum()),
            Self::Nested(values) => Some(values.len()),
            Self::Points(points) => Some(points.len()),
            Self::Joined(joined) => Some(joined.len() / 16 + 1),
            Self::Counted(counted) => Some(counted.len()),
            Self::Folding(_) => Some(256),
            Self::User(_) => None,
            _ => Some(1),
        }
    }
}

/// The states of one aggregate in the groups of a hash aggregate, in the order of the groups: the counts of `count`
/// and `count(*)` as numbers, as C++ keeps them (an `int64_t` per group in its rows), so that a group's count takes
/// 8 bytes rather than an [`AggregateState`]'s 32; the sums of `sum` and `avg` as sums, without the tag of a state
/// that each row would check; the states of the others as they are. What has no way of its own to work on counts or
/// sums takes them as states ([`Self::states_mut`]), and the list stays that way.
#[derive(Debug, Clone)]
pub enum StateList {
    Counts(Vec<i64>),
    IntegerSums(Vec<IntegerSum>),
    /// the sums of a `sum` or `avg` of BOOLEANs, SMALLINTs and DECIMALs of a SMALLINT, in 64 bits as C++ keeps them
    /// (`SumState<int64_t>`, `AvgState<int64_t>`, see [`narrow_sum`]): 16 bytes a group rather than 32
    NarrowSums(Vec<IntegerSum<i64>>),
    DoubleSums(Vec<DoubleSum>),
    /// the least or greatest values of a `min` or `max` of numbers, dates, times and timestamps, as the order keys of
    /// their values ([`ExtremeKey`]), `None` before a group's first value: C++'s `MinMaxState<T>`, compared as it
    /// is, rather than an [`AggregateState::Extreme`] behind a pointer with a sort key of bytes
    Extremes(Vec<Option<u128>>, ExtremeOf),
    /// those of floating point numbers, booleans, intervals and texts, as the values themselves, as a key would not
    /// say which of those that compare equal it is of
    Values(ValueList, ExtremeOf),
    /// the rows of an `arg_min` or `arg_max` whose second argument is of a type of `Extremes`, as its order key, and
    /// whose first is of a fixed width, as its bits ([`BestRow`]): C++'s `ArgMinMaxState<A, B>`, rather than an
    /// [`AggregateState::Best`] behind a pointer with a sort key of bytes (and of a VARCHAR, BLOB or STRUCT first
    /// argument, kept as bytes, or a BLOB second argument, the sort key of an ORDER BY of several)
    Bests(BestList, BestOf),
    States(Vec<AggregateState>),
}

/// The row of a group of an `arg_min` or `arg_max` in a [`StateList::Bests`]: its second argument as a key
/// ([`BestKey`]), its first argument ([`BestArg`]), and which of them it has. The default is a group before its first
/// row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BestRow<A = u128, K = u128> {
    key: K,
    arg: A,
    flags: u8,
}

impl<A: BestArg, K: BestKey> BestRow<A, K> {
    /// it has a row
    const ROW: u8 = 1;
    /// the row has a second argument (a key)
    const KEYED: u8 = 2;
    /// the row has a first argument
    const ARG: u8 = 4;

    fn new(key: Option<K>, arg: Option<A>) -> Self {
        Self {
            flags: Self::ROW | if key.is_some() { Self::KEYED } else { 0 } | if arg.is_some() { Self::ARG } else { 0 },
            key: key.unwrap_or_default(),
            arg: arg.unwrap_or_default(),
        }
    }

    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    fn key(&self) -> Option<&K> {
        self.has(Self::KEYED).then_some(&self.key)
    }

    /// The first argument of the row, if it has a row and the row has one.
    fn arg(&self) -> Option<&A> {
        (self.has(Self::ROW) && self.has(Self::ARG)).then_some(&self.arg)
    }

    /// Whether a row takes this one's place ([`beats`]) whose key, if it has one, orders against this one's key as
    /// `order` says: a row beats none, a key no key, and of equal keys the one there stays.
    fn beaten_by(&self, keyed: bool, order: impl FnOnce(&K) -> std::cmp::Ordering, greatest: bool) -> bool {
        if !self.has(Self::ROW) {
            return true;
        }
        match (keyed, self.key()) {
            (true, Some(have)) => order(have) == if greatest { Greater } else { Less },
            (true, None) => true,
            (false, _) => false,
        }
    }
}

/// How a [`BestRow`] keeps its first argument: as the bits of a value of a type that [`fits_in_bits`] (`u128`), or as
/// bytes (`Box<[u8]>`): those of a VARCHAR or BLOB, or a STRUCT of fixed-width values and strings packed
/// ([`pack_row`]).
pub trait BestArg: Clone + Default + std::fmt::Debug + PartialEq {
    /// Whether a copy costs enough that a chunk takes only each group's last winner.
    const COSTLY: bool;
    /// The first arguments of a chunk, as [`Self::valid`] and [`Self::take`] read them.
    type Chunk;
    fn chunk(input: &Vector, count: usize) -> Self::Chunk;
    fn valid(chunk: &Self::Chunk, row: usize) -> bool;
    /// The argument of row `row`, which is [`Self::valid`].
    fn take(chunk: &Self::Chunk, row: usize) -> Self;
    /// `args` into rows `0..` of `column`, NULL where `None`.
    fn write(column: &mut Vector, args: &[Option<&Self>]);
}

/// How a [`BestRow`] keeps its second argument: as the order key of a value of a type [`ordered_as_stored`]
/// (`u128`), or as the bytes of a BLOB (the sort key `create_sort_key` makes of several), which order as they
/// compare (`Box<[u8]>`).
pub trait BestKey: Clone + Default + std::fmt::Debug + PartialEq + Ord {
    const COSTLY: bool;
    type Chunk;
    fn chunk(by: &Vector, count: usize) -> Self::Chunk;
    fn valid(chunk: &Self::Chunk, row: usize) -> bool;
    /// The key of row `row` (which is valid) against `have`.
    fn order(chunk: &Self::Chunk, row: usize, have: &Self) -> std::cmp::Ordering;
    /// The key of row `row` against that of row `other` (both valid).
    fn order_rows(chunk: &Self::Chunk, row: usize, other: usize) -> std::cmp::Ordering;
    fn take(chunk: &Self::Chunk, row: usize) -> Self;
    fn write(column: &mut Vector, keys: &[Option<&Self>]);
}

/// What the states of a [`StateList::Bests`] are of: the STRUCT the two arguments are packed in, whether the greatest
/// key wins, and which rows count.
#[derive(Debug, Clone, PartialEq)]
pub struct BestOf {
    input: LogicalType,
    greatest: bool,
    which: ArgRows,
}

/// The states of a [`StateList::Bests`], by how they keep their arguments ([`BestArg`], [`BestKey`]).
#[derive(Debug, Clone)]
pub enum BestList {
    Numbers(Vec<BestRow<u128, u128>>),
    Bytes(Vec<BestRow<Bytes, u128>>),
    NumbersBySortKey(Vec<BestRow<u128, Bytes>>),
    BytesBySortKey(Vec<BestRow<Bytes, Bytes>>),
}

/// The bytes a [`BestRow`] keeps of a value: a string, a STRUCT packed ([`pack_row`]), or a sort key.
type Bytes = Box<[u8]>;

/// The same expression on the vector of whichever kind of [`BestList`] it is.
macro_rules! each_best {
    ($list:expr, $v:ident => $e:expr) => {
        match $list {
            BestList::Numbers($v) => $e,
            BestList::Bytes($v) => $e,
            BestList::NumbersBySortKey($v) => $e,
            BestList::BytesBySortKey($v) => $e,
        }
    };
}

/// A [`BestList`] of the same kind, of the vector the expression makes of the vector of this one.
macro_rules! map_best {
    ($list:expr, $v:ident => $e:expr) => {
        match $list {
            BestList::Numbers($v) => BestList::Numbers($e),
            BestList::Bytes($v) => BestList::Bytes($e),
            BestList::NumbersBySortKey($v) => BestList::NumbersBySortKey($e),
            BestList::BytesBySortKey($v) => BestList::BytesBySortKey($e),
        }
    };
}

/// The expression on the vectors of two [`BestList`]s of the same kind (those of one aggregate), `$other` for two of
/// different kinds.
macro_rules! both_best {
    ($a:expr, $b:expr, $x:ident, $y:ident => $e:expr, $other:expr) => {
        match ($a, $b) {
            (BestList::Numbers($x), BestList::Numbers($y)) => $e,
            (BestList::Bytes($x), BestList::Bytes($y)) => $e,
            (BestList::NumbersBySortKey($x), BestList::NumbersBySortKey($y)) => $e,
            (BestList::BytesBySortKey($x), BestList::BytesBySortKey($y)) => $e,
            _ => $other,
        }
    };
}

macro_rules! best_list_from {
    ($($variant:ident: $a:ty, $k:ty;)*) => {$(
        impl From<Vec<BestRow<$a, $k>>> for BestList {
            fn from(rows: Vec<BestRow<$a, $k>>) -> Self {
                BestList::$variant(rows)
            }
        }
    )*};
}

best_list_from! {
    Numbers: u128, u128;
    Bytes: Box<[u8]>, u128;
    NumbersBySortKey: u128, Box<[u8]>;
    BytesBySortKey: Box<[u8]>, Box<[u8]>;
}

/// The states of a [`StateList::Values`], by the type of their values ([`ExtremeValue`]), `None` before a group's first.
#[derive(Debug, Clone)]
pub enum ValueList {
    Floats(Vec<Option<f32>>),
    Doubles(Vec<Option<f64>>),
    Booleans(Vec<Option<bool>>),
    Intervals(Vec<Option<Interval>>),
    Texts(Vec<Option<ExtremeText>>),
}

/// The same expression on the vector of whichever kind of [`ValueList`] it is.
macro_rules! each_value {
    ($list:expr, $v:ident => $e:expr) => {
        match $list {
            ValueList::Floats($v) => $e,
            ValueList::Doubles($v) => $e,
            ValueList::Booleans($v) => $e,
            ValueList::Intervals($v) => $e,
            ValueList::Texts($v) => $e,
        }
    };
}

/// A [`ValueList`] of the same kind, of the vector the expression makes of the vector of this one.
macro_rules! map_value {
    ($list:expr, $v:ident => $e:expr) => {
        match $list {
            ValueList::Floats($v) => ValueList::Floats($e),
            ValueList::Doubles($v) => ValueList::Doubles($e),
            ValueList::Booleans($v) => ValueList::Booleans($e),
            ValueList::Intervals($v) => ValueList::Intervals($e),
            ValueList::Texts($v) => ValueList::Texts($e),
        }
    };
}

/// The expression on the vectors of two [`ValueList`]s of one aggregate, which are of the same kind.
macro_rules! both_values {
    ($a:expr, $b:expr, $x:ident, $y:ident => $e:expr) => {
        match ($a, $b) {
            (ValueList::Floats($x), ValueList::Floats($y)) => $e,
            (ValueList::Doubles($x), ValueList::Doubles($y)) => $e,
            (ValueList::Booleans($x), ValueList::Booleans($y)) => $e,
            (ValueList::Intervals($x), ValueList::Intervals($y)) => $e,
            (ValueList::Texts($x), ValueList::Texts($y)) => $e,
            _ => unreachable!("the states of one aggregate"),
        }
    };
}

/// A value a [`ValueList`] keeps of a group.
trait ExtremeValue: Clone {
    /// Whether it takes the place of `have`: of equal ones the first stays.
    fn beats(&self, have: &Self, least: bool) -> bool;

    /// The values of `input` into the least (`least`) or greatest of the groups of their rows.
    fn update<R: GroupedRows + ?Sized>(
        input: &Vector,
        count: usize,
        rows: &R,
        values: &mut [Option<Self>],
        least: bool,
    );

    /// Writes `values` into rows `0..` of `column`.
    fn write(column: &mut Vector, values: &[Option<Self>]);

    /// The value of row 0 of `vector`, which is flat and not NULL there.
    fn read(vector: &Vector) -> Self;
}

macro_rules! native_extreme_value {
    ($($t:ty),*) => {$(
        impl ExtremeValue for $t {
            #[inline]
            fn beats(&self, have: &Self, least: bool) -> bool {
                // `DuckOrd` orders as the sort keys do: a NaN is the greatest, and -0.0 is 0.0
                self.duck_cmp(have) == if least { Less } else { Greater }
            }

            fn update<R: GroupedRows + ?Sized>(
                input: &Vector,
                count: usize,
                rows: &R,
                values: &mut [Option<Self>],
                least: bool,
            ) {
                let u = input.to_unified(count);
                let data = u.data::<Self>();
                for (row, group) in rows.pairs() {
                    let index = u.sel.get(row);
                    if !u.validity.is_valid(index) {
                        continue;
                    }
                    let value = data[index];
                    let slot = &mut values[group];
                    if slot.is_none_or(|have| value.beats(&have, least)) {
                        *slot = Some(value);
                    }
                }
            }

            fn write(column: &mut Vector, values: &[Option<Self>]) {
                for (slot, value) in column.data_mut::<Self>().iter_mut().zip(values) {
                    if let Some(value) = value {
                        *slot = *value;
                    }
                }
                let validity = column.validity_mut();
                for (row, value) in values.iter().enumerate() {
                    if value.is_none() {
                        validity.set_invalid(row);
                    }
                }
            }

            fn read(vector: &Vector) -> Self {
                vector.data::<Self>()[0]
            }
        }
    )*};
}

native_extreme_value!(f32, f64, bool, Interval);

/// The least or greatest text of a group, whose bytes order as its sort key does.
#[derive(Debug, Clone)]
pub struct ExtremeText {
    /// its first 8 bytes, zeros past its end, as a number that orders as they do: what most texts differ in
    head: u64,
    rest: TextRest,
}

/// The bytes of an [`ExtremeText`] after its first 8. Those of most texts are in the state itself: with many groups,
/// an allocation for each in every thread, freed by the thread that puts them together, takes longer than all else.
#[derive(Debug, Clone)]
enum TextRest {
    /// of a text of at most [`ExtremeText::INLINE`] bytes, zeros past its end, and the length of the whole text
    Inline(u8, [u8; ExtremeText::INLINE - 8]),
    /// of a longer one that was its group's first: `length` bytes from `start` on of those of all such texts of its
    /// chunk. A text that takes the place of another has its own ([`Self::Apart`]), so that at most the first text of
    /// each group stays there unused.
    Shared {
        bytes: Arc<Vec<u8>>,
        start: u32,
        length: u32,
    },
    Apart(Bytes),
    /// while [`ExtremeText::update`] goes through a chunk, the row of it whose text this is
    Row(u32),
}

impl PartialEq for ExtremeText {
    fn eq(&self, other: &Self) -> bool {
        self.head == other.head && self.length_and_rest() == other.length_and_rest()
    }
}

impl ExtremeText {
    /// The longest text with no bytes apart, which fills the 32 bytes of a state.
    const INLINE: usize = 30;

    /// The longest text that shares an allocation: copying the bytes of a longer one takes longer than allocating them.
    const SHARED: usize = 256;

    fn new(bytes: &[u8]) -> Self {
        let rest = &bytes[bytes.len().min(8)..];
        Self {
            head: Self::head_of(bytes),
            rest: if bytes.len() <= Self::INLINE {
                let mut inline = [0; Self::INLINE - 8];
                inline[..rest.len()].copy_from_slice(rest);
                TextRest::Inline(bytes.len() as u8, inline)
            } else {
                TextRest::Apart(Box::from(rest))
            },
        }
    }

    /// What it takes besides the 32 bytes of a state.
    fn bytes_apart(&self) -> usize {
        match &self.rest {
            TextRest::Inline(..) | TextRest::Row(_) => 0,
            TextRest::Shared { length, .. } => *length as usize,
            TextRest::Apart(bytes) => bytes.len(),
        }
    }

    #[inline]
    fn head_of(bytes: &[u8]) -> u64 {
        match bytes.first_chunk::<8>() {
            Some(head) => u64::from_be_bytes(*head),
            None => {
                let mut head = [0; 8];
                head[..bytes.len()].copy_from_slice(bytes);
                u64::from_be_bytes(head)
            }
        }
    }

    /// How many bytes it has, and those after the first 8.
    #[inline]
    fn length_and_rest(&self) -> (usize, &[u8]) {
        match &self.rest {
            TextRest::Inline(length, rest) => {
                let length = usize::from(*length);
                (length, &rest[..length.saturating_sub(8)])
            }
            TextRest::Shared { bytes, start, length } => {
                let rest = &bytes[*start as usize..][..*length as usize];
                (8 + rest.len(), rest)
            }
            TextRest::Apart(rest) => (8 + rest.len(), rest),
            TextRest::Row(_) => unreachable!("a text of the chunk at hand"),
        }
    }

    /// `bytes` in place of this text, in its allocation where that is as long.
    fn replace(&mut self, bytes: &[u8]) {
        if let TextRest::Apart(rest) = &mut self.rest
            && bytes.len() == 8 + rest.len()
        {
            rest.copy_from_slice(&bytes[8..]);
            self.head = Self::head_of(bytes);
        } else {
            *self = Self::new(bytes);
        }
    }

    /// Gives the texts of `groups` that are still those of rows of a chunk ([`TextRest::Row`]) their bytes, `text` of
    /// the row, all in one allocation.
    fn settle<'a>(values: &mut [Option<Self>], groups: &[usize], text: impl Fn(usize) -> &'a [u8]) {
        let row_of = |value: &Option<Self>| match value {
            Some(Self {
                rest: TextRest::Row(row),
                ..
            }) => Some(*row as usize),
            _ => None,
        };
        let rows = groups.iter().filter_map(|&group| row_of(&values[group]));
        let (count, length) = rows.fold((0, 0), |(count, length), row| (count + 1, length + text(row).len() - 8));
        if count < 2 || u32::try_from(length).is_err() {
            for &group in groups {
                if let Some(row) = row_of(&values[group]) {
                    values[group] = Some(Self::new(text(row)));
                }
            }
            return;
        }
        let mut bytes = Vec::with_capacity(length);
        let mut starts = Vec::with_capacity(count);
        for &group in groups {
            if let Some(row) = row_of(&values[group]) {
                starts.push((group, bytes.len() as u32));
                bytes.extend_from_slice(&text(row)[8..]);
            }
        }
        let ends = starts.iter().skip(1).map(|&(_, start)| start);
        let ends: Vec<u32> = ends.chain([bytes.len() as u32]).collect();
        let bytes = Arc::new(bytes);
        for ((group, start), end) in starts.into_iter().zip(ends) {
            if let Some(value) = &mut values[group] {
                value.rest = TextRest::Shared {
                    bytes: bytes.clone(),
                    start,
                    length: end - start,
                };
            }
        }
    }

    /// How a text of `bytes`, whose first 8 are those of this one, compares with it. Where they agree in all bytes one
    /// of them has, the shorter is less: zeros stand in the first 8 for those a text has not. `text` is that of a row
    /// of the chunk at hand, for a [`TextRest::Row`].
    fn order_after_head<'a>(&'a self, bytes: &[u8], text: impl Fn(usize) -> &'a [u8]) -> std::cmp::Ordering {
        let (length, rest) = match self.rest {
            TextRest::Row(row) => (text(row as usize).len(), &text(row as usize)[8..]),
            _ => self.length_and_rest(),
        };
        bytes[bytes.len().min(8)..]
            .cmp(rest)
            .then_with(|| bytes.len().cmp(&length))
    }
}

impl ExtremeValue for ExtremeText {
    fn beats(&self, have: &Self, least: bool) -> bool {
        let order = self.head.cmp(&have.head).then_with(|| {
            let ((length, rest), (have_length, have_rest)) = (self.length_and_rest(), have.length_and_rest());
            rest.cmp(have_rest).then(length.cmp(&have_length))
        });
        order == if least { Less } else { Greater }
    }

    fn update<R: GroupedRows + ?Sized>(
        input: &Vector,
        count: usize,
        rows: &R,
        values: &mut [Option<Self>],
        least: bool,
    ) {
        let wins = if least { Less } else { Greater };
        let u = input.to_unified(count);
        let strings = u.data::<StringT>();
        // the groups whose first text is of this chunk and long: the row of it until all rows are through, as a later
        // one may take its place
        let mut first: Vec<usize> = Vec::new();
        let is_long = |text: &[u8]| text.len() > Self::INLINE && text.len() <= Self::SHARED;
        let of_row = |text: &[u8], row: usize| Self {
            head: Self::head_of(text),
            rest: TextRest::Row(row as u32),
        };
        for (row, group) in rows.pairs() {
            let index = u.sel.get(row);
            if !u.validity.is_valid(index) {
                continue;
            }
            let slot = &mut values[group];
            let Some(have) = slot else {
                let text = u.str_at(row);
                *slot = Some(if is_long(text) {
                    first.push(group);
                    of_row(text, row)
                } else {
                    Self::new(text)
                });
                continue;
            };
            // what the string itself holds of its first bytes, and only of those that agree there the others
            let string = &strings[index];
            let order = match string.inlined_words() {
                Some((head, _)) => head.swap_bytes().cmp(&have.head),
                None => u32::from_be_bytes(string.prefix())
                    .cmp(&((have.head >> 32) as u32))
                    .then_with(|| Self::head_of(u.str_at(row)).cmp(&have.head)),
            };
            let order = order.then_with(|| have.order_after_head(u.str_at(row), |row| u.str_at(row)));
            if order == wins {
                let text = u.str_at(row);
                if matches!(have.rest, TextRest::Row(_)) && is_long(text) {
                    *have = of_row(text, row);
                } else {
                    have.replace(text);
                }
            }
        }
        if !first.is_empty() {
            Self::settle(values, &first, |row| u.str_at(row));
        }
    }

    fn write(column: &mut Vector, values: &[Option<Self>]) {
        column.write_strs(values.len(), |row, out| match &values[row] {
            Some(text) => {
                let (length, rest) = text.length_and_rest();
                out.extend_from_slice(&text.head.to_be_bytes()[..length.min(8)]);
                out.extend_from_slice(rest);
                true
            }
            None => false,
        });
    }

    fn read(vector: &Vector) -> Self {
        Self::new(vector.to_unified(1).str_at(0))
    }
}

impl ValueList {
    /// For the states of `function`, as [`ExtremeOf::of_function`] for those of the types it has no keys for.
    fn of_function(
        function: &AggregateFunction,
        argument: Option<&LogicalType>,
        return_type: &LogicalType,
        capacity: usize,
    ) -> Option<(Self, ExtremeOf)> {
        let ty = argument?;
        let least = ExtremeOf::least(function)?;
        if return_type != ty {
            return None;
        }
        let list = match ty.id() {
            LogicalTypeId::Float => Self::Floats(Vec::with_capacity(capacity)),
            LogicalTypeId::Double => Self::Doubles(Vec::with_capacity(capacity)),
            LogicalTypeId::Boolean => Self::Booleans(Vec::with_capacity(capacity)),
            LogicalTypeId::Interval => Self::Intervals(Vec::with_capacity(capacity)),
            LogicalTypeId::Varchar => Self::Texts(Vec::with_capacity(capacity)),
            _ => return None,
        };
        Some((list, ExtremeOf { ty: ty.clone(), least }))
    }
}

/// `combine_states` of two states of a [`ValueList`].
fn combine_value<V: ExtremeValue>(least: bool, into: &mut Option<V>, other: Option<V>) {
    if let Some(other) = other
        && into.as_ref().is_none_or(|have| other.beats(have, least))
    {
        *into = Some(other);
    }
}

/// What the states of a [`StateList::Extremes`] are of: the type of the values, and whether they are the least.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtremeOf {
    pub ty: LogicalType,
    pub least: bool,
}

/// A value of a type that orders as it is stored ([`ordered_as_stored`]), as a number that orders as the values do.
trait ExtremeKey: NativeType {
    fn key(self) -> u128;
    fn of_key(key: u128) -> Self;
}

macro_rules! signed_extreme_key {
    ($($t:ty),*) => {$(
        impl ExtremeKey for $t {
            fn key(self) -> u128 {
                // the sign bit flipped: the negative ones first, in order
                (self as i128 as u128) ^ (1 << 127)
            }
            fn of_key(key: u128) -> Self {
                (key ^ (1 << 127)) as i128 as $t
            }
        }
    )*};
}

macro_rules! unsigned_extreme_key {
    ($($t:ty),*) => {$(
        impl ExtremeKey for $t {
            fn key(self) -> u128 {
                self as u128
            }
            fn of_key(key: u128) -> Self {
                key as $t
            }
        }
    )*};
}

signed_extreme_key!(i8, i16, i32, i64, i128);
unsigned_extreme_key!(u8, u16, u32, u64, u128);

/// `$e` with `$t` the [`ExtremeKey`] type of physical type `$physical`, or `$other` for a type that has none.
macro_rules! by_extreme_type {
    ($physical:expr, $t:ident => $e:expr, $other:expr) => {
        match $physical {
            PhysicalType::Int8 => {
                type $t = i8;
                $e
            }
            PhysicalType::Int16 => {
                type $t = i16;
                $e
            }
            PhysicalType::Int32 => {
                type $t = i32;
                $e
            }
            PhysicalType::Int64 => {
                type $t = i64;
                $e
            }
            PhysicalType::Int128 => {
                type $t = i128;
                $e
            }
            PhysicalType::UInt8 => {
                type $t = u8;
                $e
            }
            PhysicalType::UInt16 => {
                type $t = u16;
                $e
            }
            PhysicalType::UInt32 => {
                type $t = u32;
                $e
            }
            PhysicalType::UInt64 => {
                type $t = u64;
                $e
            }
            PhysicalType::UInt128 => {
                type $t = u128;
                $e
            }
            _ => $other,
        }
    };
}

/// `combine_states` of two states of a [`StateList::Extremes`].
fn combine_extreme(least: bool, into: &mut Option<u128>, other: Option<u128>) {
    if let Some(other) = other
        && into.is_none_or(|have| if least { other < have } else { other > have })
    {
        *into = Some(other);
    }
}

/// The values of `keys` ([`ExtremeKey`]s of values of `ty`), `None` NULL, in a vector of type `ty`.
fn keys_vector(ty: &LogicalType, keys: &[Option<u128>]) -> Vector {
    let mut vector = Vector::new(ty.clone(), keys.len().max(1));
    by_extreme_type!(ty.physical_type(), T => {
        let data = vector.data_mut::<T>();
        for (slot, key) in data.iter_mut().zip(keys) {
            if let Some(key) = key {
                *slot = T::of_key(*key);
            }
        }
    }, unreachable!("a type with extreme keys"));
    let validity = vector.validity_mut();
    for (row, key) in keys.iter().enumerate() {
        if key.is_none() {
            validity.set_invalid(row);
        }
    }
    vector
}

/// The [`ExtremeKey`]s of the first `count` rows of `input`, a vector of a type [`ordered_as_stored`]; `None` NULL.
fn vector_keys(input: &Vector, count: usize) -> Vec<Option<u128>> {
    by_extreme_type!(input.physical_type(), T => each_as(input, count, T::key), unreachable!("a type with extreme keys"))
}

/// `number` of each of the first `count` rows of `input`, a vector of `T`s; `None` NULL.
fn each_as<T: NativeType>(input: &Vector, count: usize, number: impl Fn(T) -> u128) -> Vec<Option<u128>> {
    let u = input.to_unified(count);
    let data = u.data::<T>();
    (0..count)
        .map(|row| {
            let index = u.sel.get(row);
            u.validity.is_valid(index).then(|| number(data[index]))
        })
        .collect()
}

/// Whether the values of `ty` fit in the bits of a number ([`vector_bits`]): those of a fixed width.
fn fits_in_bits(ty: &LogicalType) -> bool {
    use PhysicalType::*;
    let physical = ty.physical_type();
    matches!(physical, Bool | Float | Double | Interval)
        || by_extreme_type!(physical, T => {
        let _ = std::mem::size_of::<T>();
        true
    }, false)
}

/// The bits of the first `count` rows of `input`, a vector of a type that [`fits_in_bits`]; `None` NULL. They say which
/// value it is, not how it orders.
fn vector_bits(input: &Vector, count: usize) -> Vec<Option<u128>> {
    match input.physical_type() {
        PhysicalType::Bool => each_as(input, count, |value: bool| u128::from(value)),
        PhysicalType::Float => each_as(input, count, |value: f32| u128::from(value.to_bits())),
        PhysicalType::Double => each_as(input, count, |value: f64| u128::from(value.to_bits())),
        PhysicalType::Interval => each_as(input, count, |value: Interval| {
            u128::from(value.months as u32)
                | u128::from(value.days as u32) << 32
                | u128::from(value.micros as u64) << 64
        }),
        _ => vector_keys(input, count),
    }
}

/// Writes the values whose [`vector_bits`] `args` are into rows `0..` of `column`.
fn write_bits(column: &mut Vector, args: &[Option<&u128>]) {
    match column.physical_type() {
        PhysicalType::Bool => write_as(column, args, |bits| bits != 0),
        PhysicalType::Float => write_as(column, args, |bits| f32::from_bits(bits as u32)),
        PhysicalType::Double => write_as(column, args, |bits| f64::from_bits(bits as u64)),
        PhysicalType::Interval => write_as(column, args, |bits| Interval {
            months: bits as u32 as i32,
            days: (bits >> 32) as u32 as i32,
            micros: (bits >> 64) as u64 as i64,
        }),
        _ => write_keys(column, args),
    }
}

/// Writes `args` (order keys of values of the column's type, [`ExtremeKey`]) into rows `0..` of `column`.
fn write_keys(column: &mut Vector, args: &[Option<&u128>]) {
    by_extreme_type!(column.physical_type(), T => write_as(column, args, T::of_key), unreachable!("a type with extreme keys"));
}

/// Writes `value` of each of `args` into rows `0..` of `column`, a vector of `T`s, NULL where `None`.
fn write_as<T: NativeType>(column: &mut Vector, args: &[Option<&u128>], value: impl Fn(u128) -> T) {
    for (slot, arg) in column.data_mut::<T>().iter_mut().zip(args) {
        if let Some(arg) = arg {
            *slot = value(**arg);
        }
    }
    let validity = column.validity_mut();
    for (row, arg) in args.iter().enumerate() {
        if arg.is_none() {
            validity.set_invalid(row);
        }
    }
}

/// Writes `bytes` into rows `0..` of `column`, a VARCHAR or BLOB, or a STRUCT whose rows they pack ([`pack_row`]).
fn write_bytes(column: &mut Vector, bytes: &[Option<&[u8]>]) {
    if column.physical_type() == PhysicalType::Struct {
        unpack_rows(column, bytes);
        return;
    }
    for (row, arg) in bytes.iter().enumerate() {
        match arg {
            Some(arg) => column.set_str(row, arg),
            None => column.set_null(row, true),
        }
    }
}

impl BestArg for u128 {
    const COSTLY: bool = false;
    type Chunk = Vec<Option<u128>>;
    fn chunk(input: &Vector, count: usize) -> Self::Chunk {
        vector_bits(input, count)
    }
    fn valid(chunk: &Self::Chunk, row: usize) -> bool {
        chunk[row].is_some()
    }
    fn take(chunk: &Self::Chunk, row: usize) -> Self {
        chunk[row].unwrap_or_default()
    }
    fn write(column: &mut Vector, args: &[Option<&Self>]) {
        write_bits(column, args);
    }
}

/// The first arguments of a chunk kept as bytes: strings, or the fields of a STRUCT ([`pack_row`]).
pub enum BytesChunk {
    Strings(pintaildb_common::vector::UnifiedFormat),
    Rows(
        pintaildb_common::vector::UnifiedFormat,
        Vec<(PhysicalType, pintaildb_common::vector::UnifiedFormat)>,
    ),
}

impl BestArg for Box<[u8]> {
    const COSTLY: bool = true;
    type Chunk = BytesChunk;
    fn chunk(input: &Vector, count: usize) -> Self::Chunk {
        if input.physical_type() != PhysicalType::Struct {
            return BytesChunk::Strings(input.to_unified(count));
        }
        let mut input = input.clone();
        input.flatten(count);
        let fields = input
            .struct_children()
            .iter()
            .map(|field| (field.physical_type(), field.to_unified(count)))
            .collect();
        BytesChunk::Rows(input.to_unified(count), fields)
    }
    fn valid(chunk: &Self::Chunk, row: usize) -> bool {
        match chunk {
            BytesChunk::Strings(u) | BytesChunk::Rows(u, _) => u.is_valid(row),
        }
    }
    fn take(chunk: &Self::Chunk, row: usize) -> Self {
        match chunk {
            BytesChunk::Strings(u) => Box::from(u.str_at(row)),
            BytesChunk::Rows(_, fields) => pack_row(fields, row),
        }
    }
    fn write(column: &mut Vector, args: &[Option<&Self>]) {
        let args: Vec<Option<&[u8]>> = args.iter().map(|arg| arg.map(|arg| &**arg)).collect();
        write_bytes(column, &args);
    }
}

impl BestKey for u128 {
    const COSTLY: bool = false;
    type Chunk = Vec<Option<u128>>;
    fn chunk(by: &Vector, count: usize) -> Self::Chunk {
        vector_keys(by, count)
    }
    fn valid(chunk: &Self::Chunk, row: usize) -> bool {
        chunk[row].is_some()
    }
    fn order(chunk: &Self::Chunk, row: usize, have: &Self) -> std::cmp::Ordering {
        chunk[row].unwrap_or_default().cmp(have)
    }
    fn order_rows(chunk: &Self::Chunk, row: usize, other: usize) -> std::cmp::Ordering {
        chunk[row].cmp(&chunk[other])
    }
    fn take(chunk: &Self::Chunk, row: usize) -> Self {
        chunk[row].unwrap_or_default()
    }
    fn write(column: &mut Vector, keys: &[Option<&Self>]) {
        write_keys(column, keys);
    }
}

impl BestKey for Box<[u8]> {
    const COSTLY: bool = true;
    type Chunk = pintaildb_common::vector::UnifiedFormat;
    fn chunk(by: &Vector, count: usize) -> Self::Chunk {
        by.to_unified(count)
    }
    fn valid(chunk: &Self::Chunk, row: usize) -> bool {
        chunk.is_valid(row)
    }
    fn order(chunk: &Self::Chunk, row: usize, have: &Self) -> std::cmp::Ordering {
        chunk.str_at(row).cmp(have)
    }
    fn order_rows(chunk: &Self::Chunk, row: usize, other: usize) -> std::cmp::Ordering {
        chunk.str_at(row).cmp(chunk.str_at(other))
    }
    fn take(chunk: &Self::Chunk, row: usize) -> Self {
        Box::from(chunk.str_at(row))
    }
    fn write(column: &mut Vector, keys: &[Option<&Self>]) {
        let keys: Vec<Option<&[u8]>> = keys.iter().map(|key| key.map(|key| &**key)).collect();
        write_bytes(column, &keys);
    }
}

/// `$e` with `$t` the type of the values of physical type `$physical` that [`pack_row`] keeps as their bytes, or
/// `$other` for one it does not.
macro_rules! by_packed_type {
    ($physical:expr, $t:ident => $e:expr, $other:expr) => {
        match $physical {
            PhysicalType::Int8 => {
                type $t = i8;
                $e
            }
            PhysicalType::Int16 => {
                type $t = i16;
                $e
            }
            PhysicalType::Int32 => {
                type $t = i32;
                $e
            }
            PhysicalType::Int64 => {
                type $t = i64;
                $e
            }
            PhysicalType::Int128 => {
                type $t = i128;
                $e
            }
            PhysicalType::UInt8 => {
                type $t = u8;
                $e
            }
            PhysicalType::UInt16 => {
                type $t = u16;
                $e
            }
            PhysicalType::UInt32 => {
                type $t = u32;
                $e
            }
            PhysicalType::UInt64 => {
                type $t = u64;
                $e
            }
            PhysicalType::UInt128 => {
                type $t = u128;
                $e
            }
            PhysicalType::Float => {
                type $t = f32;
                $e
            }
            PhysicalType::Double => {
                type $t = f64;
                $e
            }
            _ => $other,
        }
    };
}

/// Whether [`pack_row`] keeps the values of `ty`: those of a fixed width (numbers, dates, times, BOOLEANs, INTERVALs)
/// and strings, not nested ones.
fn packs(ty: &LogicalType) -> bool {
    use PhysicalType::*;
    match ty.physical_type() {
        Bool | Interval => true,
        Varchar => !matches!(ty.id(), LogicalTypeId::Bit),
        physical => by_packed_type!(physical, T => { let _ = std::mem::size_of::<T>(); true }, false),
    }
}

/// Row `row` of the fields of a STRUCT as bytes: for each field a byte that says whether it is NULL, then the bytes of
/// its value: those of a number, or a length (4 bytes) and the bytes of a string.
fn pack_row(fields: &[(PhysicalType, pintaildb_common::vector::UnifiedFormat)], row: usize) -> Box<[u8]> {
    let mut out = Vec::with_capacity(fields.len() * 9);
    for (physical, u) in fields {
        let index = u.sel.get(row);
        if !u.validity.is_valid(index) {
            out.push(0);
            continue;
        }
        out.push(1);
        match physical {
            PhysicalType::Bool => out.push(u8::from(u.data::<bool>()[index])),
            PhysicalType::Interval => {
                let interval = u.data::<Interval>()[index];
                out.extend_from_slice(&interval.months.to_le_bytes());
                out.extend_from_slice(&interval.days.to_le_bytes());
                out.extend_from_slice(&interval.micros.to_le_bytes());
            }
            PhysicalType::Varchar => {
                let bytes = u.str_at(row);
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(bytes);
            }
            physical => by_packed_type!(physical, T => out.extend_from_slice(&u.data::<T>()[index].to_le_bytes()),
                unreachable!("a type pack_row keeps")),
        }
    }
    out.into_boxed_slice()
}

/// The rows [`pack_row`] made, into rows `0..` of `column`, a STRUCT of their fields; NULL where `None`.
fn unpack_rows(column: &mut Vector, rows: &[Option<&[u8]>]) {
    let field_count = column.struct_children().len();
    // the bytes of each field's value in each row
    let mut fields: Vec<Vec<Option<&[u8]>>> = (0..field_count).map(|_| Vec::with_capacity(rows.len())).collect();
    let physicals: Vec<PhysicalType> = column.struct_children().iter().map(Vector::physical_type).collect();
    for row in rows {
        let Some(row) = row else {
            fields.iter_mut().for_each(|field| field.push(None));
            continue;
        };
        let mut at = 0;
        for (field, physical) in fields.iter_mut().zip(&physicals) {
            let valid = row[at] != 0;
            at += 1;
            if !valid {
                field.push(None);
                continue;
            }
            let width = match physical {
                PhysicalType::Bool => 1,
                PhysicalType::Interval => 16,
                PhysicalType::Varchar => {
                    let length = u32::from_le_bytes(row[at..at + 4].try_into().expect("a length")) as usize;
                    at += 4;
                    length
                }
                physical => by_packed_type!(physical, T => std::mem::size_of::<T>(), unreachable!("a packed type")),
            };
            field.push(Some(&row[at..at + width]));
            at += width;
        }
    }
    for (child, (values, physical)) in column
        .struct_children_mut()
        .iter_mut()
        .zip(fields.iter().zip(&physicals))
    {
        match physical {
            PhysicalType::Varchar => {
                for (row, value) in values.iter().enumerate() {
                    match value {
                        Some(bytes) => child.set_str(row, bytes),
                        None => child.set_null(row, true),
                    }
                }
                continue;
            }
            PhysicalType::Bool => {
                let data = child.data_mut::<bool>();
                for (slot, value) in data.iter_mut().zip(values) {
                    if let Some(bytes) = value {
                        *slot = bytes[0] != 0;
                    }
                }
            }
            PhysicalType::Interval => {
                let data = child.data_mut::<Interval>();
                for (slot, value) in data.iter_mut().zip(values) {
                    if let Some(bytes) = value {
                        slot.months = i32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes"));
                        slot.days = i32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes"));
                        slot.micros = i64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
                    }
                }
            }
            physical => by_packed_type!(*physical, T => {
                let data = child.data_mut::<T>();
                for (slot, value) in data.iter_mut().zip(values) {
                    if let Some(bytes) = value {
                        *slot = T::from_le_bytes((*bytes).try_into().expect("the bytes of a value"));
                    }
                }
            }, unreachable!("a packed type")),
        }
        let validity = child.validity_mut();
        for (row, value) in values.iter().enumerate() {
            if value.is_none() {
                validity.set_invalid(row);
            }
        }
    }
    for (row, value) in rows.iter().enumerate() {
        if value.is_none() {
            column.set_null(row, true);
        }
    }
}

impl BestOf {
    /// For the states of `function` of an argument of type `argument` and a result of type `return_type`: an
    /// `arg_min` or `arg_max` (or a variant) of two arguments, packed in a STRUCT, whose first is its result, its
    /// states as the types of its arguments let a [`BestList`] keep them; `None` for the others.
    fn of_function(
        function: &AggregateFunction,
        argument: Option<&LogicalType>,
        return_type: &LogicalType,
        capacity: usize,
    ) -> Option<(BestList, Self)> {
        let input = argument?;
        let (greatest, which) = arg_extreme_of(function.kind)?;
        if function.user.is_some() || input.id() != LogicalTypeId::Struct {
            return None;
        }
        let [(_, arg), (_, by)] = input.struct_children() else {
            return None;
        };
        if arg != return_type {
            return None;
        }
        let bytes = matches!(arg.id(), LogicalTypeId::Varchar | LogicalTypeId::Blob)
            && arg.physical_type() == PhysicalType::Varchar
            || arg.id() == LogicalTypeId::Struct && arg.struct_children().iter().all(|(_, field)| packs(field));
        let list = match (
            fits_in_bits(arg),
            bytes,
            ordered_as_stored(by),
            by.id() == LogicalTypeId::Blob,
        ) {
            (true, _, true, _) => BestList::Numbers(Vec::with_capacity(capacity)),
            (false, true, true, _) => BestList::Bytes(Vec::with_capacity(capacity)),
            (true, _, false, true) => BestList::NumbersBySortKey(Vec::with_capacity(capacity)),
            (false, true, false, true) => BestList::BytesBySortKey(Vec::with_capacity(capacity)),
            _ => return None,
        };
        let of = Self {
            input: input.clone(),
            greatest,
            which,
        };
        Some((list, of))
    }

    fn arg_type(&self) -> &LogicalType {
        &self.input.struct_children()[0].1
    }

    fn by_type(&self) -> &LogicalType {
        &self.input.struct_children()[1].1
    }

    /// `combine_states` of two of its states: `other` in place of `into` where it beats it, so of equal keys the
    /// left stays, as C++ combines `ArgMinMaxState`s.
    fn combine<A: BestArg, K: BestKey>(&self, into: &mut BestRow<A, K>, other: BestRow<A, K>) {
        if !other.has(BestRow::<A, K>::ROW) {
            return;
        }
        let key = other.key().cloned();
        if into.beaten_by(
            key.is_some(),
            |have| key.as_ref().map_or(Equal, |key| key.cmp(have)),
            self.greatest,
        ) {
            *into = other;
        }
    }

    /// The rows of `input` (the packed arguments) into the states of their groups: `ArgMinMaxBase::Operation`. A
    /// row's arguments are copied only when the row wins; where that costs, only the last winner of each group in the
    /// chunk, so that a group whose rows come in the order of the key copies one, not each.
    fn update<A: BestArg, K: BestKey, R: GroupedRows + ?Sized>(
        &self,
        input: &Vector,
        count: usize,
        rows: &R,
        states: &mut [BestRow<A, K>],
    ) {
        let mut input = input.clone();
        input.flatten(count);
        let [arg, by] = input.struct_children() else {
            unreachable!("the two arguments of an arg_min or arg_max");
        };
        let (args, keys) = (A::chunk(arg, count), K::chunk(by, count));
        let greatest = self.greatest;
        let wins = |order: std::cmp::Ordering| order == if greatest { Greater } else { Less };
        let costly = A::COSTLY || K::COSTLY;
        let mut winners: hashbrown::HashMap<usize, usize> = hashbrown::HashMap::new();
        for (row, group) in rows.pairs() {
            let keyed = K::valid(&keys, row);
            let valid = A::valid(&args, row);
            let counts = match self.which {
                ArgRows::Both => keyed && valid,
                ArgRows::Keyed => keyed,
                ArgRows::KeyedElseFirst => true,
            };
            if !counts {
                continue;
            }
            if costly && let Some(winner) = winners.get_mut(&group) {
                let beats = match (keyed, K::valid(&keys, *winner)) {
                    (true, true) => wins(K::order_rows(&keys, row, *winner)),
                    (true, false) => true,
                    (false, _) => false,
                };
                if beats {
                    *winner = row;
                }
                continue;
            }
            let slot = &mut states[group];
            if slot.beaten_by(keyed, |have| K::order(&keys, row, have), greatest) {
                if costly {
                    winners.insert(group, row);
                } else {
                    *slot = BestRow::new(keyed.then(|| K::take(&keys, row)), valid.then(|| A::take(&args, row)));
                }
            }
        }
        for (group, row) in winners {
            let (keyed, valid) = (K::valid(&keys, row), A::valid(&args, row));
            states[group] = BestRow::new(keyed.then(|| K::take(&keys, row)), valid.then(|| A::take(&args, row)));
        }
    }

    /// The results of `states` (the first argument of each row; NULL where there is none) into `column`.
    fn finalize<A: BestArg, K: BestKey>(&self, states: &[BestRow<A, K>], column: &mut Vector) {
        let args: Vec<Option<&A>> = states.iter().map(BestRow::arg).collect();
        A::write(column, &args);
    }

    /// Of `states`, a [`BestList`] of these arguments: whether it keeps it ([`Self::of_state`] of each), with it pushed.
    fn push(&self, list: &mut BestList, state: &AggregateState) -> bool {
        each_best!(list, rows => match self.of_state(state) {
            Some(row) => {
                rows.push(row);
                true
            }
            None => false,
        })
    }

    /// `state` combined into state `index` of `list`; false, with nothing done, for a state it doesn't keep.
    fn combine_at(&self, list: &mut BestList, index: usize, state: &AggregateState) -> bool {
        each_best!(list, rows => match self.of_state(state) {
            Some(row) => {
                self.combine(&mut rows[index], row);
                true
            }
            None => false,
        })
    }

    /// The states of `rows` as [`AggregateState::Best`]s, or the initial state of a group with no row.
    fn states<A: BestArg, K: BestKey>(&self, rows: &[BestRow<A, K>]) -> Vec<AggregateState> {
        let mut states = Vec::with_capacity(rows.len());
        for rows in rows.chunks(STANDARD_VECTOR_SIZE) {
            let args: Vec<Option<&A>> = rows
                .iter()
                .map(|r| r.has(BestRow::<A, K>::ARG).then_some(&r.arg))
                .collect();
            let keys: Vec<Option<&K>> = rows.iter().map(BestRow::key).collect();
            let mut by = Vector::new(self.by_type().clone(), rows.len().max(1));
            K::write(&mut by, &keys);
            let sort_keys = value_keys(&by, rows.len()).expect("the sort keys of keys");
            let mut arg = Vector::new(self.arg_type().clone(), rows.len().max(1));
            A::write(&mut arg, &args);
            let mut packed = Vector::new(self.input.clone(), rows.len().max(1));
            {
                let children = packed.struct_children_mut();
                children[0] = arg;
                children[1] = by;
            }
            for (row, (best, sort_key)) in rows.iter().zip(sort_keys).enumerate() {
                states.push(if best.has(BestRow::<A, K>::ROW) {
                    AggregateState::Best(Box::new((best.key().map(|_| sort_key), packed.get_value(row))))
                } else {
                    AggregateState::Rows(Vec::new())
                });
            }
        }
        states
    }

    /// The row of an [`AggregateState::Best`] (or of the initial state) of arguments of these types; `None` for
    /// another state.
    fn of_state<A: BestArg, K: BestKey>(&self, state: &AggregateState) -> Option<BestRow<A, K>> {
        let best = match state {
            AggregateState::Rows(rows) if rows.is_empty() => return Some(BestRow::default()),
            AggregateState::Best(best) => best,
            _ => return None,
        };
        let (key, value) = (&best.0, &best.1);
        if *value.logical_type() != self.input || value.is_null() {
            return None;
        }
        let mut one = Vector::new(self.input.clone(), 1);
        one.set_value(0, value).ok()?;
        one.flatten(1);
        let [arg, by] = one.struct_children() else {
            return None;
        };
        let args = A::chunk(arg, 1);
        let arg = A::valid(&args, 0).then(|| A::take(&args, 0));
        let keys = K::chunk(by, 1);
        // (the sort key says whether the row counts as keyed; its second argument then is not NULL)
        let by = if key.is_some() {
            Some(K::valid(&keys, 0).then(|| K::take(&keys, 0))?)
        } else {
            None
        };
        Some(BestRow::new(by, arg))
    }
}

impl ExtremeOf {
    /// For the states of `function` of an argument of type `argument` and a result of type `return_type`: a `min`
    /// or `max` of one argument that orders as it is stored, and is its result.
    fn of_function(
        function: &AggregateFunction,
        argument: Option<&LogicalType>,
        return_type: &LogicalType,
    ) -> Option<Self> {
        let ty = argument?;
        let least = Self::least(function)?;
        // (each of those is stored as an integer of a type with keys)
        (ordered_as_stored(ty) && return_type == ty).then(|| Self { ty: ty.clone(), least })
    }

    /// Whether `function` is a `min` of one argument, or a `max`; `None` for the others.
    fn least(function: &AggregateFunction) -> Option<bool> {
        if function.user.is_some() || function.arguments.len() != 1 {
            return None;
        }
        match function.kind {
            AggregateKind::Min => Some(true),
            AggregateKind::Max => Some(false),
            _ => None,
        }
    }

    /// `values` as [`AggregateState::Extreme`]s.
    fn states_of_values<V: ExtremeValue>(&self, values: &[Option<V>]) -> Vec<AggregateState> {
        let mut states = Vec::with_capacity(values.len());
        for values in values.chunks(STANDARD_VECTOR_SIZE) {
            let mut vector = Vector::new(self.ty.clone(), values.len());
            V::write(&mut vector, values);
            let sort_keys = value_keys(&vector, values.len()).expect("the sort keys of values that compare");
            for (row, (value, sort_key)) in values.iter().zip(sort_keys).enumerate() {
                states.push(AggregateState::Extreme(
                    value.as_ref().map(|_| Box::new((sort_key, vector.get_value(row)))),
                ));
            }
        }
        states
    }

    /// The value of an [`AggregateState::Extreme`] of this type; `None` for another state.
    fn value_of_state<V: ExtremeValue>(&self, state: &AggregateState) -> Option<Option<V>> {
        let AggregateState::Extreme(extreme) = state else {
            return None;
        };
        let Some(extreme) = extreme else {
            return Some(None);
        };
        let value = &extreme.1;
        if value.is_null() || *value.logical_type() != self.ty {
            return None;
        }
        let mut one = Vector::new(self.ty.clone(), 1);
        one.set_value(0, value).ok()?;
        Some(Some(V::read(&one)))
    }

    /// The values of `keys`, `None` NULL, in a vector of their type.
    fn vector(&self, keys: &[Option<u128>]) -> Vector {
        keys_vector(&self.ty, keys)
    }

    /// The states of `keys` as [`AggregateState::Extreme`]s.
    fn states(&self, keys: &[Option<u128>]) -> Vec<AggregateState> {
        let mut states = Vec::with_capacity(keys.len());
        for keys in keys.chunks(STANDARD_VECTOR_SIZE) {
            let vector = self.vector(keys);
            let sort_keys = value_keys(&vector, keys.len()).expect("the sort keys of numbers");
            for (row, (key, sort_key)) in keys.iter().zip(sort_keys).enumerate() {
                states.push(AggregateState::Extreme(
                    key.map(|_| Box::new((sort_key, vector.get_value(row)))),
                ));
            }
        }
        states
    }

    /// The key of an [`AggregateState::Extreme`] of a value of this type; `None` for another state.
    fn of_state(&self, state: &AggregateState) -> Option<Option<u128>> {
        let AggregateState::Extreme(extreme) = state else {
            return None;
        };
        let Some(extreme) = extreme else {
            return Some(None);
        };
        let value = &extreme.1;
        if value.is_null() || *value.logical_type() != self.ty {
            return None;
        }
        let mut one = Vector::new(self.ty.clone(), 1);
        one.set_value(0, value).ok()?;
        by_extreme_type!(self.ty.physical_type(), T => Some(Some(one.data::<T>()[0].key())), None)
    }
}

/// The state of a `sum` or `avg` of integers or decimals in a [`StateList`]: an [`AggregateState::Integer`], whose sum
/// is kept in 128 bits, or in 64 for the arguments [`narrow_sum`] names.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IntegerSum<S = i128> {
    pub sum: S,
    pub count: u64,
}

/// What [`AggregateFunction::uncounted_values`] gives: how an aggregate adds a chunk's values to its states by slot.
pub enum UncountedValues<'a> {
    /// a count, which the rows by slot keep
    Nothing,
    Integers(&'a [i64], &'a mut [IntegerSum]),
    /// of a sum proven to stay in 64 bits
    Narrow(&'a [i64], &'a mut [IntegerSum<i64>]),
    Doubles(&'a [f64], &'a mut [DoubleSum]),
}

/// The state of a `sum` or `avg` of doubles in a [`StateList`]: an [`AggregateState::Double`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DoubleSum {
    pub sum: ExactSum,
    pub count: u64,
}

/// A state a [`StateList`] keeps as it is rather than as an [`AggregateState`]; its default is the initial state.
trait ListedState: Copy + Default {
    fn state(self) -> AggregateState;
    /// `None` for a state of another kind.
    fn of_state(state: &AggregateState) -> Option<Self>;
    /// `combine_states` of two of them.
    fn combine(&mut self, other: Self) -> Result<()>;
}

fn combine_overflow() -> Error {
    Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine")
}

impl ListedState for i64 {
    fn state(self) -> AggregateState {
        AggregateState::Count(self)
    }
    fn of_state(state: &AggregateState) -> Option<Self> {
        match state {
            AggregateState::Count(n) => Some(*n),
            _ => None,
        }
    }
    fn combine(&mut self, other: Self) -> Result<()> {
        *self = self.checked_add(other).ok_or_else(combine_overflow)?;
        Ok(())
    }
}

impl ListedState for IntegerSum {
    fn state(self) -> AggregateState {
        AggregateState::Integer {
            sum: self.sum,
            count: self.count,
        }
    }
    fn of_state(state: &AggregateState) -> Option<Self> {
        match state {
            AggregateState::Integer { sum, count } => Some(Self {
                sum: *sum,
                count: *count,
            }),
            _ => None,
        }
    }
    fn combine(&mut self, other: Self) -> Result<()> {
        self.sum = self.sum.checked_add(other.sum).ok_or_else(combine_overflow)?;
        self.count = self.count.checked_add(other.count).ok_or_else(combine_overflow)?;
        Ok(())
    }
}

impl ListedState for IntegerSum<i64> {
    fn state(self) -> AggregateState {
        AggregateState::Integer {
            sum: i128::from(self.sum),
            count: self.count,
        }
    }
    /// `None` for a sum past 64 bits too: the list then keeps its states as they are.
    fn of_state(state: &AggregateState) -> Option<Self> {
        match state {
            AggregateState::Integer { sum, count } => Some(Self {
                sum: i64::try_from(*sum).ok()?,
                count: *count,
            }),
            _ => None,
        }
    }
    fn combine(&mut self, other: Self) -> Result<()> {
        self.sum = self.sum.checked_add(other.sum).ok_or_else(combine_overflow)?;
        self.count = self.count.checked_add(other.count).ok_or_else(combine_overflow)?;
        Ok(())
    }
}

impl ListedState for DoubleSum {
    fn state(self) -> AggregateState {
        AggregateState::Double {
            sum: Box::new(self.sum),
            count: self.count,
        }
    }
    fn of_state(state: &AggregateState) -> Option<Self> {
        match state {
            AggregateState::Double { sum, count } => Some(Self {
                sum: **sum,
                count: *count,
            }),
            _ => None,
        }
    }
    fn combine(&mut self, other: Self) -> Result<()> {
        self.sum.combine(&other.sum);
        self.count = self.count.checked_add(other.count).ok_or_else(combine_overflow)?;
        Ok(())
    }
}

/// The same expression on the vector of whichever kind of list it is.
macro_rules! each_list {
    ($list:expr, $v:ident => $e:expr) => {
        match $list {
            StateList::Counts($v) => $e,
            StateList::IntegerSums($v) => $e,
            StateList::NarrowSums($v) => $e,
            StateList::DoubleSums($v) => $e,
            StateList::Extremes($v, _) => $e,
            StateList::Values(list, _) => each_value!(list, $v => $e),
            StateList::Bests(list, _) => each_best!(list, $v => $e),
            StateList::States($v) => $e,
        }
    };
}

/// A list of the same kind, of the vector the expression makes of the vector of this one.
macro_rules! map_list {
    ($list:expr, $v:ident => $e:expr) => {
        match $list {
            StateList::Counts($v) => StateList::Counts($e),
            StateList::IntegerSums($v) => StateList::IntegerSums($e),
            StateList::NarrowSums($v) => StateList::NarrowSums($e),
            StateList::DoubleSums($v) => StateList::DoubleSums($e),
            StateList::Extremes($v, of) => StateList::Extremes($e, of.clone()),
            StateList::Values(list, of) => StateList::Values(map_value!(list, $v => $e), of.clone()),
            StateList::Bests(list, of) => StateList::Bests(map_best!(list, $v => $e), of.clone()),
            StateList::States($v) => StateList::States($e),
        }
    };
}

/// The items of `source` into `counts.len()` vectors, item `i` into vector `to(i)`.
fn partition_vec<T>(source: Vec<T>, to: &impl Fn(usize) -> usize, counts: &[usize]) -> Vec<Vec<T>> {
    let mut lists: Vec<Vec<T>> = counts.iter().map(|&count| Vec::with_capacity(count)).collect();
    for (i, item) in source.into_iter().enumerate() {
        lists[to(i)].push(item);
    }
    lists
}

/// [`StateList::absorb`] of states kept as they are.
fn absorb_listed<T: Clone + Default>(
    merged: &mut Vec<T>,
    sourced: Vec<T>,
    chunks: &[(usize, bool)],
    targets: &[usize],
    before: usize,
    placed: &mut [bool],
    combine: impl Fn(&mut T, T) -> Result<()>,
) -> Result<()> {
    let mut sourced = sourced.into_iter();
    let mut first = 0;
    for &(count, whole) in chunks {
        let targets = &targets[first..first + count];
        first += count;
        if whole {
            placed[merged.len() - before..][..count].fill(true);
            merged.extend(sourced.by_ref().take(count));
            continue;
        }
        for (&target, source) in targets.iter().zip(sourced.by_ref()) {
            if target >= merged.len() {
                merged.resize(target, T::default());
                placed[target - before] = true;
                merged.push(source);
                continue;
            }
            let slot = &mut merged[target];
            if target >= before && !std::mem::replace(&mut placed[target - before], true) {
                *slot = source;
                continue;
            }
            combine(slot, source)?;
        }
    }
    Ok(())
}

/// [`absorb_listed`] of states of groups numbered as they come: a new group's id is the next of `merged`, any other
/// one's that of a group it has.
fn absorb_listed_in_order<T>(
    merged: &mut Vec<T>,
    sourced: Vec<T>,
    chunks: &[(usize, bool)],
    targets: &[usize],
    combine: impl Fn(&mut T, T) -> Result<()>,
) -> Result<()> {
    let mut sourced = sourced.into_iter();
    let mut first = 0;
    for &(count, whole) in chunks {
        let targets = &targets[first..first + count];
        first += count;
        if whole {
            merged.extend(sourced.by_ref().take(count));
            continue;
        }
        for (&target, source) in targets.iter().zip(sourced.by_ref()) {
            debug_assert!(target <= merged.len(), "a group numbered past the next");
            if target == merged.len() {
                merged.push(source);
            } else {
                combine(&mut merged[target], source)?;
            }
        }
    }
    Ok(())
}

/// [`absorb_listed_in_order`] of the states `ids` of `source`.
fn absorb_selected<T: Copy>(
    merged: &mut Vec<T>,
    source: &[T],
    ids: &[u32],
    chunks: &[(usize, bool)],
    targets: &[usize],
    combine: impl Fn(&mut T, T) -> Result<()>,
) -> Result<()> {
    let mut first = 0;
    for &(count, whole) in chunks {
        let range = first..first + count;
        first += count;
        let ids = &ids[range.clone()];
        if whole {
            merged.extend(ids.iter().map(|&id| source[id as usize]));
            continue;
        }
        for (&target, &id) in targets[range].iter().zip(ids) {
            debug_assert!(target <= merged.len(), "a group numbered past the next");
            let state = source[id as usize];
            if target == merged.len() {
                merged.push(state);
            } else {
                combine(&mut merged[target], state)?;
            }
        }
    }
    Ok(())
}

impl StateList {
    /// An empty list for the states of `kind`.
    pub fn new(kind: AggregateKind) -> Self {
        Self::with_capacity(kind, 0)
    }

    pub fn with_capacity(kind: AggregateKind, capacity: usize) -> Self {
        use AggregateKind::*;
        match kind {
            CountStar | Count => Self::Counts(Vec::with_capacity(capacity)),
            SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal => {
                Self::IntegerSums(Vec::with_capacity(capacity))
            }
            SumDouble | AvgDouble => Self::DoubleSums(Vec::with_capacity(capacity)),
            _ => Self::States(Vec::with_capacity(capacity)),
        }
    }

    /// An empty list for the states of `function`, of an argument of type `argument` and a result of type
    /// `return_type` (the bound ones: `min` and `max` are declared of any type), with room for `capacity` states: as
    /// [`Self::with_capacity`] of its kind, with the sums of the arguments [`narrow_sum`] names in 64 bits, and the
    /// `min`s and `max`es of numbers, dates and times as keys ([`Self::Extremes`]), and those of floating point numbers,
    /// booleans, intervals and texts as values ([`Self::Values`]); sums proven to fit are in 64 bits too.
    pub fn for_function(
        function: &AggregateFunction,
        argument: Option<&LogicalType>,
        return_type: &LogicalType,
        capacity: usize,
    ) -> Self {
        use AggregateKind::*;
        if function.user.is_none()
            && matches!(function.kind, SumInteger | SumDecimal | AvgInteger | AvgDecimal)
            && narrow_sum(function.arguments.first())
        {
            return Self::NarrowSums(Vec::with_capacity(capacity));
        }
        // a sum that statistics proved stays in an `int64_t`, whatever rows of the input it is of
        if function.user.is_none() && function.proven_no_overflow && matches!(function.kind, SumNoOverflow | SumDecimal)
        {
            return Self::NarrowSums(Vec::with_capacity(capacity));
        }
        if let Some(of) = ExtremeOf::of_function(function, argument, return_type) {
            return Self::Extremes(Vec::with_capacity(capacity), of);
        }
        if let Some((list, of)) = ValueList::of_function(function, argument, return_type, capacity) {
            return Self::Values(list, of);
        }
        if let Some((list, of)) = BestOf::of_function(function, argument, return_type, capacity) {
            return Self::Bests(list, of);
        }
        Self::with_capacity(function.kind, capacity)
    }

    /// An empty list of the same kind, with room for `capacity` states.
    pub fn empty_like(&self, capacity: usize) -> Self {
        map_list!(self, _list => Vec::with_capacity(capacity))
    }

    pub fn len(&self) -> usize {
        each_list!(self, list => list.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes its states take, room to grow included, for a list that keeps counts or sums as they are: nothing
    /// of theirs is elsewhere. `None` for a list of [`AggregateState`]s, which may keep values apart.
    pub fn listed_bytes(&self) -> Option<usize> {
        fn bytes<T>(list: &Vec<T>) -> usize {
            list_bytes(list)
        }
        match self {
            Self::Counts(list) => Some(bytes(list)),
            Self::IntegerSums(list) => Some(bytes(list)),
            Self::NarrowSums(list) => Some(bytes(list)),
            Self::DoubleSums(list) => Some(bytes(list)),
            Self::Extremes(list, _) => Some(bytes(list)),
            // (the bytes are apart)
            Self::Values(ValueList::Texts(_), _) => None,
            Self::Values(list, _) => Some(each_value!(list, list => bytes(list))),
            Self::Bests(BestList::Numbers(list), _) => Some(bytes(list)),
            // (the bytes are apart)
            Self::Bests(..) => None,
            Self::States(_) => None,
        }
    }

    /// What the long texts and nested values take that its states keep one of, behind their pointers.
    pub fn kept_value_bytes(&self) -> usize {
        fn value_bytes(value: &Value) -> usize {
            match value.data() {
                ValueData::Bytes(bytes) => bytes.len(),
                ValueData::List(values) | ValueData::Struct(values) => values
                    .iter()
                    .map(|v| std::mem::size_of::<Value>() + value_bytes(v))
                    .sum(),
                _ => 0,
            }
        }
        match self {
            Self::Values(ValueList::Texts(list), _) => list.iter().flatten().map(ExtremeText::bytes_apart).sum(),
            Self::Bests(BestList::Bytes(list), _) => list.iter().map(|row| row.arg.len()).sum(),
            Self::Bests(BestList::NumbersBySortKey(list), _) => list.iter().map(|row| row.key.len()).sum(),
            Self::Bests(BestList::BytesBySortKey(list), _) => {
                list.iter().map(|row| row.arg.len() + row.key.len()).sum()
            }
            Self::States(states) => {
                let bytes = states.iter().map(|state| match state {
                    AggregateState::Extreme(Some(extreme)) => extreme.0.len() + value_bytes(&extreme.1),
                    AggregateState::Value(Some(value)) => value_bytes(value),
                    AggregateState::Best(best) => best.0.as_ref().map_or(0, Vec::len) + value_bytes(&best.1),
                    _ => 0,
                });
                bytes.sum()
            }
            _ => 0,
        }
    }

    /// What a state of it takes.
    pub fn state_size(&self) -> usize {
        fn size<T>(_: &[T]) -> usize {
            std::mem::size_of::<T>()
        }
        each_list!(self, list => size(list))
    }

    pub fn reserve(&mut self, additional: usize) {
        each_list!(self, list => list.reserve(additional))
    }

    /// How many states it has room for.
    pub fn capacity(&self) -> usize {
        each_list!(self, list => list.capacity())
    }

    pub fn reserve_exact(&mut self, additional: usize) {
        each_list!(self, list => list.reserve_exact(additional))
    }

    pub fn clear(&mut self) {
        each_list!(self, list => list.clear())
    }

    /// The states from `at` on, which leave this list.
    pub fn split_off(&mut self, at: usize) -> Self {
        map_list!(self, list => list.split_off(at))
    }

    /// Adds the states of `other`, a part of the same list, after these.
    pub fn append(&mut self, other: Self) {
        match (&mut *self, other) {
            (Self::Counts(list), Self::Counts(others)) => list.extend(others),
            (Self::IntegerSums(list), Self::IntegerSums(others)) => list.extend(others),
            (Self::NarrowSums(list), Self::NarrowSums(others)) => list.extend(others),
            (Self::DoubleSums(list), Self::DoubleSums(others)) => list.extend(others),
            (Self::Extremes(list, _), Self::Extremes(others, _)) => list.extend(others),
            (Self::Values(list, _), Self::Values(others, _)) => {
                both_values!(list, others, list, others => list.extend(others));
            }
            (Self::Bests(list, _), Self::Bests(others, _)) => {
                both_best!(list, others, list, others => list.extend(others), unreachable!("the states of one aggregate"));
            }
            (_, others) => self.states_mut().extend(others.into_states()),
        }
    }

    /// `len` states, those past the ones it has the initial state of `kind`.
    pub fn resize(&mut self, len: usize, kind: AggregateKind) {
        /// grows past a megabyte into a block that is not copied as it grows ([`grow_list`])
        fn grow<T: Clone>(list: &mut Vec<T>, len: usize, value: T) {
            grow_list(list, len);
            list.resize(len, value);
        }
        match self {
            Self::Counts(counts) => grow(counts, len, 0),
            Self::IntegerSums(sums) => grow(sums, len, IntegerSum::default()),
            Self::NarrowSums(sums) => grow(sums, len, IntegerSum::default()),
            Self::DoubleSums(sums) => grow(sums, len, DoubleSum::default()),
            Self::Extremes(keys, _) => grow(keys, len, None),
            Self::Values(list, _) => each_value!(list, values => grow(values, len, None)),
            Self::Bests(list, _) => each_best!(list, rows => grow(rows, len, BestRow::default())),
            Self::States(states) => grow(states, len, kind.initial_state()),
        }
    }

    pub fn push(&mut self, state: AggregateState) {
        if let Self::Bests(list, of) = self
            && of.push(list, &state)
        {
            return;
        }
        if let Self::Values(list, of) = self {
            let taken = each_value!(list, values => of.value_of_state(&state).map(|value| values.push(value)));
            if taken.is_some() {
                return;
            }
        }
        match &mut *self {
            Self::Counts(counts) if let Some(n) = i64::of_state(&state) => counts.push(n),
            Self::IntegerSums(sums) if let Some(sum) = IntegerSum::of_state(&state) => sums.push(sum),
            Self::NarrowSums(sums) if let Some(sum) = IntegerSum::<i64>::of_state(&state) => sums.push(sum),
            Self::DoubleSums(sums) if let Some(sum) = DoubleSum::of_state(&state) => sums.push(sum),
            Self::Extremes(keys, of) if let Some(key) = of.of_state(&state) => keys.push(key),
            _ => self.states_mut().push(state),
        }
    }

    pub fn pop(&mut self) -> Option<AggregateState> {
        match self {
            Self::Counts(counts) => counts.pop().map(ListedState::state),
            Self::IntegerSums(sums) => sums.pop().map(ListedState::state),
            Self::NarrowSums(sums) => sums.pop().map(ListedState::state),
            Self::DoubleSums(sums) => sums.pop().map(ListedState::state),
            Self::Extremes(keys, of) => keys.pop().map(|key| of.states(&[key]).remove(0)),
            Self::Values(list, of) => {
                each_value!(list, values => values.pop().map(|value| of.states_of_values(&[value]).remove(0)))
            }
            Self::Bests(list, of) => each_best!(list, rows => rows.pop().map(|row| of.states(&[row]).remove(0))),
            Self::States(states) => states.pop(),
        }
    }

    /// `state` combined into state `index`.
    pub fn combine_at(&mut self, index: usize, state: AggregateState, kind: AggregateKind) -> Result<()> {
        if let Self::Bests(list, of) = self
            && of.combine_at(list, index, &state)
        {
            return Ok(());
        }
        if let Self::Values(list, of) = self {
            let taken = each_value!(list, values => of
                .value_of_state(&state)
                .map(|value| combine_value(of.least, &mut values[index], value)));
            if taken.is_some() {
                return Ok(());
            }
        }
        match &mut *self {
            Self::Counts(counts) if let Some(n) = i64::of_state(&state) => return counts[index].combine(n),
            Self::IntegerSums(sums) if let Some(sum) = IntegerSum::of_state(&state) => {
                return sums[index].combine(sum);
            }
            Self::NarrowSums(sums) if let Some(sum) = IntegerSum::<i64>::of_state(&state) => {
                return sums[index].combine(sum);
            }
            Self::DoubleSums(sums) if let Some(sum) = DoubleSum::of_state(&state) => {
                return sums[index].combine(sum);
            }
            Self::Extremes(keys, of) if let Some(key) = of.of_state(&state) => {
                combine_extreme(of.least, &mut keys[index], key);
                return Ok(());
            }
            _ => {}
        }
        let slot = &mut self.states_mut()[index];
        let current = std::mem::replace(slot, kind.initial_state());
        *slot = combine_states(kind, current, state)?;
        Ok(())
    }

    /// The states of `other`, of the same groups in the same places, combined into these where `which` says: the
    /// states of two threads of a perfect hash aggregate (`PerfectAggregateHashTable::Combine`).
    pub fn combine_each(&mut self, other: StateList, kind: AggregateKind, which: &[bool]) -> Result<()> {
        fn listed<T: ListedState>(into: &mut [T], from: Vec<T>, which: &[bool]) -> Result<()> {
            for ((into, from), &which) in into.iter_mut().zip(from).zip(which) {
                if which {
                    into.combine(from)?;
                }
            }
            Ok(())
        }
        match (&mut *self, other) {
            (Self::Counts(into), Self::Counts(from)) => listed(into, from, which),
            (Self::IntegerSums(into), Self::IntegerSums(from)) => listed(into, from, which),
            (Self::NarrowSums(into), Self::NarrowSums(from)) => listed(into, from, which),
            (Self::DoubleSums(into), Self::DoubleSums(from)) => listed(into, from, which),
            (Self::Extremes(into, of), Self::Extremes(from, _)) => {
                for ((into, from), &which) in into.iter_mut().zip(from).zip(which) {
                    if which {
                        combine_extreme(of.least, into, from);
                    }
                }
                Ok(())
            }
            (Self::Values(into, of), Self::Values(from, _)) => both_values!(into, from, into, from => {
                for ((into, from), &which) in into.iter_mut().zip(from).zip(which) {
                    if which {
                        combine_value(of.least, into, from);
                    }
                }
                Ok(())
            }),
            (Self::Bests(into, of), Self::Bests(from, _)) => both_best!(into, from, into, from => {
                for ((into, from), &which) in into.iter_mut().zip(from).zip(which) {
                    if which {
                        of.combine(into, from);
                    }
                }
                Ok(())
            }, unreachable!("the states of one aggregate")),
            (_, other) => {
                let into = self.states_mut();
                for ((slot, from), &which) in into.iter_mut().zip(other.into_states()).zip(which) {
                    if which {
                        let current = std::mem::replace(slot, kind.initial_state());
                        *slot = combine_states(kind, current, from)?;
                    }
                }
                Ok(())
            }
        }
    }

    /// What [`AggregateFunction::add_uncounted`] left out: `rows[g]` more rows for the count of state `g`.
    pub fn add_counts(&mut self, rows: &[u64]) -> Result<()> {
        let overflow = || Error::new(ErrorKind::OutOfRange, "Overflow in COUNT");
        match self {
            Self::Counts(counts) => {
                for (count, &rows) in counts.iter_mut().zip(rows) {
                    *count = i64::try_from(rows)
                        .ok()
                        .and_then(|rows| count.checked_add(rows))
                        .ok_or_else(overflow)?;
                }
            }
            Self::IntegerSums(sums) => sums.iter_mut().zip(rows).for_each(|(sum, &rows)| sum.count += rows),
            Self::NarrowSums(sums) => sums.iter_mut().zip(rows).for_each(|(sum, &rows)| sum.count += rows),
            Self::DoubleSums(sums) => sums.iter_mut().zip(rows).for_each(|(sum, &rows)| sum.count += rows),
            Self::Extremes(..) | Self::Values(..) | Self::Bests(..) | Self::States(_) => {
                return Err(Error::new(ErrorKind::Internal, "uncounted rows of a state"));
            }
        }
        Ok(())
    }

    /// Only the states where `keep` is true, in their order.
    pub fn retain_mask(&mut self, keep: &[bool]) {
        each_list!(self, list => {
            let mut keep = keep.iter();
            list.retain(|_| keep.next().copied().unwrap_or(false));
        })
    }

    /// Whether its states are numbers it keeps as they are, which hold nothing apart.
    pub fn is_plain(&self) -> bool {
        matches!(
            self,
            Self::Counts(_) | Self::IntegerSums(_) | Self::NarrowSums(_) | Self::DoubleSums(_) | Self::Extremes(..)
        ) || matches!(self, Self::Values(list, _) if !matches!(list, ValueList::Texts(_)))
    }

    /// A list of the states of `range`.
    pub fn range(&self, range: std::ops::Range<usize>) -> StateList {
        map_list!(self, list => list[range].to_vec())
    }

    /// The states, by value.
    pub fn into_states(self) -> Vec<AggregateState> {
        match self {
            Self::Counts(counts) => counts.into_iter().map(ListedState::state).collect(),
            Self::IntegerSums(sums) => sums.into_iter().map(ListedState::state).collect(),
            Self::NarrowSums(sums) => sums.into_iter().map(ListedState::state).collect(),
            Self::DoubleSums(sums) => sums.into_iter().map(ListedState::state).collect(),
            Self::Extremes(keys, of) => of.states(&keys),
            Self::Values(list, of) => each_value!(list, values => of.states_of_values(&values)),
            Self::Bests(list, of) => each_best!(list, rows => of.states(&rows)),
            Self::States(states) => states,
        }
    }

    /// The states as [`AggregateState`]s, for what works on those: counts and sums become states, and stay so.
    pub fn states_mut(&mut self) -> &mut Vec<AggregateState> {
        if !matches!(self, Self::States(_)) {
            let list = std::mem::replace(self, Self::States(Vec::new()));
            *self = Self::States(list.into_states());
        }
        match self {
            Self::States(states) => states,
            _ => unreachable!("made states above"),
        }
    }

    /// States `range` as [`AggregateState`]s, without changing the list.
    pub fn states_of(&self, range: std::ops::Range<usize>) -> std::borrow::Cow<'_, [AggregateState]> {
        match self {
            Self::Counts(counts) => counts[range].iter().map(|&n| n.state()).collect(),
            Self::IntegerSums(sums) => sums[range].iter().map(|&sum| sum.state()).collect(),
            Self::NarrowSums(sums) => sums[range].iter().map(|&sum| sum.state()).collect(),
            Self::DoubleSums(sums) => sums[range].iter().map(|&sum| sum.state()).collect(),
            Self::Extremes(keys, of) => std::borrow::Cow::Owned(of.states(&keys[range])),
            Self::Values(list, of) => {
                std::borrow::Cow::Owned(each_value!(list, values => of.states_of_values(&values[range])))
            }
            Self::Bests(list, of) => std::borrow::Cow::Owned(each_best!(list, rows => of.states(&rows[range]))),
            Self::States(states) => std::borrow::Cow::Borrowed(&states[range]),
        }
    }

    /// The states into `counts.len()` lists, state `i` into list `to(i)`, where `counts` says how many each gets.
    pub fn partition(self, to: impl Fn(usize) -> usize, counts: &[usize]) -> Vec<StateList> {
        match self {
            Self::Counts(source) => partition_vec(source, &to, counts)
                .into_iter()
                .map(Self::Counts)
                .collect(),
            Self::IntegerSums(source) => partition_vec(source, &to, counts)
                .into_iter()
                .map(Self::IntegerSums)
                .collect(),
            Self::NarrowSums(source) => partition_vec(source, &to, counts)
                .into_iter()
                .map(Self::NarrowSums)
                .collect(),
            Self::DoubleSums(source) => partition_vec(source, &to, counts)
                .into_iter()
                .map(Self::DoubleSums)
                .collect(),
            Self::Extremes(source, of) => partition_vec(source, &to, counts)
                .into_iter()
                .map(|keys| Self::Extremes(keys, of.clone()))
                .collect(),
            Self::Values(source, of) => {
                fn lists<V>(
                    source: Vec<Option<V>>,
                    to: &impl Fn(usize) -> usize,
                    counts: &[usize],
                    list: impl Fn(Vec<Option<V>>) -> ValueList,
                ) -> Vec<ValueList> {
                    partition_vec(source, to, counts).into_iter().map(list).collect()
                }
                let lists = match source {
                    ValueList::Floats(source) => lists(source, &to, counts, ValueList::Floats),
                    ValueList::Doubles(source) => lists(source, &to, counts, ValueList::Doubles),
                    ValueList::Booleans(source) => lists(source, &to, counts, ValueList::Booleans),
                    ValueList::Intervals(source) => lists(source, &to, counts, ValueList::Intervals),
                    ValueList::Texts(source) => lists(source, &to, counts, ValueList::Texts),
                };
                lists.into_iter().map(|list| Self::Values(list, of.clone())).collect()
            }
            Self::Bests(source, of) => each_best!(source, rows => partition_vec(rows, &to, counts)
                .into_iter()
                .map(|rows| Self::Bests(rows.into(), of.clone()))
                .collect()),
            Self::States(source) => partition_vec(source, &to, counts)
                .into_iter()
                .map(Self::States)
                .collect(),
        }
    }

    /// Whether the merge reads states of this list where they are ([`Self::absorb_selected_in_order`]), rather than
    /// have them taken apart by partition first: those that are numbers, which a read copies. Those of an `arg_min` or
    /// `arg_max` may own bytes, as may the texts of a [`Self::Values`].
    pub fn reads_in_place(&self) -> bool {
        !matches!(self, Self::Values(..) | Self::Bests(..) | Self::States(_))
    }

    /// The states `ids` as a list of their own.
    pub fn select(&self, ids: &[u32]) -> StateList {
        fn of<T: Clone>(list: &[T], ids: &[u32]) -> Vec<T> {
            ids.iter().map(|&id| list[id as usize].clone()).collect()
        }
        match self {
            Self::Counts(list) => Self::Counts(of(list, ids)),
            Self::IntegerSums(list) => Self::IntegerSums(of(list, ids)),
            Self::NarrowSums(list) => Self::NarrowSums(of(list, ids)),
            Self::DoubleSums(list) => Self::DoubleSums(of(list, ids)),
            Self::Extremes(list, what) => Self::Extremes(of(list, ids), what.clone()),
            Self::Values(list, what) => Self::Values(map_value!(list, rows => of(rows, ids)), what.clone()),
            Self::Bests(list, what) => each_best!(list, rows => Self::Bests(of(rows, ids).into(), what.clone())),
            Self::States(list) => Self::States(of(list, ids)),
        }
    }

    /// `CombineStates` of the states of groups that went into a table: `sourced`, in the order of their groups,
    /// whose ids in the table are `targets`, a chunk of `chunks` at a time; a chunk whose groups were all new and next
    /// in order (`true`) gives its states as they are. Groups from `before` on are new to this list: the first state
    /// of one is its state (`placed` says, per such group, whether it has one), and a gap before a group's id takes
    /// initial states.
    pub fn absorb(
        &mut self,
        sourced: StateList,
        chunks: &[(usize, bool)],
        targets: &[usize],
        before: usize,
        placed: &mut [bool],
        kind: AggregateKind,
    ) -> Result<()> {
        let sourced = match (&mut *self, sourced) {
            (Self::Counts(merged), Self::Counts(sourced)) => {
                return absorb_listed(merged, sourced, chunks, targets, before, placed, ListedState::combine);
            }
            (Self::IntegerSums(merged), Self::IntegerSums(sourced)) => {
                return absorb_listed(merged, sourced, chunks, targets, before, placed, ListedState::combine);
            }
            (Self::NarrowSums(merged), Self::NarrowSums(sourced)) => {
                return absorb_listed(merged, sourced, chunks, targets, before, placed, ListedState::combine);
            }
            (Self::DoubleSums(merged), Self::DoubleSums(sourced)) => {
                return absorb_listed(merged, sourced, chunks, targets, before, placed, ListedState::combine);
            }
            (Self::Extremes(merged, of), Self::Extremes(sourced, _)) => {
                let least = of.least;
                return absorb_listed(merged, sourced, chunks, targets, before, placed, |into, other| {
                    combine_extreme(least, into, other);
                    Ok(())
                });
            }
            (Self::Values(merged, of), Self::Values(sourced, _)) => {
                let least = of.least;
                return both_values!(merged, sourced, merged, sourced => absorb_listed(merged, sourced, chunks, targets, before, placed, |into, other| {
                    combine_value(least, into, other);
                    Ok(())
                }));
            }
            (Self::Bests(merged, of), Self::Bests(sourced, _)) => {
                let of = of.clone();
                return both_best!(merged, sourced, merged, sourced => absorb_listed(merged, sourced, chunks, targets, before, placed, |into, other| {
                    of.combine(into, other);
                    Ok(())
                }), unreachable!("the states of one aggregate"));
            }
            (_, sourced) => sourced,
        };
        let merged = self.states_mut();
        let mut sourced = sourced.into_states().into_iter();
        let mut first = 0;
        for &(count, whole) in chunks {
            let targets = &targets[first..first + count];
            first += count;
            if whole {
                // the states of the chunk are those of the next groups, as they are
                debug_assert_eq!(targets.first().copied().unwrap_or(merged.len()), merged.len());
                placed[merged.len() - before..][..count].fill(true);
                merged.extend(sourced.by_ref().take(count));
                continue;
            }
            for (&target, source) in targets.iter().zip(sourced.by_ref()) {
                // groups get their ids in the order they are found, so a new one is mostly the next state; one
                // found after a later row (its entry had another group's salt) leaves a gap for those between
                if target >= merged.len() {
                    merged.resize(target, kind.initial_state());
                    placed[target - before] = true;
                    merged.push(source);
                    continue;
                }
                let slot = &mut merged[target];
                if target >= before && !std::mem::replace(&mut placed[target - before], true) {
                    // a group new here has no state yet
                    *slot = source;
                    continue;
                }
                let current = std::mem::replace(slot, kind.initial_state());
                *slot = combine_states(kind, current, source)?;
            }
        }
        Ok(())
    }
}

impl StateList {
    /// [`Self::absorb`] of groups numbered as they come, as a merge numbers the groups of its parts: the id of a
    /// group new to the list is the next one, so it takes its state as it is, and needs no record of which groups
    /// have one.
    pub fn absorb_in_order(
        &mut self,
        sourced: StateList,
        chunks: &[(usize, bool)],
        targets: &[usize],
        kind: AggregateKind,
    ) -> Result<()> {
        let sourced = match (&mut *self, sourced) {
            (Self::Counts(merged), Self::Counts(sourced)) => {
                return absorb_listed_in_order(merged, sourced, chunks, targets, ListedState::combine);
            }
            (Self::IntegerSums(merged), Self::IntegerSums(sourced)) => {
                return absorb_listed_in_order(merged, sourced, chunks, targets, ListedState::combine);
            }
            (Self::NarrowSums(merged), Self::NarrowSums(sourced)) => {
                return absorb_listed_in_order(merged, sourced, chunks, targets, ListedState::combine);
            }
            (Self::DoubleSums(merged), Self::DoubleSums(sourced)) => {
                return absorb_listed_in_order(merged, sourced, chunks, targets, ListedState::combine);
            }
            (Self::Extremes(merged, of), Self::Extremes(sourced, _)) => {
                let least = of.least;
                return absorb_listed_in_order(merged, sourced, chunks, targets, |into, other| {
                    combine_extreme(least, into, other);
                    Ok(())
                });
            }
            (Self::Values(merged, of), Self::Values(sourced, _)) => {
                let least = of.least;
                return both_values!(merged, sourced, merged, sourced => absorb_listed_in_order(merged, sourced, chunks, targets, |into, other| {
                    combine_value(least, into, other);
                    Ok(())
                }));
            }
            (Self::Bests(merged, of), Self::Bests(sourced, _)) => {
                let of = of.clone();
                return both_best!(merged, sourced, merged, sourced => absorb_listed_in_order(merged, sourced, chunks, targets, |into, other| {
                    of.combine(into, other);
                    Ok(())
                }), unreachable!("the states of one aggregate"));
            }
            (_, sourced) => sourced,
        };
        let merged = self.states_mut();
        let mut sourced = sourced.into_states().into_iter();
        let mut first = 0;
        for &(count, whole) in chunks {
            let targets = &targets[first..first + count];
            first += count;
            if whole {
                merged.extend(sourced.by_ref().take(count));
                continue;
            }
            for (&target, source) in targets.iter().zip(sourced.by_ref()) {
                debug_assert!(target <= merged.len(), "a group numbered past the next");
                if target == merged.len() {
                    merged.push(source);
                    continue;
                }
                let slot = &mut merged[target];
                let current = std::mem::replace(slot, kind.initial_state());
                *slot = combine_states(kind, current, source)?;
            }
        }
        Ok(())
    }

    /// [`Self::absorb_in_order`] of the states `ids` of `source`, read where they are.
    pub fn absorb_selected_in_order(
        &mut self,
        source: &StateList,
        ids: &[u32],
        chunks: &[(usize, bool)],
        targets: &[usize],
        kind: AggregateKind,
    ) -> Result<()> {
        match (&mut *self, source) {
            (Self::Counts(merged), Self::Counts(source)) => {
                absorb_selected(merged, source, ids, chunks, targets, ListedState::combine)
            }
            (Self::IntegerSums(merged), Self::IntegerSums(source)) => {
                absorb_selected(merged, source, ids, chunks, targets, ListedState::combine)
            }
            (Self::NarrowSums(merged), Self::NarrowSums(source)) => {
                absorb_selected(merged, source, ids, chunks, targets, ListedState::combine)
            }
            (Self::DoubleSums(merged), Self::DoubleSums(source)) => {
                absorb_selected(merged, source, ids, chunks, targets, ListedState::combine)
            }
            (Self::Extremes(merged, of), Self::Extremes(source, _)) => {
                let least = of.least;
                absorb_selected(merged, source, ids, chunks, targets, |into, other| {
                    combine_extreme(least, into, other);
                    Ok(())
                })
            }
            (_, source) => self.absorb_in_order(source.select(ids), chunks, targets, kind),
        }
    }
}

impl AggregateKind {
    /// Whether threads gain from seeing the rows in parts: the result can't depend on their order,
    /// as `first` and `list` do, and the work is done on the way in. The aggregates that keep their
    /// rows do theirs at the end, so threads would only add merging.
    pub fn is_order_independent(self) -> bool {
        use AggregateKind::*;
        matches!(
            self,
            CountStar
                | Count
                | SumInteger
                | SumNoOverflow
                | SumDouble
                | SumDecimal
                | AvgInteger
                | AvgDouble
                | AvgDecimal
                | Min
                | Max
        )
    }

    /// Whether the result is that of one of the rows, which the state keeps, rather than all of them
    /// ([`AggregateState::Best`]): `arg_min`, `arg_max` and their variants that take NULLs.
    pub fn keeps_best_row(self) -> bool {
        arg_extreme_of(self).is_some()
    }

    /// `StateInitialize`.
    pub fn initial_state(self) -> AggregateState {
        use AggregateKind::*;
        match self {
            Holistic(_) => AggregateState::Rows(Vec::new()),
            CountStar | Count => AggregateState::Count(0),
            SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal => {
                AggregateState::Integer { sum: 0, count: 0 }
            }
            SumDouble | AvgDouble => AggregateState::Double {
                sum: Box::default(),
                count: 0,
            },
            Min | Max => AggregateState::Extreme(None),
            First | Last | AnyValue | SumBignum => AggregateState::Value(None),
            List => AggregateState::List(None),
            User => AggregateState::User(None),
        }
    }
}

// The state layouts below are ported from the `STATE_TYPE`s of cpp-baseline/src/function/aggregate/
// distributive/{count,minmax,first_last_any}.cpp, extension/core_functions/aggregate/
// {distributive/sum.cpp,algebraic/avg.cpp} and cpp-baseline/src/include/pintaildb/function/aggregate/
// list_aggregate.hpp, and the field rules of aggregate_state_layout.hpp @ rust-port-baseline

/// Whether `sum` or `avg` of `argument` keeps an `int64_t` (`SumState<int64_t>`,
/// `AvgState<int64_t>`) rather than a `hugeint_t`: for BOOLEAN and SMALLINT, and DECIMALs of
/// a SMALLINT.
fn narrow_sum(argument: Option<&LogicalType>) -> bool {
    argument.is_some_and(|ty| match ty.id() {
        LogicalTypeId::Boolean | LogicalTypeId::SmallInt => true,
        LogicalTypeId::Decimal => ty.physical_type() == pintaildb_common::types::PhysicalType::Int16,
        _ => false,
    })
}

/// `GetStateType`: the type C++ exports the state of the aggregate as, for the aggregates whose
/// state pintail keeps the way C++ does. The others (BIGNUM sums and the aggregates that keep
/// their rows) export a state of their own ([`encode_state`]).
pub fn state_layout(kind: AggregateKind, arguments: &[LogicalType], result: &LogicalType) -> Option<LogicalType> {
    use AggregateKind::*;
    let sum_type = || {
        if narrow_sum(arguments.first()) {
            LogicalType::BIGINT
        } else {
            LogicalType::HUGEINT
        }
    };
    let avg = |value: LogicalType| {
        LogicalType::struct_type(vec![("count".into(), LogicalType::UBIGINT), ("value".into(), value)])
    };
    Some(match kind {
        // a user-defined state is opaque
        User => return None,
        // `int64_t`
        CountStar | Count => LogicalType::BIGINT,
        // `OptionalStateType<T>`
        SumInteger | SumNoOverflow | SumDecimal => sum_type(),
        // (C++ keeps the rounded sum alone, a DOUBLE: [`exact_fields`])
        SumDouble => LogicalType::struct_type(exact_fields()),
        // `StructStateType<uint64_t, T>`
        AvgInteger | AvgDecimal => avg(sum_type()),
        AvgDouble => LogicalType::struct_type(
            std::iter::once(("count".into(), LogicalType::UBIGINT))
                .chain(exact_fields())
                .collect(),
        ),
        // `OptionalStateType<StateTypedValue<T, StateReturnType>>`, or a sort key of it
        Min | Max => result.clone(),
        // `OptionalStateType<StructStateType<OptionalStateType<...>>>`
        First | Last | AnyValue => LogicalType::struct_type(vec![("value".into(), result.clone())]),
        // `StateListType<StateReturnType>`
        List => result.clone(),
        Holistic(kind) => return super::holistic_states::layout(kind, arguments, result),
        SumBignum => return None,
    })
}

/// The fields an exported sum of DOUBLEs has: the rounded sum, as C++ has it, and what makes it exact
/// ([`ExactSum::to_steps`]). States of versions up to 0.2.1, and those made of C++'s fields, have the first alone, a sum's
/// without a STRUCT; they are read as the sum of that one value, as are states whose other fields are NULL.
fn exact_fields() -> Vec<(String, LogicalType)> {
    vec![
        ("value".into(), LogicalType::DOUBLE),
        ("high".into(), LogicalType::HUGEINT),
        ("middle".into(), LogicalType::HUGEINT),
        ("low".into(), LogicalType::HUGEINT),
        ("top".into(), LogicalType::UTINYINT),
    ]
}

/// Whether `ty` is the state of a `sum` or `avg` of DOUBLEs with the fields of [`exact_fields`].
fn is_exact_state(ty: &LogicalType) -> bool {
    ty.is_aggregate_state()
        && ty.aggregate_state_orders().is_empty()
        && matches!(ty.aggregate_state_info(), Some(("sum" | "avg" | "mean", ..)))
        && ty.id() == LogicalTypeId::Struct
        && ty.struct_children().last().is_some_and(|(name, _)| name == "top")
}

/// Of two types of states of one aggregate of DOUBLEs, one with exact sums and one with rounded ones, the former; `None`
/// for all others.
pub(crate) fn exact_state_of(left: &LogicalType, right: &LogicalType) -> Option<LogicalType> {
    let (exact, other) = match (is_exact_state(left), is_exact_state(right)) {
        (true, false) => (left, right),
        (false, true) => (right, left),
        _ => return None,
    };
    let (a, b) = (exact.aggregate_state_info()?, other.aggregate_state_info()?);
    (other.is_aggregate_state() && other.aggregate_state_orders().is_empty() && a.0 == b.0 && a.2 == b.2)
        .then(|| exact.clone())
}

/// Of two types of states of one aggregate, one made with an untyped NULL as an argument and one with a value there, the
/// latter: it says what the states are finalized as, and the states of NULLs cast to it. `None` for all others.
pub(crate) fn state_beside_null(left: &LogicalType, right: &LogicalType) -> Option<LogicalType> {
    if is_state_of_null(left, right) {
        Some(right.clone())
    } else {
        is_state_of_null(right, left).then(|| left.clone())
    }
}

/// Whether `null` is the state of an aggregate with an untyped NULL as an argument (or in it), and `other` one of the same
/// aggregate that its states can be cast to.
pub(crate) fn is_state_of_null(null: &LogicalType, other: &LogicalType) -> bool {
    /// The same type, but for what has no type (it holds NULLs) and the widths of integers.
    fn fits(null: &LogicalType, other: &LogicalType) -> bool {
        use LogicalTypeId::{List, SqlNull, Struct};
        match (null.id(), other.id()) {
            (SqlNull, _) => true,
            (List, List) => match (null.child_type(), other.child_type()) {
                (Some(null), Some(other)) => fits(null, other),
                _ => false,
            },
            (Struct, Struct) => same_fields(null, other, fits),
            _ => same_with_collation(null, other) || (null.is_integral() && other.is_integral()),
        }
    }
    fn has_untyped(ty: &LogicalType) -> bool {
        match ty.id() {
            LogicalTypeId::SqlNull => true,
            LogicalTypeId::List => ty.child_type().is_some_and(has_untyped),
            LogicalTypeId::Struct => ty.struct_children().iter().any(|(_, child)| has_untyped(child)),
            _ => false,
        }
    }
    let (Some((name, _, nulls, _)), Some((of, _, others, _))) =
        (null.aggregate_state_info(), other.aggregate_state_info())
    else {
        return false;
    };
    null.is_aggregate_state()
        && other.is_aggregate_state()
        && name == of
        && null.aggregate_state_orders() == other.aggregate_state_orders()
        && nulls.iter().any(has_untyped)
        && nulls.len() == others.len()
        && std::iter::zip(nulls, others).all(|(null, other)| fits(null, other))
        && fits(&null.state_layout(), &other.state_layout())
}

/// Whether two STRUCTs have the same fields in the same order, of types that `same` takes for the same.
fn same_fields(left: &LogicalType, right: &LogicalType, same: fn(&LogicalType, &LogicalType) -> bool) -> bool {
    let (left, right) = (left.struct_children(), right.struct_children());
    left.len() == right.len()
        && std::iter::zip(left, right)
            .all(|((name, left), (of, right))| name.eq_ignore_ascii_case(of) && same(left, right))
}

/// Whether the types are equal, also in the collations that equal types can differ in.
fn same_with_collation(left: &LogicalType, right: &LogicalType) -> bool {
    let children = |ty: &LogicalType| ty.child_type().cloned();
    left == right
        && left.collation() == right.collation()
        && std::iter::zip(left.struct_children(), right.struct_children())
            .all(|((_, left), (_, right))| same_with_collation(left, right))
        && std::iter::zip(children(left), children(right)).all(|(left, right)| same_with_collation(&left, &right))
}

/// Whether two states are of the same aggregate, called with arguments of the same types and the same ORDER BY
/// (`TryCombineStateTypes`), so that either can be cast to the other's type. Integers may have different widths.
pub(crate) fn same_states(left: &LogicalType, right: &LogicalType) -> bool {
    fn alike(left: &LogicalType, right: &LogicalType) -> bool {
        let is_struct = |ty: &LogicalType| ty.id() == LogicalTypeId::Struct;
        same_with_collation(left, right)
            || (left.is_integral() && right.is_integral())
            || (is_struct(left) && is_struct(right) && same_fields(left, right, alike_fields))
    }
    // a STRUCT beside a number: NULLs cast from one to the other, so that an empty state goes with any, and the cast of
    // a value is an error
    fn alike_fields(left: &LogicalType, right: &LogicalType) -> bool {
        let is_struct = |ty: &LogicalType| ty.id() == LogicalTypeId::Struct;
        alike(left, right) || (is_struct(left) && right.is_numeric()) || (left.is_numeric() && is_struct(right))
    }
    let (Some((name, _, arguments, _)), Some((of, _, others, _))) =
        (left.aggregate_state_info(), right.aggregate_state_info())
    else {
        return false;
    };
    name == of
        && left.aggregate_state_orders() == right.aggregate_state_orders()
        && arguments.len() == others.len()
        && std::iter::zip(arguments, others).all(|(left, right)| alike(left, right))
}

/// Whether a value of type `left` and one of type `right`, or what they hold in the same place, are states that no type
/// is for: those of different aggregates.
pub(crate) fn states_conflict(left: &LogicalType, right: &LogicalType) -> bool {
    any_pair_of_states(left, right, &|left, right| {
        !same_states(left, right) && state_beside_null(left, right).is_none()
    })
}

/// Whether `check` is true for two states that are, or are in the same place of, the values of two types.
fn any_pair_of_states(
    left: &LogicalType,
    right: &LogicalType,
    check: &dyn Fn(&LogicalType, &LogicalType) -> bool,
) -> bool {
    use LogicalTypeId::{Array, List, Map, Struct, Tuple, Union};
    if left.aggregate_state_info().is_some() || right.aggregate_state_info().is_some() {
        return left.aggregate_state_info().is_some() && right.aggregate_state_info().is_some() && check(left, right);
    }
    match (left.id(), right.id()) {
        (List | Array, List | Array) | (Map, Map) => match (left.child_type(), right.child_type()) {
            (Some(left), Some(right)) => any_pair_of_states(left, right, check),
            _ => false,
        },
        (Struct | Tuple, Struct | Tuple) | (Union, Union) => {
            let (fields, others) = (left.struct_children(), right.struct_children());
            // the fields go together by name, or by position where one side has none
            let unnamed = |fields: &[(String, LogicalType)]| fields.iter().all(|(name, _)| name.is_empty());
            let by_position = unnamed(fields) || unnamed(others);
            fields.iter().enumerate().any(|(at, (name, field))| {
                let other = if by_position {
                    others.get(at)
                } else {
                    others.iter().find(|(other, _)| other.eq_ignore_ascii_case(name))
                };
                other.is_some_and(|(_, other)| any_pair_of_states(field, other, check))
            })
        }
        _ => false,
    }
}

/// Whether [`cast_sum_state`] casts `source` to `target`.
pub(crate) fn is_sum_state_cast(source: &LogicalType, target: &LogicalType) -> bool {
    let is_sum = |ty: &LogicalType| is_exact_state(ty) && matches!(ty.aggregate_state_info(), Some(("sum", ..)));
    (is_sum(source) && target.is_numeric()) || (is_sum(target) && exact_state_of(source, target).is_some())
}

/// Whether the states that values of type `source` are or hold can be cast to those of `target`: to a state of another
/// aggregate, their numbers would be read as something else.
pub(crate) fn is_state_cast(source: &LogicalType, target: &LogicalType) -> bool {
    !any_pair_of_states(source, target, &|from, to| {
        !same_states(from, to) && !is_state_of_null(from, to)
    })
}

/// The error of a cast of a state to that of another aggregate.
pub(crate) fn other_aggregate() -> Error {
    Error::new(
        ErrorKind::MismatchType,
        "Cannot cast an aggregate state to the state of a different aggregate",
    )
}

/// Fails for the state of another aggregate than the target's, and for a state with the key its values compare by that is
/// to become one without: earlier versions saved those of `min` and `max` over types with a collation and over VARIANT,
/// and of `arg_min` and `arg_max` by a VARIANT and the like. A cast would store the text of the STRUCT as the least or
/// greatest value, or a key among values.
pub(crate) fn check_state_cast(source: &LogicalType, target: &LogicalType) -> Result<()> {
    let (Some((from, _, from_types, _)), Some((to, _, to_types, _))) =
        (source.aggregate_state_info(), target.aggregate_state_info())
    else {
        // (states in lists and the like)
        if (source.is_nested() || target.is_nested()) && !is_state_cast(source, target) {
            return Err(other_aggregate());
        }
        return Ok(());
    };
    let without_key = match (from, to) {
        ("arg_min", "min") | ("arg_max", "max") => true,
        _ => from == to && from_types != to_types && collated_signature(to, to_types.to_vec())? == from_types,
    };
    if !without_key {
        return if is_state_cast(source, target) {
            Ok(())
        } else {
            Err(other_aggregate())
        };
    }
    Err(Error::new(
        ErrorKind::Conversion,
        format!(
            "Cannot cast a state of \"{from}\" to one of \"{to}\" without the key that VARIANTs and values with a \
             collation compare by, as earlier versions saved it. Save the new states in a new table"
        ),
    ))
}

/// Casts the exact state of a sum of DOUBLEs to a number, the rounded sum, as the DOUBLE it is in C++ and was up to 0.2.1
/// casts; or such a DOUBLE to an exact state.
pub(crate) fn cast_sum_state(
    source: &Vector,
    result: &mut Vector,
    count: usize,
    mode: super::cast::CastMode,
) -> Result<()> {
    let target = result.logical_type().clone();
    let mut source = source.clone();
    source.flatten(count);
    if source.physical_type() == PhysicalType::Struct {
        let mut values = source.struct_children()[0].clone();
        values.flatten(count);
        for row in (0..count).filter(|&row| !source.validity().is_valid(row)) {
            values.set_null(row, true);
        }
        return super::cast::cast_vector(&values, result, count, mode);
    }
    let sums = source.to_unified(count);
    let data = sums.data::<f64>();
    let states: Vec<AggregateState> = (0..count)
        .map(|row| {
            let at = sums.sel.get(row);
            let valid = sums.validity.is_valid(at);
            AggregateState::Double {
                sum: Box::new(if valid {
                    ExactSum::of(data[at])
                } else {
                    ExactSum::default()
                }),
                count: u64::from(valid),
            }
        })
        .collect();
    let mut column = Vector::new(target, count.max(1));
    export_states_typed(AggregateKind::SumDouble, &states, &mut column)?;
    *result = column;
    Ok(())
}

/// The fields of [`exact_fields`] of `sum`.
fn exact_values(sum: &ExactSum) -> Vec<(String, Value)> {
    let ([low, middle, high], top) = sum.to_steps();
    vec![
        ("value".into(), Value::double(sum.value())),
        ("high".into(), Value::hugeint(high)),
        ("middle".into(), Value::hugeint(middle)),
        ("low".into(), Value::hugeint(low)),
        ("top".into(), Value::utinyint(top)),
    ]
}

/// The sum the fields of an exported state hold: of all of [`exact_fields`], or of the rounded sum alone.
fn sum_of_fields(fields: &[Value]) -> Result<ExactSum> {
    let value = match fields.first().map(Value::data) {
        Some(ValueData::Double(value)) => *value,
        Some(ValueData::Null) => 0.0,
        _ => return Err(state_failure()),
    };
    let [_, high, middle, low, top] = fields else {
        return Ok(ExactSum::of(value));
    };
    match [low, middle, high, top].map(Value::as_i128) {
        [Some(low), Some(middle), Some(high), Some(top)] => u8::try_from(top)
            .ok()
            .and_then(|top| ExactSum::from_steps(value, [low, middle, high], top))
            .ok_or_else(state_failure),
        _ => Ok(ExactSum::of(value)),
    }
}

/// Writes the sums of `states` into the columns of [`exact_fields`]; false for states that have none.
fn write_exact_sums(states: &[AggregateState], columns: &mut [Vector]) -> bool {
    let sums: Option<Vec<ExactSum>> = states
        .iter()
        .map(|state| match state {
            AggregateState::Double { sum, .. } => Some(**sum),
            _ => None,
        })
        .collect();
    let (Some(sums), [values, high, middle, low, tops]) = (sums, columns) else {
        return false;
    };
    for (value, sum) in values.data_mut::<f64>().iter_mut().zip(&sums) {
        *value = sum.value();
    }
    for (column, step) in [(low, 0), (middle, 1), (high, 2)] {
        for (total, sum) in column.data_mut::<i128>().iter_mut().zip(&sums) {
            *total = sum.to_steps().0[step];
        }
    }
    for (top, sum) in tops.data_mut::<u8>().iter_mut().zip(&sums) {
        *top = sum.to_steps().1;
    }
    true
}

/// The sums of the first `count` rows of the flat columns of [`exact_fields`], as [`sum_of_fields`] reads each; `None`
/// for columns of others, or with fields no sum has.
fn read_exact_sums(columns: &[Vector], count: usize) -> Option<Vec<ExactSum>> {
    let [values, high, middle, low, tops] = columns else {
        return None;
    };
    let physical = [values, high, middle, low, tops].map(Vector::physical_type);
    let huge = PhysicalType::Int128;
    if physical != [PhysicalType::Double, huge, huge, huge, PhysicalType::UInt8] {
        return None;
    }
    let [values, high, middle, low, tops] = [values, high, middle, low, tops].map(|column| column.to_unified(count));
    let (value_of, top_of) = (values.data::<f64>(), tops.data::<u8>());
    let steps_of = [&low, &middle, &high].map(|step| step.data::<i128>());
    (0..count)
        .map(|row| {
            let at = values.sel.get(row);
            let value = if values.validity.is_valid(at) {
                value_of[at]
            } else {
                0.0
            };
            let places = [&low, &middle, &high, &tops].map(|column| {
                let at = column.sel.get(row);
                column.validity.is_valid(at).then_some(at)
            });
            match places {
                [Some(low), Some(middle), Some(high), Some(top)] => ExactSum::from_steps(
                    value,
                    [steps_of[0][low], steps_of[1][middle], steps_of[2][high]],
                    top_of[top],
                ),
                _ => Some(ExactSum::of(value)),
            }
        })
        .collect()
}

fn is_avg(kind: AggregateKind) -> bool {
    matches!(
        kind,
        AggregateKind::AvgInteger | AggregateKind::AvgDecimal | AggregateKind::AvgDouble
    )
}

/// `AggregateStateSerialization::SerializeStates`: a state as a value of its layout
/// ([`state_layout`]); an unset optional state is NULL, and so is an empty list.
fn state_to_value(kind: AggregateKind, state: &AggregateState, ty: &LogicalType) -> Result<Value> {
    state_to_value_of(kind, state, ty, &ty.state_layout())
}

/// [`state_to_value`] with the layout of `ty` worked out already, for many states of one type.
fn state_to_value_of(
    kind: AggregateKind,
    state: &AggregateState,
    ty: &LogicalType,
    layout: &LogicalType,
) -> Result<Value> {
    use AggregateState as S;
    let value = match state {
        S::Count(n) => Value::bigint(*n),
        S::Integer { sum, count } if is_avg(kind) => {
            let value = layout.struct_children()[1].1.clone();
            Value::struct_value(vec![
                ("count".into(), Value::ubigint(*count)),
                ("value".into(), integer_of(*sum, &value)?),
            ])
        }
        S::Double { sum, count } if is_avg(kind) => {
            let mut fields = exact_values(sum);
            // (a state read from a file of an older version may have the rounded sum alone)
            fields.truncate(layout.struct_children().len() - 1);
            fields.insert(0, ("count".into(), Value::ubigint(*count)));
            Value::struct_value(fields)
        }
        S::Integer { count: 0, .. } | S::Double { count: 0, .. } => Value::null(layout.clone()),
        S::Integer { sum, .. } => integer_of(*sum, layout)?,
        S::Double { sum, .. } if layout.id() == LogicalTypeId::Struct => Value::struct_value(exact_values(sum)),
        S::Double { sum, .. } => Value::double(sum.value()),
        S::Extreme(Some(extreme)) => extreme.1.clone(),
        // any_value skips NULLs, so its state is still unset after one
        S::Value(Some(value)) if value.is_null() && kind == AggregateKind::AnyValue => Value::null(layout.clone()),
        S::Value(Some(value)) => Value::struct_value(vec![("value".into(), Value::clone(value))]),
        S::List(Some(values)) if !values.is_empty() => Value::new(layout.clone(), ValueData::List(values.clone()))?,
        S::Extreme(None) | S::Value(None) | S::List(_) => Value::null(layout.clone()),
        S::Rows(rows) => match kind {
            // the buffer of an ordered aggregate, in arrival order
            AggregateKind::Holistic(super::holistic::Holistic::Sorted) if rows.is_empty() => {
                Value::null(layout.clone())
            }
            AggregateKind::Holistic(super::holistic::Holistic::Sorted) => {
                Value::new(layout.clone(), ValueData::List(rows.clone()))?
            }
            AggregateKind::Holistic(holistic) => super::holistic_states::from_rows(holistic, rows, layout)?,
            _ => return Err(state_failure()),
        },
        S::Deviation(dev) => dev.value(),
        S::Folding(folding) => folding.export(layout)?,
        S::Best(best) => match kind {
            AggregateKind::Holistic(holistic) => {
                super::holistic_states::from_rows(holistic, std::slice::from_ref(&best.1), layout)?
            }
            _ => return Err(state_failure()),
        },
        S::Exported(value) => Value::clone(value),
        // (states to export keep their rows)
        S::Quantile(_)
        | S::Listed(_)
        | S::Parts(_)
        | S::Nested(_)
        | S::Points(_)
        | S::Joined(_)
        | S::Counted(_)
        | S::Collecting(_)
        | S::User(_) => {
            return Err(state_failure());
        }
    };
    if value.is_null() {
        return Ok(Value::null(ty.clone()));
    }
    Value::new(ty.clone(), value.data().clone())
}

/// What a typed kernel below reads from one state: `None` for a state it does not handle (the
/// caller then goes a value at a time), else the value to store, `None` for NULL.
type TypedSlot<T> = Option<Result<Option<T>>>;

/// What [`finalize_states_typed`] reads of a state, be it an [`AggregateState`] or one that a [`StateList`] keeps as it
/// is.
#[derive(Clone, Copy)]
enum StateNumbers {
    Count(i64),
    Integer {
        sum: i128,
        count: u64,
    },
    Double {
        sum: f64,
        count: u64,
    },
    Deviation(Dev),
    /// what an `approx_count_distinct` comes to
    Sketch(i64),
    /// what an aggregate of [`AggregateFunction::folds_numbers`] comes to
    Folded(Option<f64>),
    Other,
}

trait ReadState {
    fn numbers(&self) -> StateNumbers;
}

impl ReadState for AggregateState {
    fn numbers(&self) -> StateNumbers {
        match self {
            Self::Count(n) => StateNumbers::Count(*n),
            Self::Integer { sum, count } => StateNumbers::Integer {
                sum: *sum,
                count: *count,
            },
            Self::Double { sum, count } => StateNumbers::Double {
                sum: sum.value(),
                count: *count,
            },
            Self::Folding(folding) => match (folding.distinct_count(), folding.double_result()) {
                (Some(count), _) => StateNumbers::Sketch(count),
                (_, Some(result)) => StateNumbers::Folded(result),
                _ => StateNumbers::Other,
            },
            state => deviation(state).map_or(StateNumbers::Other, StateNumbers::Deviation),
        }
    }
}

impl<S: Copy + Into<i128>> ReadState for IntegerSum<S> {
    fn numbers(&self) -> StateNumbers {
        StateNumbers::Integer {
            sum: self.sum.into(),
            count: self.count,
        }
    }
}

impl ReadState for DoubleSum {
    fn numbers(&self) -> StateNumbers {
        StateNumbers::Double {
            sum: self.sum.value(),
            count: self.count,
        }
    }
}

/// Stores `read` of each of `states` in the typed data of `column` from its first row on.
/// `column` is a flat vector of at least `states.len()` valid rows, as `Vector::new` makes. False,
/// with the validity untouched, when `read` does not handle a state: the per-value path then
/// writes every row again.
fn write_states_typed<T: NativeType>(
    states: &[AggregateState],
    column: &mut Vector,
    read: impl Fn(&AggregateState) -> TypedSlot<T>,
) -> Result<bool> {
    write_typed(states, column, read)
}

/// [`write_states_typed`] of states of any kind.
fn write_typed<T: NativeType, S>(states: &[S], column: &mut Vector, read: impl Fn(&S) -> TypedSlot<T>) -> Result<bool> {
    let mut nulls = Vec::new();
    {
        let out = column.data_mut::<T>();
        if out.len() < states.len() {
            return Ok(false);
        }
        for (row, (slot, state)) in out.iter_mut().zip(states).enumerate() {
            match read(state) {
                None => return Ok(false),
                Some(value) => match value? {
                    Some(value) => *slot = value,
                    None => nulls.push(row),
                },
            }
        }
    }
    let validity = column.validity_mut();
    for row in nulls {
        validity.set_invalid(row);
    }
    Ok(true)
}

/// The state of a variance or a standard deviation: the empty one before its first rows.
fn deviation(state: &AggregateState) -> Option<Dev> {
    match state {
        AggregateState::Deviation(dev) => Some(*dev),
        AggregateState::Rows(rows) if rows.is_empty() => Some(Dev::default()),
        _ => None,
    }
}

/// [`state_to_value_of`] of each of `states` on the typed data of `column`, for the states whose
/// layout is a number, a count's (BIGINT) and a sum's (`OptionalStateType<T>`, NULL until a row
/// was added), or a STRUCT of numbers, an average's and a deviation's. False for the others.
fn export_states_typed(kind: AggregateKind, states: &[AggregateState], column: &mut Vector) -> Result<bool> {
    use AggregateKind::*;
    use AggregateState as S;
    let narrow = |sum: i128| {
        i64::try_from(sum).map_err(|_| {
            Error::new(
                ErrorKind::OutOfRange,
                format!("Overflow in aggregate state: {sum} does not fit in a BIGINT"),
            )
        })
    };
    if kind == SumDouble && column.physical_type() == PhysicalType::Struct {
        if !write_exact_sums(states, column.struct_children_mut()) {
            return Ok(false);
        }
        for (row, state) in states.iter().enumerate() {
            if matches!(state, S::Double { count: 0, .. }) {
                column.set_null(row, true);
            }
        }
        return Ok(true);
    }
    if kind == Holistic(super::holistic::Holistic::ApproxCountDistinct)
        && column.physical_type() == PhysicalType::Struct
    {
        return Ok(write_sketches(states, column));
    }
    if column.physical_type() == PhysicalType::Struct {
        // the averages' count and value, and the deviations' count, mean and sum of squares
        return match (kind, column.struct_children_mut()) {
            (AvgInteger | AvgDecimal, [counts, values]) => {
                let sums = match values.physical_type() {
                    PhysicalType::Int128 => write_states_typed::<i128>(states, values, |state| match state {
                        S::Integer { sum, .. } => Some(Ok(Some(*sum))),
                        _ => None,
                    })?,
                    PhysicalType::Int64 => write_states_typed::<i64>(states, values, |state| match state {
                        S::Integer { sum, .. } => Some(narrow(*sum).map(Some)),
                        _ => None,
                    })?,
                    _ => false,
                };
                Ok(sums
                    && write_states_typed::<u64>(states, counts, |state| match state {
                        S::Integer { count, .. } => Some(Ok(Some(*count))),
                        _ => None,
                    })?)
            }
            (AvgDouble, [counts, sums @ ..]) if sums.len() > 1 => Ok(write_exact_sums(states, sums)
                && write_states_typed::<u64>(states, counts, |state| match state {
                    S::Double { count, .. } => Some(Ok(Some(*count))),
                    _ => None,
                })?),
            (AvgDouble, [counts, values]) => {
                Ok(write_states_typed::<f64>(states, values, |state| match state {
                    S::Double { sum, .. } => Some(Ok(Some(sum.value()))),
                    _ => None,
                })? && write_states_typed::<u64>(states, counts, |state| match state {
                    S::Double { count, .. } => Some(Ok(Some(*count))),
                    _ => None,
                })?)
            }
            (Holistic(holistic), [counts, means, squares]) if is_deviation(holistic) => {
                Ok(
                    write_states_typed::<u64>(states, counts, |state| Some(Ok(Some(deviation(state)?.count))))?
                        && write_states_typed::<f64>(states, means, |state| Some(Ok(Some(deviation(state)?.mean))))?
                        && write_states_typed::<f64>(states, squares, |state| {
                            Some(Ok(Some(deviation(state)?.dsquared)))
                        })?,
                )
            }
            _ => Ok(false),
        };
    }
    match (kind, column.physical_type()) {
        (CountStar | Count, PhysicalType::Int64) => write_states_typed::<i64>(states, column, |state| match state {
            S::Count(n) => Some(Ok(Some(*n))),
            _ => None,
        }),
        (SumInteger | SumNoOverflow | SumDecimal, PhysicalType::Int128) => {
            write_states_typed::<i128>(states, column, |state| match state {
                S::Integer { count: 0, .. } => Some(Ok(None)),
                S::Integer { sum, .. } => Some(Ok(Some(*sum))),
                _ => None,
            })
        }
        (SumInteger | SumNoOverflow | SumDecimal, PhysicalType::Int64) => {
            write_states_typed::<i64>(states, column, |state| match state {
                S::Integer { count: 0, .. } => Some(Ok(None)),
                S::Integer { sum, .. } => Some(narrow(*sum).map(Some)),
                _ => None,
            })
        }
        (SumDouble, PhysicalType::Double) => write_states_typed::<f64>(states, column, |state| match state {
            S::Double { count: 0, .. } => Some(Ok(None)),
            S::Double { sum, .. } => Some(Ok(Some(sum.value()))),
            _ => None,
        }),
        _ => Ok(false),
    }
}

/// [`AggregateFunction::finalize`] of each of `states` on the typed data of `column`, for counts,
/// sums and averages whose result is of the type `finalize` makes. False for the others.
fn finalize_states_typed<R: ReadState>(
    kind: AggregateKind,
    states: &[R],
    return_type: &LogicalType,
    input: Option<&LogicalType>,
    column: &mut Vector,
) -> Result<bool> {
    use AggregateKind::*;
    use StateNumbers as S;
    let max_width = pintaildb_common::types::decimal::MAX_WIDTH;
    match kind {
        CountStar | Count if *return_type == LogicalType::BIGINT => {
            write_typed::<i64, R>(states, column, |state| match state.numbers() {
                S::Count(n) => Some(Ok(Some(n))),
                _ => None,
            })
        }
        SumInteger | SumNoOverflow if *return_type == LogicalType::HUGEINT => {
            write_typed::<i128, R>(states, column, |state| match state.numbers() {
                S::Integer { count: 0, .. } => Some(Ok(None)),
                S::Integer { sum, .. } => Some(Ok(Some(sum))),
                _ => None,
            })
        }
        SumDecimal => {
            let Some((_, scale)) = return_type.decimal_properties() else {
                return Ok(false);
            };
            if *return_type != LogicalType::decimal(max_width, scale) || column.physical_type() != PhysicalType::Int128
            {
                return Ok(false);
            }
            let limit = 10u128.pow(max_width as u32);
            write_typed::<i128, R>(states, column, |state| match state.numbers() {
                S::Integer { count: 0, .. } => Some(Ok(None)),
                S::Integer { sum, .. } if sum.unsigned_abs() >= limit => Some(Err(Error::new(
                    ErrorKind::OutOfRange,
                    format!("Overflow in SUM of DECIMAL: the result does not fit in DECIMAL({max_width})"),
                ))),
                S::Integer { sum, .. } => Some(Ok(Some(sum))),
                _ => None,
            })
        }
        AvgInteger if *return_type == LogicalType::DOUBLE => {
            write_typed::<f64, R>(states, column, |state| match state.numbers() {
                S::Integer { count: 0, .. } => Some(Ok(None)),
                S::Integer { sum, count } => Some(Ok(Some(int_to_double(sum) / count as f64))),
                _ => None,
            })
        }
        AvgDecimal if *return_type == LogicalType::DOUBLE => {
            let Some((_, scale)) = input.and_then(|t| t.decimal_properties()) else {
                return Ok(false);
            };
            let power = uhuge_to_double(10u128.pow(scale as u32));
            write_typed::<f64, R>(states, column, |state| match state.numbers() {
                S::Integer { count: 0, .. } => Some(Ok(None)),
                S::Integer { sum, count } => Some(Ok(Some(int_to_double(sum) / (count as f64 * power)))),
                _ => None,
            })
        }
        SumDouble | AvgDouble if *return_type == LogicalType::DOUBLE => {
            let average = kind == AvgDouble;
            write_typed::<f64, R>(states, column, |state| match state.numbers() {
                S::Double { count: 0, .. } => Some(Ok(None)),
                S::Double { sum, count } if average => Some(Ok(Some(sum / count as f64))),
                S::Double { sum, .. } => Some(Ok(Some(sum))),
                _ => None,
            })
        }
        Holistic(super::holistic::Holistic::ApproxCountDistinct) if *return_type == LogicalType::BIGINT => {
            write_typed::<i64, R>(states, column, |state| match state.numbers() {
                S::Sketch(count) => Some(Ok(Some(count))),
                // (a group before its first value)
                S::Deviation(Dev { count: 0, .. }) => Some(Ok(Some(0))),
                _ => None,
            })
        }
        Holistic(holistic)
            if (super::holistic_states::takes_numbers(holistic) || super::holistic_states::takes_pairs(holistic))
                && *return_type == LogicalType::DOUBLE =>
        {
            write_typed::<f64, R>(states, column, |state| match state.numbers() {
                S::Folded(result) => Some(Ok(result)),
                // (a group before its first row)
                S::Deviation(Dev { count: 0, .. }) => Some(Ok(None)),
                _ => None,
            })
        }
        Holistic(holistic) if reduces(holistic) => {
            macro_rules! bits {
                ($t:ty, $of:expr) => {
                    write_typed::<$t, R>(states, column, |state| match state.numbers() {
                        S::Integer { sum: bits, .. } => Some(Ok(Some($of(bits)))),
                        // (a group before its first value)
                        S::Deviation(Dev { count: 0, .. }) => Some(Ok(None)),
                        _ => None,
                    })
                };
            }
            match return_type.physical_type() {
                PhysicalType::Bool => bits!(bool, |bits: i128| bits != 0),
                PhysicalType::Int8 => bits!(i8, |bits: i128| bits as i8),
                PhysicalType::Int16 => bits!(i16, |bits: i128| bits as i16),
                PhysicalType::Int32 => bits!(i32, |bits: i128| bits as i32),
                PhysicalType::Int64 => bits!(i64, |bits: i128| bits as i64),
                PhysicalType::Int128 => bits!(i128, |bits: i128| bits),
                PhysicalType::UInt8 => bits!(u8, |bits: i128| bits as u8),
                PhysicalType::UInt16 => bits!(u16, |bits: i128| bits as u16),
                PhysicalType::UInt32 => bits!(u32, |bits: i128| bits as u32),
                PhysicalType::UInt64 => bits!(u64, |bits: i128| bits as u64),
                PhysicalType::UInt128 => bits!(u128, |bits: i128| bits as u128),
                _ => Ok(false),
            }
        }
        Holistic(holistic) if is_deviation(holistic) && *return_type == LogicalType::DOUBLE => {
            write_typed::<f64, R>(states, column, |state| match state.numbers() {
                S::Deviation(dev) => Some(Ok(dev.result(holistic))),
                _ => None,
            })
        }
        _ => Ok(false),
    }
}

/// [`StateFinalizer::finalize_vector`] of exported counts and sums, whose state is the number they finalize to
/// (a count of rows, or the sum of at least one: an exported sum of none is NULL): copied from the typed data of the
/// states into the result, with no state made per row; `None` for the other states and results.
fn finalize_numbers(
    kind: AggregateKind,
    states: &Vector,
    count: usize,
    result_type: &LogicalType,
) -> Result<Option<Vector>> {
    use AggregateKind::*;
    fn copy<S: NativeType, T: NativeType>(
        states: &Vector,
        count: usize,
        result_type: &LogicalType,
        convert: impl Fn(S) -> Result<T>,
    ) -> Result<Option<Vector>> {
        let unified = states.to_unified(count);
        let data = unified.data::<S>();
        let mut column = Vector::new(result_type.clone(), count.max(1));
        let mut nulls = Vec::new();
        let out = column.data_mut::<T>();
        for (row, out) in out.iter_mut().enumerate().take(count) {
            let at = unified.sel.get(row);
            if unified.validity.is_valid(at) {
                *out = convert(data[at])?;
            } else {
                nulls.push(row);
            }
        }
        let validity = column.validity_mut();
        for row in nulls {
            validity.set_invalid(row);
        }
        Ok(Some(column))
    }
    let decimal_limit = || {
        let max_width = pintaildb_common::types::decimal::MAX_WIDTH;
        let scale = result_type.decimal_properties()?.1;
        (*result_type == LogicalType::decimal(max_width, scale)).then(|| (10u128.pow(max_width as u32), max_width))
    };
    let overflow = |max_width| {
        Error::new(
            ErrorKind::OutOfRange,
            format!("Overflow in SUM of DECIMAL: the result does not fit in DECIMAL({max_width})"),
        )
    };
    match (kind, states.physical_type(), result_type.physical_type()) {
        (CountStar | Count, PhysicalType::Int64, _) if *result_type == LogicalType::BIGINT => {
            copy::<i64, i64>(states, count, result_type, Ok)
        }
        (SumInteger | SumNoOverflow, PhysicalType::Int128, _) if *result_type == LogicalType::HUGEINT => {
            copy::<i128, i128>(states, count, result_type, Ok)
        }
        (SumInteger | SumNoOverflow, PhysicalType::Int64, _) if *result_type == LogicalType::HUGEINT => {
            copy::<i64, i128>(states, count, result_type, |sum| Ok(i128::from(sum)))
        }
        (SumDecimal, PhysicalType::Int128, PhysicalType::Int128) => match decimal_limit() {
            Some((limit, max_width)) => copy::<i128, i128>(states, count, result_type, |sum| {
                if sum.unsigned_abs() >= limit {
                    Err(overflow(max_width))
                } else {
                    Ok(sum)
                }
            }),
            None => Ok(None),
        },
        (SumDecimal, PhysicalType::Int64, PhysicalType::Int128) => match decimal_limit() {
            Some(_) => copy::<i64, i128>(states, count, result_type, |sum| Ok(i128::from(sum))),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

/// [`import_states_typed`] of the states that are STRUCTs of numbers: the averages' and the deviations'. A NULL
/// field leaves what the empty state has, 0.
fn import_structs_typed(
    kind: AggregateKind,
    vector: &Vector,
    count: usize,
) -> Option<(Vec<AggregateState>, Vec<usize>)> {
    use AggregateKind::*;
    use AggregateState as S;
    fn field<T: NativeType + Default>(column: &Vector, count: usize) -> Vec<T> {
        let unified = column.to_unified(count);
        let data = unified.data::<T>();
        (0..count)
            .map(|row| {
                let at = unified.sel.get(row);
                if unified.validity.is_valid(at) {
                    data[at]
                } else {
                    T::default()
                }
            })
            .collect()
    }
    let known = match kind {
        AvgInteger | AvgDecimal | AvgDouble | SumDouble => true,
        Holistic(holistic) => is_deviation(holistic),
        _ => false,
    };
    if !known {
        return None;
    }
    let mut vector = vector.clone();
    vector.flatten(count);
    let physical: Vec<PhysicalType> = vector.struct_children().iter().map(Vector::physical_type).collect();
    let integers = |counts: &Vector, sums: Vec<i128>| -> Vec<AggregateState> {
        let counts = field::<u64>(counts, count);
        let states = sums.into_iter().zip(counts);
        states.map(|(sum, count)| S::Integer { sum, count }).collect()
    };
    let mut states = match (kind, vector.struct_children(), physical.as_slice()) {
        (AvgInteger | AvgDecimal, [counts, sums], [PhysicalType::UInt64, PhysicalType::Int128]) => {
            integers(counts, field::<i128>(sums, count))
        }
        (AvgInteger | AvgDecimal, [counts, sums], [PhysicalType::UInt64, PhysicalType::Int64]) => {
            let sums = field::<i64>(sums, count).into_iter().map(i128::from);
            integers(counts, sums.collect())
        }
        (AvgDouble, [counts, sums], [PhysicalType::UInt64, PhysicalType::Double]) => {
            let states = field::<f64>(sums, count).into_iter().zip(field::<u64>(counts, count));
            states
                .map(|(sum, count)| S::Double {
                    sum: Box::new(ExactSum::of(sum)),
                    count,
                })
                .collect()
        }
        (SumDouble, sums, _) => read_exact_sums(sums, count)?
            .into_iter()
            .map(|sum| S::Double {
                sum: Box::new(sum),
                count: 1,
            })
            .collect(),
        (AvgDouble, [counts, sums @ ..], [PhysicalType::UInt64, ..]) => read_exact_sums(sums, count)?
            .into_iter()
            .zip(field::<u64>(counts, count))
            .map(|(sum, count)| S::Double {
                sum: Box::new(sum),
                count,
            })
            .collect(),
        (Holistic(_), [counts, means, squares], [PhysicalType::UInt64, PhysicalType::Double, PhysicalType::Double]) => {
            let counts = field::<u64>(counts, count).into_iter();
            let states = counts.zip(field::<f64>(means, count)).zip(field::<f64>(squares, count));
            states
                .map(|((count, mean), dsquared)| S::Deviation(Dev { count, mean, dsquared }))
                .collect::<Vec<_>>()
        }
        _ => return None,
    };
    let validity = vector.validity();
    let nulls: Vec<usize> = if validity.all_valid() {
        Vec::new()
    } else {
        (0..count).filter(|&row| !validity.is_valid(row)).collect()
    };
    for &row in &nulls {
        states[row] = kind.initial_state();
    }
    Some((states, nulls))
}

/// [`value_to_state_of`] of the first `count` rows of `vector`, a vector of exported states whose
/// layout is a number or a STRUCT of numbers ([`export_states_typed`]), read from its typed data; and
/// the rows that are NULL. `None` for the other states.
fn import_states_typed(
    kind: AggregateKind,
    vector: &Vector,
    count: usize,
) -> Option<(Vec<AggregateState>, Vec<usize>)> {
    use AggregateKind::*;
    use AggregateState as S;
    if vector.physical_type() == PhysicalType::Struct {
        return import_structs_typed(kind, vector, count);
    }
    let unified = vector.to_unified(count);
    let mut nulls = Vec::new();
    let mut read = |make: &dyn Fn(usize) -> AggregateState, initial: AggregateState| -> Vec<AggregateState> {
        (0..count)
            .map(|row| {
                let at = unified.sel.get(row);
                if unified.validity.is_valid(at) {
                    make(at)
                } else {
                    nulls.push(row);
                    initial.clone()
                }
            })
            .collect()
    };
    let states = match (kind, vector.physical_type()) {
        (CountStar | Count, PhysicalType::Int64) => {
            let data = unified.data::<i64>();
            read(&|at| S::Count(data[at]), S::Count(0))
        }
        (SumInteger | SumNoOverflow | SumDecimal, PhysicalType::Int128) => {
            let data = unified.data::<i128>();
            read(
                &|at| S::Integer {
                    sum: data[at],
                    count: 1,
                },
                kind.initial_state(),
            )
        }
        (SumInteger | SumNoOverflow | SumDecimal, PhysicalType::Int64) => {
            let data = unified.data::<i64>();
            read(
                &|at| S::Integer {
                    sum: i128::from(data[at]),
                    count: 1,
                },
                kind.initial_state(),
            )
        }
        (SumDouble, PhysicalType::Double) => {
            let data = unified.data::<f64>();
            read(
                &|at| S::Double {
                    sum: Box::new(ExactSum::of(data[at])),
                    count: 1,
                },
                kind.initial_state(),
            )
        }
        _ => return None,
    };
    Some((states, nulls))
}

/// An integral state field of type `ty` (BIGINT or HUGEINT).
fn integer_of(value: i128, ty: &LogicalType) -> Result<Value> {
    if ty.id() == LogicalTypeId::BigInt {
        let value = i64::try_from(value).map_err(|_| {
            Error::new(
                ErrorKind::OutOfRange,
                format!("Overflow in aggregate state: {value} does not fit in a BIGINT"),
            )
        })?;
        return Ok(Value::bigint(value));
    }
    Ok(Value::hugeint(value))
}

/// `AggregateStateSerialization::DeserializeStates`: the state a value of its layout holds. A
/// NULL state, and a NULL field, leave the empty state as it is.
fn value_to_state(kind: AggregateKind, value: &Value, ty: &LogicalType) -> Result<AggregateState> {
    value_to_state_of(kind, value, &ty.state_layout())
}

/// [`value_to_state`] with the layout of the state type worked out already, for many values of one type.
fn value_to_state_of(kind: AggregateKind, value: &Value, layout: &LogicalType) -> Result<AggregateState> {
    use AggregateKind::*;
    use AggregateState as S;
    let mut state = kind.initial_state();
    if value.is_null() {
        return Ok(state);
    }
    // the value of the state, as a value of its layout rather than of the state type
    let value = &Value::new(layout.clone(), value.data().clone())?;
    if let Holistic(_) = kind {
        return Ok(S::Exported(Box::new(value.clone())));
    }
    let integer = |value: &Value| value.as_i128().ok_or_else(state_failure);
    let double = |value: &Value| match value.data() {
        ValueData::Double(d) => Ok(*d),
        _ => Err(state_failure()),
    };
    match (&mut state, value.data()) {
        (S::Count(n), _) => *n = i64::try_from(integer(value)?).map_err(|_| state_failure())?,
        (S::Integer { .. } | S::Double { .. }, ValueData::Struct(fields)) if is_avg(kind) => {
            let [seen, total, ..] = fields.as_slice() else {
                return Err(state_failure());
            };
            let seen = if seen.is_null() {
                0
            } else {
                u64::try_from(integer(seen)?).map_err(|_| state_failure())?
            };
            match &mut state {
                S::Integer { sum, count } => {
                    *count = seen;
                    if !total.is_null() {
                        *sum = integer(total)?;
                    }
                }
                S::Double { sum, count } => {
                    *count = seen;
                    **sum = sum_of_fields(&fields[1..])?;
                }
                _ => unreachable!("an average state"),
            }
        }
        (S::Integer { sum, count }, _) => {
            *sum = integer(value)?;
            *count = 1;
        }
        (S::Double { sum, count }, ValueData::Struct(fields)) => {
            **sum = sum_of_fields(fields)?;
            *count = 1;
        }
        (S::Double { sum, count }, _) => {
            **sum = ExactSum::of(double(value)?);
            *count = 1;
        }
        (S::Extreme(current), _) => {
            let key = value_keys(&Vector::constant(value), 1)?
                .pop()
                .ok_or_else(state_failure)?;
            *current = Some(Box::new((key, value.clone())));
        }
        (S::Value(current), ValueData::Struct(fields)) if matches!(kind, First | Last | AnyValue) => {
            let [inner] = fields.as_slice() else {
                return Err(state_failure());
            };
            *current = Some(Box::new(inner.clone()));
        }
        (S::List(current), ValueData::List(items)) => *current = Some(items.clone()),
        _ => return Err(state_failure()),
    }
    Ok(state)
}

/// A state as bytes, the value of an `AGGREGATE_STATE`: a tag and what the state holds.
fn encode_state(state: &AggregateState) -> Result<Vec<u8>> {
    let (tag, first, second) = match state {
        AggregateState::Count(n) => (0, Value::bigint(*n), Value::sql_null()),
        AggregateState::Integer { sum, count } => (1, Value::hugeint(*sum), Value::ubigint(*count)),
        AggregateState::Double { sum, count } => (2, Value::double(sum.value()), Value::ubigint(*count)),
        AggregateState::Extreme(Some(extreme)) => (3, Value::blob(extreme.0.clone()), extreme.1.clone()),
        AggregateState::Extreme(None) => (4, Value::sql_null(), Value::sql_null()),
        AggregateState::Value(Some(value)) => (5, Value::clone(value), Value::sql_null()),
        AggregateState::Value(None) => (6, Value::sql_null(), Value::sql_null()),
        AggregateState::List(Some(values)) => (7, values_list(values)?, Value::sql_null()),
        AggregateState::List(None) => (8, Value::sql_null(), Value::sql_null()),
        AggregateState::Rows(rows) => (9, values_list(rows)?, Value::sql_null()),
        // read back as the rows it stands for
        AggregateState::Best(best) => (9, values_list(std::slice::from_ref(&best.1))?, Value::sql_null()),
        AggregateState::Deviation(_)
        | AggregateState::Quantile(_)
        | AggregateState::Listed(_)
        | AggregateState::Parts(_)
        | AggregateState::Nested(_)
        | AggregateState::Points(_)
        | AggregateState::Joined(_)
        | AggregateState::Counted(_)
        | AggregateState::Folding(_)
        | AggregateState::Collecting(_)
        | AggregateState::Exported(_)
        | AggregateState::User(_) => {
            return Err(state_failure());
        }
    };
    let fields = vec![
        ("tag".to_string(), Value::utinyint(tag)),
        ("first".to_string(), first),
        ("second".to_string(), second),
    ];
    Ok(BinarySerializer::serialize(
        &Value::struct_value(fields),
        SerializationOptions::default(),
    ))
}

fn values_list(values: &[Value]) -> Result<Value> {
    let child = values
        .first()
        .map_or(LogicalType::SQLNULL, |v| v.logical_type().clone());
    Value::list(child, values.to_vec())
}

pub(super) fn state_failure() -> Error {
    Error::new(ErrorKind::InvalidInput, "Invalid aggregate state")
}

/// The state that [`encode_state`] wrote.
fn decode_state(bytes: &[u8]) -> Result<AggregateState> {
    let value: Value = BinaryDeserializer::deserialize(bytes)?;
    let ValueData::Struct(fields) = value.data() else {
        return Err(state_failure());
    };
    let [tag, first, second] = fields.as_slice() else {
        return Err(state_failure());
    };
    let list = |value: &Value| -> Result<Vec<Value>> {
        match value.data() {
            ValueData::List(items) => Ok(items.clone()),
            _ => Err(state_failure()),
        }
    };
    let count = || second.as_i128().unwrap_or(0) as u64;
    Ok(match tag.as_i128() {
        Some(0) => AggregateState::Count(first.as_i128().unwrap_or(0) as i64),
        Some(1) => AggregateState::Integer {
            sum: first.as_i128().unwrap_or(0),
            count: count(),
        },
        Some(2) => AggregateState::Double {
            sum: match first.data() {
                ValueData::Double(sum) => Box::new(ExactSum::of(*sum)),
                _ => return Err(state_failure()),
            },
            count: count(),
        },
        Some(3) => match first.data() {
            ValueData::Bytes(key) => AggregateState::Extreme(Some(Box::new((key.clone(), second.clone())))),
            _ => return Err(state_failure()),
        },
        Some(4) => AggregateState::Extreme(None),
        Some(5) => AggregateState::Value(Some(Box::new(first.clone()))),
        Some(6) => AggregateState::Value(None),
        Some(7) => AggregateState::List(Some(list(first)?)),
        Some(8) => AggregateState::List(None),
        Some(9) => AggregateState::Rows(list(first)?),
        _ => return Err(state_failure()),
    })
}

/// `StateCombine`
pub fn combine_states(kind: AggregateKind, left: AggregateState, right: AggregateState) -> Result<AggregateState> {
    use AggregateState as S;
    let overflow = || Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine");
    if kind == AggregateKind::User {
        return super::udf::combine_user_states(left, right);
    }
    Ok(match (left, right) {
        (S::Count(a), S::Count(b)) => S::Count(a.checked_add(b).ok_or_else(overflow)?),
        // the bits of [`AggregateFunction::reduces_bits`]; not the sums of a `combine_aggr`, which add up below
        (S::Integer { sum: a, .. }, S::Integer { sum: b, .. })
            if let AggregateKind::Holistic(holistic) = kind
                && reduces(holistic) =>
        {
            S::Integer {
                sum: reduce_bits(holistic, a, b),
                count: 1,
            }
        }
        (S::Integer { sum: a, count: x }, S::Integer { sum: b, count: y }) => S::Integer {
            sum: a.checked_add(b).ok_or_else(overflow)?,
            count: x.checked_add(y).ok_or_else(overflow)?,
        },
        (S::Double { sum: mut a, count: x }, S::Double { sum: b, count: y }) => {
            a.combine(&b);
            S::Double {
                sum: a,
                count: x.checked_add(y).ok_or_else(overflow)?,
            }
        }
        (S::Extreme(None), other) | (other, S::Extreme(None)) => other,
        (S::Extreme(Some(a)), S::Extreme(Some(b))) => {
            let keep_left = if kind == AggregateKind::Min {
                a.0 <= b.0
            } else {
                a.0 >= b.0
            };
            S::Extreme(Some(if keep_left { a } else { b }))
        }
        (S::Value(None), other) | (other, S::Value(None)) => other,
        (S::Value(Some(a)), S::Value(Some(b))) => match kind {
            AggregateKind::Last => S::Value(Some(b)),
            // any_value skips NULLs, which a state has only until there is another value
            AggregateKind::AnyValue if a.is_null() => S::Value(Some(b)),
            AggregateKind::SumBignum => {
                return Err(crate::unported("combining states of the sum of BIGNUMs"));
            }
            _ => S::Value(Some(a)),
        },
        (S::List(None), other) | (other, S::List(None)) => other,
        (S::List(Some(mut a)), S::List(Some(b))) => {
            a.extend(b);
            S::List(Some(a))
        }
        (S::Rows(mut a), S::Rows(b)) => {
            a.extend(b);
            S::Rows(a)
        }
        (S::Deviation(mut a), S::Deviation(b)) => {
            a.combine(&b)?;
            S::Deviation(a)
        }
        // the one with the better key; of equal ones the left, as C++ combines `ArgMinMaxState`s
        (S::Best(a), S::Best(b)) => {
            let greatest = arg_extreme_of(kind).is_some_and(|(greatest, _)| greatest);
            S::Best(if beats(b.0.as_deref(), a.0.as_deref(), greatest) {
                b
            } else {
                a
            })
        }
        (S::Best(a), S::Rows(b)) if !b.is_empty() => S::Rows(std::iter::once(a.1).chain(b).collect()),
        (S::Rows(mut a), S::Best(b)) if !a.is_empty() => {
            a.push(b.1);
            S::Rows(a)
        }
        (S::Quantile(mut a), S::Quantile(b)) => {
            a.append(*b)?;
            S::Quantile(a)
        }
        (S::Listed(mut a), S::Listed(b)) => {
            a.append(*b)?;
            S::Listed(a)
        }
        (S::Parts(mut a), S::Parts(b)) => {
            a.extend(b);
            S::Parts(a)
        }
        (S::Parts(mut a), S::Listed(b)) => {
            a.push(*b);
            S::Parts(a)
        }
        (S::Listed(a), S::Parts(b)) => S::Parts(std::iter::once(*a).chain(b).collect()),
        (S::Nested(mut a), S::Nested(b)) => {
            a.append(&b);
            S::Nested(a)
        }
        (S::Points(mut a), S::Points(b)) => {
            a.append(*b)?;
            S::Points(a)
        }
        (S::Joined(mut a), S::Joined(b)) => {
            a.append(&b);
            S::Joined(a)
        }
        (S::Counted(mut a), S::Counted(b)) => {
            a.append(*b);
            S::Counted(a)
        }
        (S::Folding(mut a), S::Folding(b)) => {
            a.combine(*b)?;
            S::Folding(a)
        }
        (S::Folding(mut a), S::Rows(b)) => {
            for row in b {
                a.push(row, 256)?;
            }
            S::Folding(a)
        }
        (S::Rows(a), S::Folding(b)) if !a.is_empty() => {
            let AggregateKind::Holistic(holistic) = kind else {
                return Err(state_failure());
            };
            let mut a = super::holistic_states::Folding::new(holistic, a)?;
            a.combine(*b)?;
            S::Folding(Box::new(a))
        }
        // a group before its first rows, of an aggregate whose state is then one of numbers
        (S::Rows(rows), other) | (other, S::Rows(rows)) if rows.is_empty() => other,
        _ => return Err(state_failure()),
    })
}

/// The aggregate an `AGGREGATE_STATE` type is of.
pub(super) fn state_function(ty: &LogicalType) -> Result<Arc<AggregateFunction>> {
    Ok(resolve_state(ty)?.0)
}

/// The aggregate an `AGGREGATE_STATE` type is of, and its result. A state read from a database file says only the
/// function's name and the types it was bound with, so the aggregate is bound again (`BindExportedAggregate`).
pub fn resolve_state(ty: &LogicalType) -> Result<(Arc<AggregateFunction>, LogicalType)> {
    use crate::planner::expression::BoundExpr;
    let (name, overload, arguments, result) = ty.aggregate_state_info().ok_or_else(state_failure)?;
    let set = super::BuiltinFunctions::get()
        .aggregate(name)
        .ok_or_else(state_failure)?;
    if overload != pintaildb_common::types::UNRESOLVED_OVERLOAD {
        let function = set
            .functions
            .get(overload as usize)
            .cloned()
            .ok_or_else(state_failure)?;
        return Ok((function, result.clone()));
    }
    let constants = ty.aggregate_state_constants();
    let placeholders = arguments
        .iter()
        .enumerate()
        .map(|(at, argument)| match constants.get(at).cloned().flatten() {
            Some(constant) if argument.id() == LogicalTypeId::Any => BoundExpr::constant(constant),
            Some(constant) => BoundExpr::constant(constant).cast_to(argument, false),
            None if argument.id() == LogicalTypeId::Any => BoundExpr::constant(Value::sql_null()),
            None => BoundExpr::constant(Value::null(argument.clone())),
        })
        .collect();
    let bound =
        super::binder::as_bound_before(|| super::binder::bind_aggregate_function(set, placeholders, None, false))?;
    let mut result = bound.return_type;
    // the state of a list is its result; with ORDER BY it is the list of its rows
    if bound.function.kind == AggregateKind::List {
        result = match arguments.first() {
            Some(argument) if !ty.aggregate_state_orders().is_empty() => LogicalType::list(argument.clone()),
            _ => ty.state_layout(),
        };
    }
    // an argument kept as ANY binds to NULL: the result of a state that is its result (or holds it) is its layout's
    if result.id() == LogicalTypeId::SqlNull {
        let layout = ty.state_layout();
        result = match bound.function.kind {
            AggregateKind::Min | AggregateKind::Max => layout,
            AggregateKind::First | AggregateKind::Last | AggregateKind::AnyValue => layout
                .struct_children()
                .first()
                .map_or(result, |(_, child)| child.clone()),
            _ => result,
        };
    }
    Ok((bound.function, result))
}

fn state_bytes(value: &Value) -> Result<&[u8]> {
    match value.data() {
        ValueData::Bytes(bytes) => Ok(bytes),
        _ => Err(state_failure()),
    }
}

/// The state a value of the `AGGREGATE_STATE` type `ty` holds, in either form.
fn read_state(kind: AggregateKind, value: &Value, ty: &LogicalType) -> Result<AggregateState> {
    if ty.is_aggregate_state() {
        value_to_state(kind, value, ty)
    } else {
        decode_state(state_bytes(value)?)
    }
}

/// A state as a value of the `AGGREGATE_STATE` type `ty`, in its form.
pub fn write_state(kind: AggregateKind, state: &AggregateState, ty: &LogicalType) -> Result<Value> {
    if ty.is_aggregate_state() {
        state_to_value(kind, state, ty)
    } else {
        Value::new(ty.clone(), ValueData::Bytes(encode_state(state)?))
    }
}

/// `finalize`: the result of the aggregate from a state.
pub fn finalize_state(value: &Value, ty: &LogicalType) -> Result<Value> {
    StateFinalizer::new(ty).finalize(value)
}

/// [`finalize_state`] for the values of one state type, as `finalize(state)` takes them a vector at a time: the
/// aggregate the type names and the layout of its states are found once, when the first value needs them.
pub struct StateFinalizer<'a> {
    ty: &'a LogicalType,
    /// the aggregate, its result type and the layout of its states
    resolved: std::cell::OnceCell<(Arc<AggregateFunction>, LogicalType, LogicalType)>,
}

impl<'a> StateFinalizer<'a> {
    pub fn new(ty: &'a LogicalType) -> Self {
        Self {
            ty,
            resolved: std::cell::OnceCell::new(),
        }
    }

    /// The aggregate the state type names, its result type and the layout of its states, found once.
    fn resolved(&self) -> Result<&(Arc<AggregateFunction>, LogicalType, LogicalType)> {
        Ok(match self.resolved.get() {
            Some(resolved) => resolved,
            None => {
                let (function, result) = resolve_state(self.ty)?;
                self.resolved.get_or_init(|| (function, result, self.ty.state_layout()))
            }
        })
    }

    /// [`finalize`](Self::finalize) of the first `count` rows of `states` into `result`, on the vectors' typed data,
    /// for the exported states of counts and sums. False, with `result` untouched, for the other states, which are
    /// finalized a value at a time.
    pub fn finalize_vector(&self, states: &Vector, count: usize, result: &mut Vector) -> Result<bool> {
        let ty = self.ty;
        if !ty.is_aggregate_state() || !ty.aggregate_state_orders().is_empty() {
            return Ok(false);
        }
        let (.., arguments, _) = ty.aggregate_state_info().ok_or_else(state_failure)?;
        let (function, result_type, _) = self.resolved()?;
        if function.user.is_some() || function.export.is_some() || result.logical_type() != result_type {
            return Ok(false);
        }
        if function.kind == AggregateKind::Holistic(Holistic::Lttb) {
            let n = ty.aggregate_state_constants().get(2).cloned().flatten();
            let target = super::lttb::target_of(&n.ok_or_else(state_failure)?)?;
            let points = super::lttb::read_states(states, count, target)?;
            let mut points: Vec<AggregateState> = points
                .into_iter()
                .map(|points| {
                    points.map_or(AggregateState::List(None), |points| {
                        AggregateState::Points(Box::new(points))
                    })
                })
                .collect();
            let mut column = Vector::new(result_type.clone(), count.max(1));
            write_lists(&mut points, &mut column, &super::ranks::alone)?;
            *result = column;
            return Ok(true);
        }
        if let Some(column) = finalize_numbers(function.kind, states, count, result_type)? {
            *result = column;
            return Ok(true);
        }
        let Some((imported, nulls)) = import_states_typed(function.kind, states, count) else {
            return Ok(false);
        };
        let mut column = Vector::new(result_type.clone(), count.max(1));
        if !finalize_states_typed(function.kind, &imported, result_type, arguments.first(), &mut column)? {
            return Ok(false);
        }
        // a NULL state finalizes to NULL, a count's included
        let validity = column.validity_mut();
        for row in nulls {
            validity.set_invalid(row);
        }
        *result = column;
        Ok(true)
    }

    pub fn finalize(&self, value: &Value) -> Result<Value> {
        let ty = self.ty;
        if !ty.aggregate_state_orders().is_empty() {
            return finalize_sorted(value, ty);
        }
        let (.., arguments, _) = ty.aggregate_state_info().ok_or_else(state_failure)?;
        let (function, result, layout) = self.resolved()?;
        if value.is_null() {
            return Ok(Value::null(result.clone()));
        }
        if function.kind == AggregateKind::Holistic(Holistic::Lttb) {
            let mut column = Vector::new(result.clone(), 1);
            if self.finalize_vector(&Vector::constant(value), 1, &mut column)? {
                return Ok(column.get_value(0));
            }
        }
        // a state of C++'s layout of an aggregate pintail computes from its rows, with what its arguments were bound to
        if let AggregateKind::Holistic(holistic) = function.kind
            && ty.is_aggregate_state()
        {
            let layout = Value::new(layout.clone(), value.data().clone())?;
            return super::holistic_states::finalize(holistic, &layout, result, ty.aggregate_state_constants());
        }
        let state = if ty.is_aggregate_state() {
            value_to_state_of(function.kind, value, layout)?
        } else {
            read_state(function.kind, value, ty)?
        };
        function.finalize(&state, result, arguments.first())
    }
}

/// `SortedAggregateFunction::Finalize` of an exported state: the buffered rows sorted by their keys, then given to
/// the aggregate in that order. The argument columns come first in a row, and are read as the signature's types;
/// an argument bound to a constant is that constant.
fn finalize_sorted(value: &Value, ty: &LogicalType) -> Result<Value> {
    use crate::planner::expression::BoundExpr;
    let (name, _, arguments, _) = ty.aggregate_state_info().ok_or_else(state_failure)?;
    let constants = ty.aggregate_state_constants();
    let set = super::BuiltinFunctions::get()
        .aggregate(name)
        .ok_or_else(state_failure)?;
    // an ANY argument is of the type of its buffered column
    let columns: Vec<LogicalType> = ty
        .state_layout()
        .child_type()
        .map(|row| row.struct_children().iter().map(|(_, t)| t.clone()).collect())
        .unwrap_or_default();
    let arguments: Vec<LogicalType> = arguments
        .iter()
        .enumerate()
        .map(|(at, argument)| match (argument.id(), columns.get(at)) {
            (LogicalTypeId::Any, Some(column)) => column.clone(),
            _ => argument.clone(),
        })
        .collect();
    let placeholders = arguments
        .iter()
        .enumerate()
        .map(|(at, argument)| match constants.get(at).cloned().flatten() {
            Some(constant) => BoundExpr::constant(constant).cast_to(argument, false),
            None => BoundExpr::constant(Value::null(argument.clone())),
        })
        .collect();
    let bound =
        super::binder::as_bound_before(|| super::binder::bind_aggregate_function(set, placeholders, None, false))?;
    // an empty buffer (NULL) is the aggregate of no rows: count's is 0
    let empty = Vec::new();
    let items = match value.data() {
        ValueData::List(items) => items,
        _ => &empty,
    };
    // `SortedAggregateFunction::SortRows`: stable, by each key in turn
    let orders = ty.aggregate_state_orders();
    let column = |item: &Value, at: u32| match item.data() {
        ValueData::Struct(fields) => fields.get(at as usize).cloned().unwrap_or_else(Value::sql_null),
        _ => Value::sql_null(),
    };
    let mut order: Vec<usize> = (0..items.len()).collect();
    let mut failure = None;
    order.sort_by(|&a, &b| {
        for key in orders {
            let (x, y) = (column(&items[a], key.column), column(&items[b], key.column));
            let ordering = match (x.is_null(), y.is_null()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => {
                    if key.nulls_first {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                }
                (false, true) => {
                    if key.nulls_first {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    }
                }
                (false, false) => {
                    let ordering = super::holistic::compare(&x, &y, x.logical_type()).unwrap_or_else(|error| {
                        failure.get_or_insert(error);
                        std::cmp::Ordering::Equal
                    });
                    if key.descending { ordering.reverse() } else { ordering }
                }
            };
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        std::cmp::Ordering::Equal
    });
    if let Some(error) = failure {
        return Err(error);
    }
    // the arguments of each row, as the aggregate takes them
    let argument_of = |item: &Value, at: usize, ty: &LogicalType| -> Result<Value> {
        let value = match constants.get(at).cloned().flatten() {
            Some(constant) => constant,
            None => column(item, at as u32),
        };
        if value.logical_type() == ty || ty.id() == LogicalTypeId::Any {
            Ok(value)
        } else {
            crate::execution::parquet::cast_value(&value, ty)
        }
    };
    let function = bound.function.clone();
    let mut states = vec![function.kind.initial_state()];
    if let Some(child) = bound.children.first() {
        let input_type = child.return_type.clone();
        let packed = matches!(function.kind, AggregateKind::Holistic(_)) && arguments.len() > 1;
        let mut input = Vector::new(input_type.clone(), order.len().max(1));
        for (row, &at) in order.iter().enumerate() {
            let value = if packed {
                let fields = input_type
                    .struct_children()
                    .iter()
                    .enumerate()
                    .map(|(i, (_, field))| argument_of(&items[at], i, field))
                    .collect::<Result<Vec<_>>>()?;
                Value::new(input_type.clone(), ValueData::Struct(fields))?
            } else {
                argument_of(&items[at], 0, &input_type)?
            };
            input.set_value(row, &value)?;
        }
        let rows: Vec<(usize, usize)> = (0..order.len()).map(|row| (row, 0)).collect();
        function.update(Some(&input), order.len(), &rows, &mut states)?;
    } else {
        let rows: Vec<(usize, usize)> = (0..order.len()).map(|row| (row, 0)).collect();
        function.update(None, order.len(), &rows, &mut states)?;
    }
    function.finalize(&states[0], &bound.return_type, arguments.first())
}

/// `combine` and `combine_aggr`: a state of the rows of two others.
pub fn combine_state_values(left: &Value, right: &Value, ty: &LogicalType) -> Result<Value> {
    // `AggregateStateCombine`: a NULL state is an empty one, and two of them stay NULL
    if left.is_null() && right.is_null() {
        return Ok(Value::null(ty.clone()));
    }
    // the buffers of an ordered aggregate together: they are sorted when finalized, which merges their orders
    if !ty.aggregate_state_orders().is_empty() {
        let mut rows = Vec::new();
        for side in [left, right] {
            if let ValueData::List(items) = side.data() {
                rows.extend(items.iter().cloned());
            }
        }
        return Value::new(ty.clone(), ValueData::List(rows));
    }
    let function = state_function(ty)?;
    if !ty.is_aggregate_state() && (left.is_null() || right.is_null()) {
        return Ok(if left.is_null() { right } else { left }.clone());
    }
    let (left_state, right_state) = (
        read_state(function.kind, left, ty)?,
        read_state(function.kind, right, ty)?,
    );
    // the states C++ keeps for an aggregate pintail computes from its rows, which may need what the arguments
    // were bound to
    if let AggregateKind::Holistic(holistic) = function.kind
        && ty.is_aggregate_state()
    {
        let layout = ty.state_layout();
        let as_layout = |state: AggregateState| match state {
            AggregateState::Exported(value) => Ok(*value),
            AggregateState::Rows(rows) => super::holistic_states::from_rows(holistic, &rows, &layout),
            AggregateState::Best(best) => {
                super::holistic_states::from_rows(holistic, std::slice::from_ref(&best.1), &layout)
            }
            _ => Err(state_failure()),
        };
        let combined = super::holistic_states::combine(
            holistic,
            &as_layout(left_state)?,
            &as_layout(right_state)?,
            &layout,
            ty.aggregate_state_constants(),
        )?;
        return write_state(function.kind, &AggregateState::Exported(Box::new(combined)), ty);
    }
    let combined = combine_states(function.kind, left_state, right_state)?;
    write_state(function.kind, &combined, ty)
}

/// The aggregates whose states `combine_aggr` combines into an [`AggregateState::Folding`]: a state is large, however
/// few rows it is of, and combining two gives one of the same size.
fn folds_states(kind: super::holistic::Holistic) -> bool {
    use super::holistic::Holistic::*;
    matches!(kind, ApproxCountDistinct | ApproxTopK)
}

/// What the state of a group of `combine_aggr` takes behind its pointer, for the states of type `input`.
pub fn combined_state_bytes(input: &LogicalType) -> usize {
    // (with multiplicities, the states are the first member)
    let states = match input.struct_children() {
        [(_, states), _] if !input.is_aggregate_state() => states,
        _ => input,
    };
    let folding = std::mem::size_of::<super::holistic_states::Folding>() + 32;
    match added_states(states) {
        Ok(Some(AggregateKind::Holistic(super::holistic::Holistic::ApproxCountDistinct))) => {
            folding + super::hyperloglog::M
        }
        // (how many values they keep is in the states)
        Ok(Some(AggregateKind::Holistic(super::holistic::Holistic::ApproxTopK))) => {
            folding + super::top_k::TopK::bytes_of(10)
        }
        _ => 48,
    }
}

/// Gives the registers of the sketches that `rows` names, of `count` exported states, to `add` with the group of each,
/// leaving out NULLs; an error for a row that is not the state of a sketch.
fn read_sketches(
    states: &Vector,
    count: usize,
    rows: &[(usize, usize)],
    mut add: impl FnMut(usize, &[u8; super::hyperloglog::M]) -> Result<()>,
) -> Result<()> {
    use super::hyperloglog::{HyperLogLog, M, PRECISION};
    let mut states = states.clone();
    states.flatten(count);
    let [precisions, lists] = states.struct_children() else {
        return Err(state_failure());
    };
    let (precisions, mut lists) = (precisions.to_unified(count), lists.clone());
    lists.flatten(count);
    let size = lists.list_size();
    let registers = lists.list_child().to_unified(size);
    let (values, all_valid) = (registers.data::<u8>(), registers.validity.all_valid());
    let entries = lists.data::<pintaildb_common::types::ListEntry>();
    for &(row, group) in rows {
        if !states.validity().is_valid(row) {
            continue;
        }
        let at = precisions.sel.get(row);
        let whole = all_valid
            && lists.validity().is_valid(row)
            && precisions.validity.is_valid(at)
            && precisions.data::<u8>()[at] as usize == PRECISION
            && entries[row].length as usize == M;
        if whole {
            let start = entries[row].offset as usize;
            let mut gathered = [0; M];
            let read = match &registers.sel {
                SelectionVector::Identity => values[start..].first_chunk::<M>().ok_or_else(state_failure)?,
                sel => {
                    for (i, register) in gathered.iter_mut().enumerate() {
                        *register = values[sel.get(start + i)];
                    }
                    &gathered
                }
            };
            if read.iter().fold(0, |most, &register| most.max(register)) <= HyperLogLog::MAX_REGISTER {
                add(group, read)?;
                continue;
            }
        }
        // reading it as a value says what is wrong
        let kind = super::holistic::Holistic::ApproxCountDistinct;
        let mut one = super::holistic_states::Folding::numbers(kind, Arc::default());
        let value = states.get_value(row);
        one.add_state(&Value::new(states.logical_type().state_layout(), value.data().clone())?)?;
        return Err(state_failure());
    }
    Ok(())
}

/// The sketches of `states` as exported states, into the fields of `column`: the precision, and the registers as a
/// list. False, with nothing written, if one is no sketch.
fn write_sketches(states: &[AggregateState], column: &mut Vector) -> bool {
    use super::hyperloglog::{M, PRECISION};
    let known = |state: &AggregateState| match state {
        AggregateState::Folding(folding) => folding.registers().is_some(),
        AggregateState::Rows(rows) => rows.is_empty(),
        _ => false,
    };
    let [precisions, lists] = column.struct_children_mut() else {
        return false;
    };
    if precisions.physical_type() != PhysicalType::UInt8
        || lists.physical_type() != PhysicalType::List
        || !states.iter().all(known)
    {
        return false;
    }
    precisions.data_mut::<u8>()[..states.len()].fill(PRECISION as u8);
    let start = lists.list_size();
    lists.set_list_size(start + states.len() * M);
    let registers = &mut lists.list_child_mut().data_mut::<u8>()[start..];
    for (state, registers) in states.iter().zip(registers.as_chunks_mut::<M>().0) {
        // (the empty sketch, that of no values, has zeros)
        *registers = match state {
            AggregateState::Folding(folding) => folding.registers().unwrap_or([0; M]),
            _ => [0; M],
        };
    }
    for (row, entry) in lists.data_mut::<ListEntry>()[..states.len()].iter_mut().enumerate() {
        *entry = ListEntry::new((start + row * M) as u64, M as u64);
    }
    true
}

/// The aggregate of the states `combine_aggr` combines, when it adds them up as numbers on the way in
/// ([`AggregateFunction::add_states`]) rather than keep them to the end: the states of C++'s layout of counts, sums,
/// averages and deviations. It depends only on the type of the states, so every state of an aggregate is of one form.
fn added_states(ty: &LogicalType) -> Result<Option<AggregateKind>> {
    use AggregateKind::*;
    if !ty.is_aggregate_state() || !ty.aggregate_state_orders().is_empty() {
        return Ok(None);
    }
    let kind = state_function(ty)?.kind;
    let added = match (kind, ty.physical_type()) {
        (CountStar | Count, PhysicalType::Int64)
        | (SumInteger | SumNoOverflow | SumDecimal, PhysicalType::Int128 | PhysicalType::Int64)
        | (SumDouble, PhysicalType::Double | PhysicalType::Struct)
        | (AvgInteger | AvgDecimal | AvgDouble, PhysicalType::Struct) => true,
        (Holistic(holistic), PhysicalType::Struct) => is_deviation(holistic) || folds_states(holistic),
        _ => false,
    };
    Ok(added.then_some(kind))
}

/// A state combined with itself `times` times, at least once: [`repeat_state`] of the states [`added_states`] names.
fn repeat_numbers(kind: AggregateKind, state: AggregateState, times: i64) -> Result<AggregateState> {
    use AggregateState as S;
    let overflow = || {
        let message = if is_avg(kind) {
            "Overflow in repeated aggregate state combine"
        } else {
            "Overflow in aggregate state combine"
        };
        Error::new(ErrorKind::OutOfRange, message)
    };
    Ok(match state {
        S::Count(n) => S::Count(n.checked_mul(times).ok_or_else(overflow)?),
        S::Integer { sum, count } => S::Integer {
            sum: sum.checked_mul(i128::from(times)).ok_or_else(overflow)?,
            count: count.checked_mul(times as u64).ok_or_else(overflow)?,
        },
        // by doubling, which rounds as `repeat_state` does
        state => {
            let (mut result, mut power, mut left) = (None, state, times);
            loop {
                if left & 1 == 1 {
                    result = Some(match result {
                        None => power.clone(),
                        Some(result) => combine_states(kind, result, power.clone()).map_err(|_| overflow())?,
                    });
                }
                left >>= 1;
                if left == 0 {
                    break result.ok_or_else(state_failure)?;
                }
                power = combine_states(kind, power.clone(), power).map_err(|_| overflow())?;
            }
        }
    })
}

/// `CombineAggrFinalize` of a group no state was combined into: the empty state, which is NULL
/// for the states of pintail's own form.
pub fn empty_state_value(ty: &LogicalType) -> Result<Value> {
    if !ty.is_aggregate_state() || !ty.aggregate_state_orders().is_empty() {
        return Ok(Value::null(ty.clone()));
    }
    let kind = state_function(ty)?.kind;
    write_state(kind, &kind.initial_state(), ty)
}

/// A state combined with itself `times` times, by doubling. States that keep their rows can't
/// hold more than this many.
pub(super) const MAX_REPEATED_ROWS: u128 = 100_000_000;

pub fn repeat_state(state: &Value, times: i128, ty: &LogicalType) -> Result<Value> {
    if times == 0 || state.is_null() {
        return Ok(Value::null(ty.clone()));
    }
    let kind = state_function(ty)?.kind;
    // (the state of an aggregate with ORDER BY is the list of its rows)
    if ty.aggregate_state_orders().is_empty()
        && let AggregateState::Rows(rows) = read_state(kind, state, ty)?
        && (rows.len() as u128).saturating_mul(times as u128) > MAX_REPEATED_ROWS
    {
        return Err(Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine"));
    }
    // a state that buffers its values (a quantile's) grows with every repetition
    if let ValueData::List(items) = state.data()
        && ty.is_aggregate_state()
        && (items.len() as u128).saturating_mul(times as u128) > MAX_REPEATED_ROWS
    {
        return Err(Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine"));
    }
    // `RepeatedCombine` of the averages that have one: an overflow is one of the repetition
    let averages = matches!(
        kind,
        AggregateKind::AvgInteger
            | AggregateKind::AvgDouble
            | AggregateKind::AvgDecimal
            | AggregateKind::Holistic(super::holistic::Holistic::AvgTimestamp | super::holistic::Holistic::AvgInterval)
    );
    let repeated = |error: Error| {
        if averages && error.message == "Overflow in aggregate state combine" {
            Error::new(ErrorKind::OutOfRange, "Overflow in repeated aggregate state combine")
        } else {
            error
        }
    };
    let mut result = Value::null(ty.clone());
    let mut power = state.clone();
    let mut left = times;
    while left > 0 {
        if left & 1 == 1 {
            result = combine_state_values(&result, &power, ty).map_err(repeated)?;
        }
        left >>= 1;
        if left > 0 {
            power = combine_state_values(&power, &power, ty).map_err(repeated)?;
        }
    }
    Ok(result)
}

/// A constant parameter of `to_aggregate_state`, as a value of the type of its argument in the signature (what the
/// argument is bound to: string_agg's separator is a VARCHAR, approx_quantile's fraction a FLOAT).
fn constant_of(value: Value, argument: Option<&LogicalType>) -> Result<Value> {
    match argument {
        Some(ty) if ty.id() != LogicalTypeId::Any && value.logical_type() != ty => {
            crate::execution::parquet::cast_value(&value, ty)
        }
        _ => Ok(value),
    }
}

/// `ExportAggregateFunction::Bind`: the aggregate gives its state.
pub fn export_state(
    function: &AggregateFunction,
    return_type: &LogicalType,
    arguments: &[LogicalType],
    constants: Vec<Option<Value>>,
) -> Result<(AggregateFunction, LogicalType)> {
    let not_exportable = || {
        Error::new(
            ErrorKind::Binder,
            format!("Cannot use EXPORT_STATE for non-combinable function {}", function.name),
        )
    };
    // the aggregates C++ gives no state type (`HasGetStateTypeCallback`)
    let layout = state_layout(function.kind, arguments, return_type);
    if layout.is_none() && function.kind != AggregateKind::User {
        return Err(Error::new(
            ErrorKind::NotImplemented,
            format!(
                "Aggregate function \"{}\" does not have a state type callback defined - cannot export state",
                function.name
            ),
        ));
    }
    let set = super::BuiltinFunctions::get()
        .aggregate(&function.name)
        .ok_or_else(not_exportable)?;
    let overload = set
        .functions
        .iter()
        .position(|f| f.kind == function.kind)
        .ok_or_else(not_exportable)?;
    let ty = match layout {
        // `EncodeStateParameters`: the types the arguments were bound to; `count` and `approx_count_distinct` take any
        // type as it is, so theirs stays ANY
        Some(layout) => {
            let quantiles = matches!(
                function.kind,
                AggregateKind::Holistic(
                    super::holistic::Holistic::QuantileCont | super::holistic::Holistic::QuantileDisc
                )
            );
            let recorded = arguments
                .iter()
                .zip(&function.arguments)
                .enumerate()
                .map(|(at, (bound, declared))| {
                    if quantiles && at == 1 {
                        return bound.quantile_argument();
                    }
                    let any = matches!(
                        function.kind,
                        AggregateKind::Count | AggregateKind::Holistic(super::holistic::Holistic::ApproxCountDistinct)
                    );
                    if declared.id() == LogicalTypeId::Any && any {
                        declared
                    } else {
                        bound
                    }
                    .clone()
                })
                .collect();
            LogicalType::aggregate_state_of(&layout, &function.name, overload as u32, recorded, return_type.clone())
                .with_state_constants(constants)
        }
        None => LogicalType::aggregate_state(&function.name, overload as u32, arguments.to_vec(), return_type.clone()),
    };
    let exported = AggregateFunction {
        name: function.name.clone(),
        arguments: function.arguments.clone(),
        return_type: ty.clone(),
        kind: function.kind,
        export: Some(ty.clone()),
        user: function.user.clone(),
        proven_no_overflow: false,
    };
    Ok((exported, ty))
}

// Ported from `BindToAggregateState` and `BindExportedAggregate` of
// cpp-baseline/src/function/scalar/system/aggregate_export.cpp @ rust-port-baseline

/// The checks of `BindExportedAggregate` of a signature with ANY in it, for an aggregate `name` that is made for the
/// type of its argument, or whose result or state holds a value of it.
fn complete_signature(name: &str, kind: AggregateKind, arguments: &[LogicalType]) -> Result<()> {
    use super::holistic::Holistic as H;
    use AggregateKind::*;
    let any = |at: usize| arguments.get(at).is_some_and(|ty| ty.id() == LogicalTypeId::Any);
    let message =
        match kind {
            Min | Max | First | Last | AnyValue | List if any(0) => "requires a concrete type for signature argument 1",
            Holistic(
                H::Mode
                | H::Entropy
                | H::Histogram
                | H::HistogramBins
                | H::HistogramExact
                | H::StringAgg
                | H::MinN
                | H::MaxN,
            ) if any(0) => "requires a concrete type for signature argument 1",
            Holistic(H::ApproxTopK) if any(0) => "signature does not resolve a complete result type",
            Holistic(
                H::ArgMin | H::ArgMax | H::ArgMinNull | H::ArgMaxNull | H::ArgMinNullsLast | H::ArgMaxNullsLast,
            ) if any(0) => "signature does not resolve a complete result type",
            Holistic(
                H::ArgMin | H::ArgMax | H::ArgMinNull | H::ArgMaxNull | H::ArgMinNullsLast | H::ArgMaxNullsLast,
            ) if any(1) => "signature does not resolve a complete state type",
            _ => return Ok(()),
        };
    Err(Error::new(ErrorKind::Binder, format!("Aggregate {name} {message}")))
}

/// The signature the states of the aggregate `name` have, bound with `arguments`: `min` and `max` of a type that compares
/// by a key have the key's type as a second argument, and those by a second argument have the key's type for that.
fn collated_signature(name: &str, mut arguments: Vec<LogicalType>) -> Result<Vec<LogicalType>> {
    use crate::planner::collation::{CollationType, compares_by_second, min_max_key, push_collation};
    use crate::planner::expression::BoundExpr;
    let null = |ty: &LogicalType| BoundExpr::constant(Value::null(ty.clone()));
    match arguments.as_mut_slice() {
        [value] if matches!(name, "min" | "max") => {
            if let Some(key) = min_max_key(&null(value), "")? {
                arguments.push(key.return_type);
            }
        }
        [_, key, ..] if compares_by_second(name) => {
            *key = push_collation(null(key), key, "", CollationType::AllCollations)?
                .0
                .return_type;
        }
        _ => {}
    }
    Ok(arguments)
}

/// `to_aggregate_state(data, name, signature[, constant_parameters[, order_by]])`: `data` as a
/// state of the aggregate `name` bound with the types of `signature`. `resolve_type` reads a
/// type from its name.
pub fn bind_to_aggregate_state(
    mut children: Vec<crate::planner::expression::BoundExpr>,
    resolve_type: &dyn Fn(&str) -> Result<LogicalType>,
) -> Result<crate::planner::expression::BoundExpr> {
    use crate::execution::expression_executor::evaluate_scalar;
    use crate::planner::expression::BoundExpr;
    let binder = |message: String| Error::new(ErrorKind::Binder, message);
    if !(3..=5).contains(&children.len()) {
        let types: Vec<String> = children.iter().map(|c| c.return_type.to_string()).collect();
        return Err(binder(format!(
            "No function matches the given name and argument types 'to_aggregate_state({})'. You might need to add \
             explicit type casts.",
            types.join(", ")
        )));
    }
    for child in &children[1..] {
        if !child.is_foldable() {
            return Err(binder(
                "to_aggregate_state: the aggregate name, signature and constant parameters must be constant".into(),
            ));
        }
    }
    let non_null = |child: &BoundExpr, what: &str| -> Result<Value> {
        let value = evaluate_scalar(child)?;
        if value.is_null() {
            return Err(binder(format!("to_aggregate_state: the {what} cannot be NULL")));
        }
        Ok(value)
    };
    // the name may come as any type that casts to VARCHAR, a VARIANT among them
    let name = non_null(
        &children[1].clone().cast_to(&LogicalType::VARCHAR, false),
        "aggregate name",
    )?
    .try_to_string()?;
    let signature = non_null(&children[2], "signature")?;
    let ValueData::List(entries) = signature.data() else {
        if signature.logical_type().id() == LogicalTypeId::Variant {
            return Err(binder(
                "to_aggregate_state: the signature must be a list of types".into(),
            ));
        }
        let types: Vec<String> = children.iter().map(|c| c.return_type.to_string()).collect();
        return Err(binder(format!(
            "No function matches the given name and argument types 'to_aggregate_state({})'. You might need to add \
             explicit type casts.",
            types.join(", ")
        )));
    };
    // `ParseSignatureType`
    let mut argument_types = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.is_null() {
            return Err(binder(
                "to_aggregate_state: the signature cannot contain NULL values".into(),
            ));
        }
        let ty = match entry.data() {
            // a type by its name, or a TYPE value (`make_type`)
            ValueData::Bytes(_)
                if matches!(entry.logical_type().id(), LogicalTypeId::Varchar | LogicalTypeId::Type) =>
            {
                let name = entry.try_to_string()?;
                if name.eq_ignore_ascii_case("ANY") {
                    LogicalType::new(LogicalTypeId::Any)
                } else {
                    resolve_type(&name)?
                }
            }
            _ => {
                return Err(binder(
                    "to_aggregate_state: the signature must be a list of types".into(),
                ));
            }
        };
        argument_types.push(ty);
    }
    // `ParseOrderBys`: the ORDER BY of an ordered aggregate's state, by the columns of its buffered rows
    let order_value = if children.len() > 4 {
        evaluate_scalar(&children[4])?
    } else {
        Value::sql_null()
    };
    let mut orders: Vec<pintaildb_common::types::StateOrder> = Vec::new();
    if children.len() > 4 {
        let state_type = &children[0].return_type;
        let column_count = match state_type.child_type() {
            Some(row) if state_type.id() == LogicalTypeId::List && row.id() == LogicalTypeId::Struct => {
                row.struct_children().len()
            }
            _ => {
                return Err(binder(
                    "to_aggregate_state: an ordered aggregate state value must be a LIST of STRUCTs (the buffer of \
                     values), e.g. [{'v0': ...}, ...]"
                        .into(),
                ));
            }
        };
        if argument_types.is_empty() {
            return Err(binder(format!(
                "to_aggregate_state: aggregate \"{name}\" has no arguments and cannot have an ordered aggregate state"
            )));
        }
        if argument_types.len() > column_count {
            return Err(binder(format!(
                "to_aggregate_state: argument count {} exceeds the number of state columns ({column_count})",
                argument_types.len()
            )));
        }
        if order_value.is_null() {
            return Err(binder(
                "to_aggregate_state: an ordered aggregate state must have at least one ORDER BY key".into(),
            ));
        }
        let ValueData::List(entries) = order_value.data() else {
            return Err(binder(
                "to_aggregate_state: the ORDER BY argument must be a list of {column, order} structs, e.g. \
                 [{'column': 1, 'order': 'DESC NULLS LAST'}]"
                    .into(),
            ));
        };
        for entry in entries {
            let ValueData::Struct(values) = entry.data() else {
                return Err(binder(
                    "to_aggregate_state: each ORDER BY entry must be a {column, order} struct".into(),
                ));
            };
            let fields = entry.logical_type().struct_children();
            let field = |name: &str| {
                fields
                    .iter()
                    .position(|(n, _)| n == name)
                    .map(|at| values[at].clone())
                    .unwrap_or_else(Value::sql_null)
            };
            let (column, order) = (field("column"), field("order"));
            if column.is_null() || order.is_null() {
                return Err(binder(
                    "to_aggregate_state: each ORDER BY entry must have a non-NULL 'column' and 'order'".into(),
                ));
            }
            if order.logical_type().id() != LogicalTypeId::Varchar {
                return Err(binder(
                    "to_aggregate_state: the 'order' of an ORDER BY entry must be a string, e.g. 'DESC NULLS LAST'"
                        .into(),
                ));
            }
            let column = crate::execution::parquet::cast_value(&column, &LogicalType::UINTEGER)?
                .as_i128()
                .unwrap_or(0) as u64;
            if column >= column_count as u64 {
                return Err(binder(format!(
                    "to_aggregate_state: ORDER BY column {column} is out of range (the state has {column_count} \
                     columns)"
                )));
            }
            let (descending, nulls_first) = pintaildb_common::types::parse_order_modifiers(&order.try_to_string()?)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Parser,
                        format!(
                            "Unrecognized order modifier \"{}\"",
                            order.try_to_string().unwrap_or_default()
                        ),
                    )
                })?;
            orders.push(pintaildb_common::types::StateOrder {
                column: column as u32,
                descending,
                nulls_first,
            });
        }
        if orders.is_empty() {
            return Err(binder(
                "to_aggregate_state: an ordered aggregate state must have at least one ORDER BY key".into(),
            ));
        }
    }
    // `ParseConstantParameters`: one entry per argument, NULL for one not bound to a constant
    let mut constants: Vec<Option<Value>> = Vec::new();
    if children.len() > 3 {
        let given = evaluate_scalar(&children[3])?;
        if !given.is_null() {
            let ValueData::List(items) = given.data() else {
                return Err(binder(
                    "to_aggregate_state: the constant parameters must be a list with one entry per argument (use \
                     NULL for arguments that are not bound to a constant), e.g. [NULL, '|']"
                        .into(),
                ));
            };
            if items.len() != argument_types.len() {
                return Err(binder(format!(
                    "to_aggregate_state: the constant parameters list has {} entries but the aggregate has {} \
                     arguments - it must have exactly one entry per argument (use NULL for arguments that are not \
                     bound to a constant)",
                    items.len(),
                    argument_types.len()
                )));
            }
            constants = items
                .iter()
                .map(|item| (!item.is_null()).then(|| item.clone()))
                .collect();
        }
    }
    // `BindExportedAggregate`: the aggregate bound with NULLs of the signature's types
    let set = super::BuiltinFunctions::get()
        .aggregate(&name.to_lowercase())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Catalog,
                format!("Aggregate Function with name {name} does not exist!"),
            )
        })?;
    let placeholders = argument_types
        .iter()
        .enumerate()
        .map(|(at, ty)| {
            if let Some(Some(constant)) = constants.get(at) {
                return BoundExpr::constant(constant.clone()).cast_to(ty, false);
            }
            let ty = if ty.id() == LogicalTypeId::Any {
                LogicalType::SQLNULL
            } else {
                ty.clone()
            };
            BoundExpr::constant(Value::null(ty))
        })
        .collect();
    let bound = super::binder::bind_aggregate_function(set, placeholders, None, false).map_err(|error| {
        binder(format!(
            "Could not re-bind exported aggregate {name}: {}",
            error.message
        ))
    })?;
    complete_signature(&name, bound.function.kind, &argument_types)?;
    for (index, (requested, declared)) in argument_types.iter().zip(&bound.function.arguments).enumerate() {
        if requested.id() == LogicalTypeId::Any && declared.id() != LogicalTypeId::Any {
            return Err(binder(format!(
                "Could not re-bind exported aggregate {name}: signature argument {} cannot be ANY",
                index + 1
            )));
        }
    }
    // the arguments of an aggregate that keeps its rows are packed into one STRUCT
    let packed = matches!(bound.function.kind, AggregateKind::Holistic(_)) && argument_types.len() > 1;
    let bound_arguments: Vec<LogicalType> = match bound.children.as_slice() {
        [child] if packed && child.return_type.id() == LogicalTypeId::Struct => child
            .return_type
            .struct_children()
            .iter()
            .map(|(_, t)| t.clone())
            .collect(),
        children => children.iter().map(|c| c.return_type.clone()).collect(),
    };
    let bound_arguments = collated_signature(&bound.function.name, bound_arguments)?;
    let matches = bound_arguments.len() == argument_types.len()
        && bound_arguments
            .iter()
            .zip(&argument_types)
            .all(|(bound, requested)| requested.id() == LogicalTypeId::Any || bound == requested);
    if !matches {
        let list = |types: &[LogicalType]| types.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(", ");
        return Err(binder(format!(
            "Type mismatch for exported aggregate {name}: bound=[{}] requested=[{}]",
            list(&bound_arguments),
            list(&argument_types)
        )));
    }
    if !orders.is_empty() {
        // `CreateSortedAggregateStateType`: the buffered rows as given, the arguments read as the signature's types
        let constants = constants
            .into_iter()
            .enumerate()
            .map(|(at, c)| c.map(|v| constant_of(v, argument_types.get(at))).transpose())
            .collect::<Result<Vec<_>>>()?;
        let constants = if constants.iter().any(Option::is_some) {
            constants
        } else {
            Vec::new()
        };
        let layout = children[0].return_type.clone();
        let state_type = LogicalType::aggregate_state_of(
            &layout,
            &bound.function.name,
            pintaildb_common::types::UNRESOLVED_OVERLOAD,
            argument_types.clone(),
            bound.return_type.clone(),
        )
        .with_state_constants(constants)
        .with_state_orders(orders);
        let data = children.swap_remove(0);
        return Ok(super::nested::bound_function(
            "to_aggregate_state",
            vec![data],
            state_type,
            to_aggregate_state,
        ));
    }
    if state_layout(bound.function.kind, &bound_arguments, &bound.return_type).is_none() {
        return Err(crate::unported(format!(
            "to_aggregate_state of {}",
            bound.function.name
        )));
    }
    let constants = if constants.iter().any(Option::is_some) {
        constants
            .into_iter()
            .enumerate()
            .map(|(at, c)| c.map(|v| constant_of(v, argument_types.get(at))).transpose())
            .collect::<Result<_>>()?
    } else {
        Vec::new()
    };
    let (_, mut state_type) = export_state(&bound.function, &bound.return_type, &bound_arguments, constants)?;
    let data = children.swap_remove(0);
    // a sum of DOUBLEs given as C++ keeps it, a number, is a state of that
    if bound.function.kind == AggregateKind::SumDouble && !data.return_type.is_nested() {
        state_type = LogicalType::aggregate_state_of(
            &LogicalType::DOUBLE,
            &bound.function.name,
            pintaildb_common::types::UNRESOLVED_OVERLOAD,
            bound_arguments,
            bound.return_type.clone(),
        );
    }
    let data = data.cast_to(&state_type.state_layout(), false);
    Ok(super::nested::bound_function(
        "to_aggregate_state",
        vec![data],
        state_type,
        to_aggregate_state,
    ))
}

/// `ToAggregateStateFunction`: the values, as states.
fn to_aggregate_state(args: &pintaildb_common::vector::DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let (function, _) = resolve_state(&ty)?;
    let (.., arguments, _) = ty.aggregate_state_info().ok_or_else(state_failure)?;
    let arguments = arguments.to_vec();
    super::nested::row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        // `validate_state`: what the fields of the layout cannot say
        if let AggregateKind::Holistic(holistic) = function.kind
            && ty.aggregate_state_orders().is_empty()
        {
            super::holistic_states::validate(
                holistic,
                &arguments,
                &Value::new(ty.state_layout(), row[0].data().clone())?,
            )?;
        }
        Value::new(ty.clone(), row[0].data().clone())
    })
}

/// Groups up to this many have their sums of a chunk in arrays of their own, which go into their states at once.
const LOCAL_SUM_GROUPS: usize = 1024;

/// Groups up to this many in a chunk are added together each in banks of its own, row by row (as C++'s scatter into
/// the states of the rows' groups, there in registers' reach), without putting the rows in the order of their groups.
const DIRECT_GROUPS: usize = 16;

/// The most entries of a dictionary [`ClusteredRows::of_codes`] adds up by.
pub const CODE_ENTRIES: usize = DIRECT_GROUPS;

/// How many of `codes` are each of `0..CODE_ENTRIES`, the codes all below it: each code adds one to an 8-bit counter
/// of one of two words, which are emptied into the counts every 255 codes, so that no count in memory is changed for
/// each code.
pub fn count_codes(codes: &[u32]) -> [u32; CODE_ENTRIES] {
    debug_assert!(codes.iter().all(|&code| (code as usize) < CODE_ENTRIES));
    let mut counts = [0u32; CODE_ENTRIES];
    for block in codes.chunks(255) {
        let (mut low, mut high) = (0u64, 0u64);
        for &code in block {
            let one = 1u64 << ((code & 7) * 8);
            // all ones for the codes below 8
            let below = u64::from(code & 8 == 0).wrapping_neg();
            low += one & below;
            high += one & !below;
        }
        for byte in 0..8 {
            counts[byte] += ((low >> (byte * 8)) & 0xff) as u32;
            counts[8 + byte] += ((high >> (byte * 8)) & 0xff) as u32;
        }
    }
    counts
}

/// The banks of each group of [`direct_sums`], rows in turn: a row's addition waits for none of the rows just before.
const DIRECT_BANKS: usize = 8;

/// `ClusteredAggr`: the rows of a chunk by their group, made once and read by every aggregate, so that an aggregate
/// adds the values of a group together, not each into the state of its row's group. Of up to [`DIRECT_GROUPS`]
/// groups, the group of each row; of more, the rows of group `g` are `order[bounds[g]..bounds[g + 1]]`, in their
/// order in the chunk.
pub struct ClusteredRows {
    /// how many rows each group has
    counts: Vec<u32>,
    layout: ClusteredLayout,
}

enum ClusteredLayout {
    /// the group of each row, shared with what found them
    Direct(Arc<Vec<u8>>),
    /// the dictionary index of each row (`codes`, rows `0..rows`) and the group of each of the dictionary's entries
    /// (fewer than [`DIRECT_GROUPS`]): the values are added up by entry, and the entries' totals into their groups
    Codes {
        codes: SelectionVector,
        rows: usize,
        groups_of: Vec<u32>,
    },
    Sorted {
        order: Vec<u32>,
        bounds: Vec<u32>,
    },
}

impl ClusteredRows {
    /// For rows `0..ids.len()` of groups `ids`, where there are few groups for the rows: none where there are more
    /// than a quarter as many as rows, or more than [`LOCAL_SUM_GROUPS`].
    pub fn new<G: Copy + Into<usize>>(ids: &[G], groups: usize) -> Option<Self> {
        if groups == 0 || groups > LOCAL_SUM_GROUPS || groups * 4 > ids.len() {
            return None;
        }
        if groups <= DIRECT_GROUPS {
            // the group of each row as a byte, counted in banks on the stack
            let mut banks = [[0u32; DIRECT_GROUPS]; 4];
            let mut direct = Vec::with_capacity(ids.len());
            let mut four = ids.chunks_exact(4);
            for ids in four.by_ref() {
                for bank in 0..4 {
                    let group = ids[bank].into() % DIRECT_GROUPS;
                    banks[bank][group] += 1;
                    direct.push(group as u8);
                }
            }
            for &group in four.remainder() {
                let group = group.into() % DIRECT_GROUPS;
                banks[0][group] += 1;
                direct.push(group as u8);
            }
            let counts = (0..groups)
                .map(|group| banks[0][group] + banks[1][group] + banks[2][group] + banks[3][group])
                .collect();
            return Some(Self {
                counts,
                layout: ClusteredLayout::Direct(Arc::new(direct)),
            });
        }
        // counted in turn in one of four banks: rows of a group often come in runs, and an increment would otherwise
        // wait for the one of the row before
        let mut banks = [
            vec![0u32; groups],
            vec![0u32; groups],
            vec![0u32; groups],
            vec![0u32; groups],
        ];
        let mut four = ids.chunks_exact(4);
        for ids in four.by_ref() {
            for bank in 0..4 {
                banks[bank][ids[bank].into()] += 1;
            }
        }
        for &group in four.remainder() {
            banks[0][group.into()] += 1;
        }
        let counts: Vec<u32> = (0..groups)
            .map(|group| banks[0][group] + banks[1][group] + banks[2][group] + banks[3][group])
            .collect();
        let mut bounds = Vec::with_capacity(groups + 1);
        let mut next = vec![0u32; groups];
        let mut start = 0u32;
        bounds.push(0);
        for group in 0..groups {
            next[group] = start;
            start += counts[group];
            bounds.push(start);
        }
        let mut order = vec![0u32; ids.len()];
        for (row, &group) in ids.iter().enumerate() {
            let group = group.into();
            order[next[group] as usize] = row as u32;
            next[group] += 1;
        }
        Some(Self {
            counts,
            layout: ClusteredLayout::Sorted { order, bounds },
        })
    }

    /// [`Self::new`] of groups given as bytes, as a chunk of fewer than 256 groups has them: of up to
    /// [`DIRECT_GROUPS`], the bytes are the groups of the rows as they are, shared and counted, where [`Self::new`]
    /// went through them a row at a time to make the same bytes.
    pub fn of_bytes(ids: &Arc<Vec<u8>>, groups: usize) -> Option<Self> {
        if groups == 0 || groups > DIRECT_GROUPS || groups * 4 > ids.len() {
            return Self::new(ids, groups);
        }
        let mut banks = [[0u32; DIRECT_GROUPS]; 4];
        let mut four = ids.chunks_exact(4);
        for ids in four.by_ref() {
            for bank in 0..4 {
                banks[bank][usize::from(ids[bank]) % DIRECT_GROUPS] += 1;
            }
        }
        for &group in four.remainder() {
            banks[0][usize::from(group) % DIRECT_GROUPS] += 1;
        }
        let counts = (0..groups)
            .map(|group| banks[0][group] + banks[1][group] + banks[2][group] + banks[3][group])
            .collect();
        // (every id is below `groups`, so none is changed by the `% DIRECT_GROUPS` of `new`)
        debug_assert!(ids.iter().all(|&id| usize::from(id) < groups));
        Some(Self {
            counts,
            layout: ClusteredLayout::Direct(Arc::clone(ids)),
        })
    }

    /// [`Self::of_bytes`] of rows whose groups are those of their dictionary entries: `codes` (of rows
    /// `0..rows`) the entry of each row, of fewer than [`DIRECT_GROUPS`] entries, and `groups_of` the group of each
    /// entry, of `groups`. The rows are counted by entry, and nothing is made with the group of each row.
    /// `entry_rows` is how many rows each entry has ([`count_codes`]).
    pub fn of_codes(
        codes: &SelectionVector,
        rows: usize,
        groups_of: &[u32],
        entry_rows: &[u32; CODE_ENTRIES],
        groups: usize,
    ) -> Option<Self> {
        codes.indices()?.get(..rows)?;
        if groups_of.is_empty()
            || groups_of.len() > CODE_ENTRIES
            || groups == 0
            || groups > LOCAL_SUM_GROUPS
            || groups * 4 > rows
            || groups_of.iter().any(|&group| group as usize >= groups)
        {
            return None;
        }
        let mut counts = vec![0u32; groups];
        for (&group, &entry) in groups_of.iter().zip(entry_rows) {
            counts[group as usize] += entry;
        }
        Some(Self {
            counts,
            layout: ClusteredLayout::Codes {
                codes: codes.clone(),
                rows,
                groups_of: groups_of.to_vec(),
            },
        })
    }

    fn groups(&self) -> usize {
        self.counts.len()
    }

    fn rows_total(&self) -> usize {
        match &self.layout {
            ClusteredLayout::Direct(ids) => ids.len(),
            ClusteredLayout::Codes { rows, .. } => *rows,
            ClusteredLayout::Sorted { order, .. } => order.len(),
        }
    }

    /// The sum of the values of each group's rows, positions in `data` through `sel`.
    fn sums<T: NativeType + Into<i64>>(&self, data: &[T], sel: &SelectionVector) -> Vec<i128> {
        match &self.layout {
            ClusteredLayout::Sorted { order, bounds } => (0..self.groups())
                .map(|group| clustered_sum(data, sel, &order[bounds[group] as usize..bounds[group + 1] as usize]))
                .collect(),
            ClusteredLayout::Direct(ids) => direct_sums(data, sel, ids, self.groups()),
            ClusteredLayout::Codes { codes, rows, groups_of } => {
                let indices = &codes.indices().expect("checked as made")[..*rows];
                let mut sums = vec![0i128; self.groups()];
                for (&group, sum) in groups_of.iter().zip(direct_sums(data, sel, indices, groups_of.len())) {
                    sums[group as usize] += sum;
                }
                sums
            }
        }
    }
}

/// The sums of the values of rows `0..ids.len()` by their group `ids` (fewer than [`DIRECT_GROUPS`]), positions in
/// `data` through `sel`: each row into one of [`DIRECT_BANKS`] banks of its group in turn, so that an addition doesn't wait for
/// the one of the row before, in 64 bits where every value is small enough that they can't overflow it, and in 128
/// otherwise.
pub fn direct_sums<T: NativeType + Into<i64>, I: Copy + Into<u32>>(
    data: &[T],
    sel: &SelectionVector,
    ids: &[I],
    groups: usize,
) -> Vec<i128> {
    let wide = || {
        let mut sums = vec![0i128; groups];
        for (row, &group) in ids.iter().enumerate() {
            sums[group.into() as usize] += i128::from(Into::<i64>::into(data[sel.get(row)]));
        }
        sums
    };
    if ids.len() > STANDARD_VECTOR_SIZE {
        return wide();
    }
    let mut banks = [[0i64; DIRECT_BANKS]; DIRECT_GROUPS];
    let mut bits = 0u64;
    let mut add = |group: I, bank: usize, value: i64| {
        bits |= (value ^ (value >> 63)) as u64;
        let slot = &mut banks[group.into() as usize % DIRECT_GROUPS][bank];
        *slot = slot.wrapping_add(value);
    };
    let mut runs = ids.chunks_exact(DIRECT_BANKS);
    match (sel, sel.indices()) {
        (SelectionVector::Identity, _) => {
            for (n, groups) in runs.by_ref().enumerate() {
                for bank in 0..DIRECT_BANKS {
                    add(groups[bank], bank, data[n * DIRECT_BANKS + bank].into());
                }
            }
            let base = ids.len() - runs.remainder().len();
            for (i, &group) in runs.remainder().iter().enumerate() {
                add(group, 0, data[base + i].into());
            }
        }
        (_, Some(indices)) => {
            for (n, groups) in runs.by_ref().enumerate() {
                for bank in 0..DIRECT_BANKS {
                    add(
                        groups[bank],
                        bank,
                        data[indices[n * DIRECT_BANKS + bank] as usize].into(),
                    );
                }
            }
            let base = ids.len() - runs.remainder().len();
            for (i, &group) in runs.remainder().iter().enumerate() {
                add(group, 0, data[indices[base + i] as usize].into());
            }
        }
        (sel, None) => {
            for (row, &group) in ids.iter().enumerate() {
                add(group, 0, data[sel.get(row)].into());
            }
        }
    }
    if bits & SUM_OVERFLOW_MASK == 0 {
        // sums of at most `STANDARD_VECTOR_SIZE` values each that fit: their total fits in 128 bits
        banks[..groups]
            .iter()
            .map(|banks| banks.iter().map(|&sum| i128::from(sum)).sum())
            .collect()
    } else {
        wide()
    }
}

/// `I64VectorSumSafe`: values whose bits past the lowest `63 - log2(STANDARD_VECTOR_SIZE)` are all the sign's add up,
/// at most `STANDARD_VECTOR_SIZE` of them, without leaving an `int64_t`.
const SUM_OVERFLOW_MASK: u64 = !((1u64 << (63 - STANDARD_VECTOR_SIZE.trailing_zeros())) - 1);

/// The sum of the values of `rows`, positions in `data` through `sel`, in 64 bits where every value is small enough
/// that they can't overflow it, and in 128 otherwise.
fn clustered_sum<T: NativeType + Into<i64>>(data: &[T], sel: &SelectionVector, rows: &[u32]) -> i128 {
    let mut sums = [0i64; 4];
    let mut bits = 0u64;
    let mut add = |bank: usize, value: i64| {
        bits |= (value ^ (value >> 63)) as u64;
        sums[bank] = sums[bank].wrapping_add(value);
    };
    let mut four = rows.chunks_exact(4);
    match (sel, sel.indices()) {
        (SelectionVector::Identity, _) => {
            for rows in four.by_ref() {
                for bank in 0..4 {
                    add(bank, data[rows[bank] as usize].into());
                }
            }
            for &row in four.remainder() {
                add(0, data[row as usize].into());
            }
        }
        (_, Some(indices)) => {
            for rows in four.by_ref() {
                for bank in 0..4 {
                    add(bank, data[indices[rows[bank] as usize] as usize].into());
                }
            }
            for &row in four.remainder() {
                add(0, data[indices[row as usize] as usize].into());
            }
        }
        (sel, None) => {
            for &row in rows {
                add(0, data[sel.get(row as usize)].into());
            }
        }
    }
    if bits & SUM_OVERFLOW_MASK == 0 {
        // four sums of at most `STANDARD_VECTOR_SIZE` values each that fit: their total fits in 128 bits
        sums.iter().map(|&sum| i128::from(sum)).sum()
    } else {
        rows.iter()
            .map(|&row| i128::from(Into::<i64>::into(data[sel.get(row as usize)])))
            .sum()
    }
}

/// The sum of the values of rows `0..count`, positions in `data` through `sel`: as [`clustered_sum`], in 64 bits
/// where every value is small enough that they can't overflow it, and in 128 otherwise.
fn selected_sum<T: NativeType + Into<i64>>(data: &[T], sel: &SelectionVector, count: usize) -> i128 {
    let wide = || {
        (0..count)
            .map(|row| i128::from(Into::<i64>::into(data[sel.get(row)])))
            .sum()
    };
    if count > STANDARD_VECTOR_SIZE {
        return wide();
    }
    let mut sums = [0i64; 4];
    let mut bits = 0u64;
    let mut add = |bank: usize, value: i64| {
        bits |= (value ^ (value >> 63)) as u64;
        sums[bank] = sums[bank].wrapping_add(value);
    };
    match (sel, sel.indices()) {
        (SelectionVector::Identity, _) => {
            let mut four = data[..count].chunks_exact(4);
            for values in four.by_ref() {
                for (bank, &value) in values.iter().enumerate() {
                    add(bank, value.into());
                }
            }
            for &value in four.remainder() {
                add(0, value.into());
            }
        }
        (_, Some(indices)) => {
            let mut four = indices[..count].chunks_exact(4);
            for indices in four.by_ref() {
                for bank in 0..4 {
                    add(bank, data[indices[bank] as usize].into());
                }
            }
            for &index in four.remainder() {
                add(0, data[index as usize].into());
            }
        }
        (sel, None) => {
            for row in 0..count {
                add(0, data[sel.get(row)].into());
            }
        }
    }
    if bits & SUM_OVERFLOW_MASK == 0 {
        sums.iter().map(|&sum| i128::from(sum)).sum()
    } else {
        wide()
    }
}

/// [`selected_sum`] of the rows of `0..count` that are not NULL, and how many they are. A NULL adds nothing whatever is
/// stored in its place, so that no branch depends on which rows are NULL.
fn selected_sum_of_valid<T: NativeType + Into<i64>>(
    data: &[T],
    sel: &SelectionVector,
    validity: &ValidityMask,
    count: usize,
) -> (i128, u64) {
    let wide = || {
        let mut rows = 0;
        let sum = (0..count)
            .map(|row| sel.get(row))
            .filter(|&index| validity.is_valid(index))
            .inspect(|_| rows += 1)
            .map(|index| i128::from(Into::<i64>::into(data[index])))
            .sum();
        (sum, rows)
    };
    let (Some(entries), true) = (validity.entries(), count <= STANDARD_VECTOR_SIZE) else {
        return wide();
    };
    let mut sums = [0i64; 8];
    let mut bits = 0u64;
    let mut rows = 0;
    let mut add = |bank: usize, value: i64| {
        bits |= (value ^ (value >> 63)) as u64;
        sums[bank] = sums[bank].wrapping_add(value);
    };
    match (sel, sel.indices()) {
        (SelectionVector::Identity, _) => {
            for (values, &word) in data[..count].chunks(64).zip(entries) {
                let word = word & (u64::MAX >> (64 - values.len()));
                rows += u64::from(word.count_ones());
                if word == 0 {
                    continue;
                }
                let mut eight = values.chunks_exact(8);
                if word == u64::MAX {
                    for values in eight {
                        for (bank, &value) in values.iter().enumerate() {
                            add(bank, value.into());
                        }
                    }
                    continue;
                }
                for (byte, values) in eight.by_ref().enumerate() {
                    let valid = (word >> (byte * 8)) as u8;
                    for (bank, &value) in values.iter().enumerate() {
                        let value = value.into();
                        add(bank, if valid & (1 << bank) != 0 { value } else { 0 });
                    }
                }
                let done = values.len() / 8 * 8;
                for (at, &value) in eight.remainder().iter().enumerate() {
                    add(at, if word >> (done + at) & 1 != 0 { value.into() } else { 0 });
                }
            }
        }
        (_, Some(indices)) => {
            for eight in indices[..count].chunks(8) {
                for (bank, &index) in eight.iter().enumerate() {
                    let valid = entries[index as usize / 64] >> (index % 64) & 1;
                    rows += valid;
                    // all bits set for a value, none for a NULL
                    add(bank, data[index as usize].into() & (valid as i64).wrapping_neg());
                }
            }
        }
        (_, None) => return wide(),
    }
    if bits & SUM_OVERFLOW_MASK == 0 {
        (sums.iter().map(|&sum| i128::from(sum)).sum(), rows)
    } else {
        wide()
    }
}

/// `values` with `other` in place of the NULLs `validity` has among them, as far as there are values.
fn nulls_replaced<T: Copy>(values: &[T], validity: &[u64], other: T) -> Vec<T> {
    let mut replaced = vec![other; values.len()];
    for ((out, values), &word) in replaced.chunks_mut(64).zip(values.chunks(64)).zip(validity) {
        if word == u64::MAX {
            out.copy_from_slice(values);
        } else if word != 0 {
            for (byte, (out, values)) in out.chunks_mut(8).zip(values.chunks(8)).enumerate() {
                let valid = (word >> (byte * 8)) as u8;
                for (at, (out, &value)) in out.iter_mut().zip(values).enumerate() {
                    *out = if valid & (1 << at) != 0 { value } else { other };
                }
            }
        }
    }
    replaced
}

/// Rows of a chunk with their groups: as (row, group) pairs, or ([`EachRow`]) the group of each row in turn.
pub trait GroupedRows {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn pairs(&self) -> impl Iterator<Item = (usize, usize)> + '_;
}

impl GroupedRows for [(usize, usize)] {
    fn len(&self) -> usize {
        <[(usize, usize)]>::len(self)
    }
    fn pairs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        Pairs(self.iter())
    }
}

/// The pairs of a slice. An iterator of its own, as [`Groups`] is: the compiler left the `next` of `copied()` a function that
/// was called for every row, and a GROUP BY took 8% longer where that function lay across two cache lines.
struct Pairs<'a>(std::slice::Iter<'a, (usize, usize)>);

impl Iterator for Pairs<'_> {
    type Item = (usize, usize);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        let pair = self.0.next()?;
        Some(*pair)
    }
}

/// The rows from 0 on with the group of each.
struct Groups<'a> {
    row: usize,
    groups: &'a [usize],
}

impl Iterator for Groups<'_> {
    type Item = (usize, usize);

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.row >= self.groups.len() {
            return None;
        }
        let pair = (self.row, self.groups[self.row]);
        self.row += 1;
        Some(pair)
    }
}

/// Every row of a chunk, in order, of the group its item says.
pub struct EachRow<'a>(pub &'a [usize]);

impl GroupedRows for EachRow<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn pairs(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        Groups { row: 0, groups: self.0 }
    }
}

/// The sum of an integer `sum` or `avg` as a state keeps it: in 128 bits, or in 64 ([`StateList::NarrowSums`]).
trait SumValue: Copy + fmt::Display {
    /// `self + value`; `None` past what the sum keeps.
    fn checked_add_wide(self, value: i128) -> Option<Self>;
    /// `self + value` of a sum that statistics proved stays in an `int64_t`.
    fn add_proven(&mut self, value: i64);
    fn wide(self) -> i128;
}

impl SumValue for i128 {
    #[inline]
    fn checked_add_wide(self, value: i128) -> Option<Self> {
        self.checked_add(value)
    }
    #[inline]
    fn add_proven(&mut self, value: i64) {
        *self += i128::from(value);
    }
    #[inline]
    fn wide(self) -> i128 {
        self
    }
}

impl SumValue for i64 {
    #[inline]
    fn checked_add_wide(self, value: i128) -> Option<Self> {
        i64::try_from(value).ok().and_then(|value| self.checked_add(value))
    }
    #[inline]
    fn add_proven(&mut self, value: i64) {
        *self = self.wrapping_add(value);
    }
    #[inline]
    fn wide(self) -> i128 {
        i128::from(self)
    }
}

/// Where the integer sums of groups are: in [`AggregateState::Integer`]s, or as they are.
trait IntegerSlots {
    type Sum: SumValue;
    fn groups(&self) -> usize;
    /// The sum and count of `group`; `None` for a state that is not of a sum.
    fn slot(&mut self, group: usize) -> Option<(&mut Self::Sum, &mut u64)>;
}

impl IntegerSlots for [AggregateState] {
    type Sum = i128;
    fn groups(&self) -> usize {
        self.len()
    }
    #[inline]
    fn slot(&mut self, group: usize) -> Option<(&mut i128, &mut u64)> {
        match &mut self[group] {
            AggregateState::Integer { sum, count } => Some((sum, count)),
            _ => None,
        }
    }
}

impl<S: SumValue> IntegerSlots for [IntegerSum<S>] {
    type Sum = S;
    fn groups(&self) -> usize {
        self.len()
    }
    #[inline]
    fn slot(&mut self, group: usize) -> Option<(&mut S, &mut u64)> {
        let state = &mut self[group];
        Some((&mut state.sum, &mut state.count))
    }
}

/// Where the double sums of groups are: in [`AggregateState::Double`]s, or as they are.
trait DoubleSlots {
    /// The sum and count of `group`; `None` for a state that is not of a sum.
    fn slot(&mut self, group: usize) -> Option<(&mut ExactSum, &mut u64)>;
}

impl DoubleSlots for [AggregateState] {
    #[inline]
    fn slot(&mut self, group: usize) -> Option<(&mut ExactSum, &mut u64)> {
        match &mut self[group] {
            AggregateState::Double { sum, count } => Some((sum, count)),
            _ => None,
        }
    }
}

impl DoubleSlots for [DoubleSum] {
    #[inline]
    fn slot(&mut self, group: usize) -> Option<(&mut ExactSum, &mut u64)> {
        let state = &mut self[group];
        Some((&mut state.sum, &mut state.count))
    }
}

/// `SumOperation` of doubles: the values of `rows` into the sums of their groups.
fn add_doubles<R: GroupedRows + ?Sized, S: DoubleSlots + ?Sized>(
    input: &Vector,
    count: usize,
    rows: &R,
    states: &mut S,
) {
    let u = input.to_unified(count);
    let data = u.data::<f64>();
    // the rows as they lie, none NULL: no lookup of each row's place or validity
    if matches!(u.sel, SelectionVector::Identity) && u.validity.count_valid(count) == count {
        for (row, group) in rows.pairs() {
            if let Some((sum, seen)) = states.slot(group) {
                sum.add(data[row]);
                *seen += 1;
            }
        }
        return;
    }
    for (row, group) in rows.pairs() {
        let index = u.sel.get(row);
        if u.validity.is_valid(index)
            && let Some((sum, seen)) = states.slot(group)
        {
            sum.add(data[index]);
            *seen += 1;
        }
    }
}

fn add_integers<T: NativeType + Into<i128>, R: GroupedRows + ?Sized, S: IntegerSlots + ?Sized>(
    input: &Vector,
    count: usize,
    rows: &R,
    states: &mut S,
) -> Result<()> {
    let u = input.to_unified(count);
    let data = u.data::<T>();
    // few groups: a sum and a count per group in a loop of its own, then into the states; where an addition
    // overflows, the rows go into the states one by one after all, for the error of the one that does
    if states.groups() <= LOCAL_SUM_GROUPS && rows.len() >= states.groups() * 4 {
        let mut sums = vec![0i128; states.groups()];
        let mut seen = vec![0u64; states.groups()];
        let mut overflow = false;
        // a sum of values of 64 bits or fewer can't overflow 128 bits; one of 128-bit values can
        let narrow = std::mem::size_of::<T>() <= std::mem::size_of::<i64>();
        if narrow {
            // rows in turn go to one of `BANKS` sums and counts of their group, so that an addition doesn't wait for
            // the one of the row before, which is often of the same group
            const BANKS: usize = 4;
            let groups = states.groups();
            let mut bank_sums = vec![0i128; BANKS * groups];
            let mut bank_seen = vec![0u64; BANKS * groups];
            let validity = &u.validity;
            match (&u.sel, validity.all_valid()) {
                (SelectionVector::Identity, true) => {
                    for (row, group) in rows.pairs() {
                        let slot = (row & (BANKS - 1)) * groups + group;
                        bank_sums[slot] += data[row].into();
                        bank_seen[slot] += 1;
                    }
                }
                (sel, true) => match sel.indices() {
                    Some(indices) => {
                        for (row, group) in rows.pairs() {
                            let slot = (row & (BANKS - 1)) * groups + group;
                            bank_sums[slot] += data[indices[row] as usize].into();
                            bank_seen[slot] += 1;
                        }
                    }
                    None => {
                        for (row, group) in rows.pairs() {
                            let slot = (row & (BANKS - 1)) * groups + group;
                            bank_sums[slot] += data[sel.get(row)].into();
                            bank_seen[slot] += 1;
                        }
                    }
                },
                (sel, false) => {
                    for (row, group) in rows.pairs() {
                        let index = sel.get(row);
                        if validity.is_valid(index) {
                            let slot = (row & (BANKS - 1)) * groups + group;
                            bank_sums[slot] += data[index].into();
                            bank_seen[slot] += 1;
                        }
                    }
                }
            }
            for group in 0..groups {
                for bank in 0..BANKS {
                    sums[group] += bank_sums[bank * groups + group];
                    seen[group] += bank_seen[bank * groups + group];
                }
            }
        } else {
            for (row, group) in rows.pairs() {
                let index = u.sel.get(row);
                if !u.validity.is_valid(index) {
                    continue;
                }
                let value: i128 = data[index].into();
                match sums[group].checked_add(value) {
                    Some(sum) => sums[group] = sum,
                    None => {
                        overflow = true;
                        break;
                    }
                }
                seen[group] += 1;
            }
        }
        let mut totals = Vec::with_capacity(states.groups());
        if !overflow {
            for (group, &added) in sums.iter().enumerate() {
                let Some((sum, _)) = states.slot(group) else {
                    unreachable!("an integer state");
                };
                match sum.checked_add_wide(added) {
                    Some(total) => totals.push(total),
                    None => {
                        overflow = true;
                        break;
                    }
                }
            }
        }
        if !overflow {
            for (group, (total, added)) in totals.into_iter().zip(seen).enumerate() {
                let Some((sum, rows_seen)) = states.slot(group) else {
                    unreachable!("an integer state");
                };
                *sum = total;
                *rows_seen += added;
            }
            return Ok(());
        }
    }
    let (indices, all_valid) = (u.sel.indices(), u.validity.all_valid());
    for (row, group) in rows.pairs() {
        let index = indices.map_or_else(|| u.sel.get(row), |indices| indices[row] as usize);
        if !all_valid && !u.validity.is_valid(index) {
            continue;
        }
        let Some((sum, seen)) = states.slot(group) else {
            unreachable!("an integer state");
        };
        let value: i128 = data[index].into();
        *sum = sum.checked_add_wide(value).ok_or_else(|| {
            Error::new(
                ErrorKind::OutOfRange,
                format!("Overflow in HUGEINT addition: {sum} + {value}"),
            )
        })?;
        *seen += 1;
    }
    Ok(())
}

/// `IntegerSumOperation` of a `sum_no_overflow` that statistics proved fits in an `int64_t`: no sum of
/// some of its values can leave it either, so the sums are of 64 bits and nothing is checked.
fn add_proven<T: NativeType + Into<i64>, R: GroupedRows + ?Sized, S: IntegerSlots + ?Sized>(
    input: &Vector,
    count: usize,
    rows: &R,
    states: &mut S,
) {
    let u = input.to_unified(count);
    let data = u.data::<T>();
    let validity = &u.validity;
    let groups = states.groups();
    // rows in turn go to one of `BANKS` sums of their group, so that an addition doesn't wait for the one of the row
    // before, which is often of the same group. The banks are cleared and added to the states for each chunk: of
    // more groups than a quarter of the rows, that costs more than the rows do (1000 groups: 64 KiB a chunk)
    const BANKS: usize = 4;
    if groups <= LOCAL_SUM_GROUPS && rows.len() >= groups * BANKS {
        let mut sums = vec![0i64; BANKS * groups];
        let mut seen = vec![0u64; BANKS * groups];
        let mut add = |row: usize, group: usize, value: T| {
            let slot = (row & (BANKS - 1)) * groups + group;
            sums[slot] += value.into();
            seen[slot] += 1;
        };
        match (&u.sel, validity.all_valid()) {
            (SelectionVector::Identity, true) => {
                for (row, group) in rows.pairs() {
                    add(row, group, data[row]);
                }
            }
            (sel, true) => match sel.indices() {
                Some(indices) => {
                    for (row, group) in rows.pairs() {
                        add(row, group, data[indices[row] as usize]);
                    }
                }
                None => {
                    for (row, group) in rows.pairs() {
                        add(row, group, data[sel.get(row)]);
                    }
                }
            },
            (sel, false) => {
                for (row, group) in rows.pairs() {
                    let index = sel.get(row);
                    if validity.is_valid(index) {
                        add(row, group, data[index]);
                    }
                }
            }
        }
        for group in 0..groups {
            let Some((sum, count)) = states.slot(group) else {
                unreachable!("an integer state");
            };
            for bank in 0..BANKS {
                sum.add_proven(sums[bank * groups + group]);
                *count += seen[bank * groups + group];
            }
        }
        return;
    }
    // the rows as they lie, none NULL: no lookup of each row's place or validity
    if matches!(u.sel, SelectionVector::Identity) && validity.count_valid(count) == count {
        for (row, group) in rows.pairs() {
            let Some((sum, count)) = states.slot(group) else {
                unreachable!("an integer state");
            };
            sum.add_proven(data[row].into());
            *count += 1;
        }
        return;
    }
    for (row, group) in rows.pairs() {
        let index = u.sel.get(row);
        if !validity.is_valid(index) {
            continue;
        }
        let Some((sum, count)) = states.slot(group) else {
            unreachable!("an integer state");
        };
        sum.add_proven(data[index].into());
        *count += 1;
    }
}

/// `BignumOperation`: the running sum of `sum` over BIGNUM.
fn add_bignums(left: &Value, right: &Value) -> Result<Value> {
    let (ValueData::Bytes(a), ValueData::Bytes(b)) = (left.data(), right.data()) else {
        unreachable!("a BIGNUM is stored as bytes");
    };
    let sum = bignum::add(a, b).map_err(|message| Error::new(ErrorKind::OutOfRange, message))?;
    Value::new(left.logical_type().clone(), ValueData::Bytes(sum))
}

/// Values of `ty` order as the integers they are stored as do, as their sort keys order.
pub(crate) fn ordered_as_stored(ty: &LogicalType) -> bool {
    use LogicalTypeId::*;
    matches!(
        ty.id(),
        TinyInt
            | SmallInt
            | Integer
            | BigInt
            | HugeInt
            | UTinyInt
            | USmallInt
            | UInteger
            | UBigInt
            | UHugeInt
            | Date
            | Time
            | TimeNs
            | TimestampSec
            | TimestampMs
            | Timestamp
            | TimestampNs
            | TimestampTz
            | TimestampTzNs
            | Decimal
    )
}

/// The sort key both `min`/`max` and DISTINCT compare values by.
/// Of `arg_min`, `arg_max` and their variants: whether the greatest key wins, and which rows count, as
/// `holistic::arg_extreme` and `arg_extreme_nulls` pick theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgRows {
    /// rows with both arguments
    Both,
    /// rows with a key
    Keyed,
    /// rows with a key, or the first row where none has one
    KeyedElseFirst,
}

fn arg_extreme_of(kind: AggregateKind) -> Option<(bool, ArgRows)> {
    use super::holistic::Holistic::*;
    let AggregateKind::Holistic(holistic) = kind else {
        return None;
    };
    Some(match holistic {
        ArgMin => (false, ArgRows::Both),
        ArgMax => (true, ArgRows::Both),
        ArgMinNull => (false, ArgRows::Keyed),
        ArgMaxNull => (true, ArgRows::Keyed),
        ArgMinNullsLast => (false, ArgRows::KeyedElseFirst),
        ArgMaxNullsLast => (true, ArgRows::KeyedElseFirst),
        _ => return None,
    })
}

/// Whether a row with the key `key` takes the place of the one with `have` in the state of an `arg_min` or `arg_max`
/// that wants the greatest key or the least: a key beats none, and of equal keys the one there stays.
fn beats(key: Option<&[u8]>, have: Option<&[u8]>, greatest: bool) -> bool {
    match (key, have) {
        (Some(key), Some(have)) => {
            if greatest {
                key > have
            } else {
                key < have
            }
        }
        (Some(_), None) => true,
        (None, _) => false,
    }
}

pub fn value_keys(input: &Vector, count: usize) -> Result<Vec<Vec<u8>>> {
    let instants = timetz_instants(input, count)?;
    create_sort_keys(
        &[(instants.as_ref().unwrap_or(input), OrderModifiers::ASC_NULLS_LAST)],
        count,
    )
}

/// [`value_keys`] in one buffer.
pub fn value_key_buffer(input: &Vector, count: usize) -> Result<SortKeys> {
    let instants = timetz_instants(input, count)?;
    let mut keys = SortKeys::default();
    keys.append(
        &[(instants.as_ref().unwrap_or(input), OrderModifiers::ASC_NULLS_LAST)],
        count,
    )?;
    Ok(keys)
}

/// The instants of a TIMETZ vector, by which its values order (`dtime_tz_t::operator<`); `None` for other types.
fn timetz_instants(input: &Vector, count: usize) -> Result<Option<Vector>> {
    if input.logical_type().id() != LogicalTypeId::TimeTz {
        return Ok(None);
    }
    let mut instants = Vector::new(LogicalType::UBIGINT, count.max(1));
    for row in 0..count {
        let value = input.get_value(row);
        let instant = match value.data() {
            ValueData::Int64(bits) => Value::ubigint(pintaildb_common::types::TimeTz(*bits as u64).sort_key()),
            _ => Value::null(LogicalType::UBIGINT),
        };
        instants.set_value(row, &instant)?;
    }
    Ok(Some(instants))
}

/// How the states of an aggregate keep its rows ([`AggregateFunction::kept_form`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptForm {
    /// [`AggregateState::Quantile`]
    Quantile,
    /// [`AggregateState::Listed`]
    Listed,
    /// [`AggregateState::Joined`]
    Joined,
    /// [`AggregateState::Points`]
    Points,
    /// not at all, or no more than [`super::holistic_states::fold_rows`] of them
    Folded,
    /// a [`Value`] each
    Values,
}

/// Whether a state of the aggregate is that of one row with its result so far.
fn reduces(kind: super::holistic::Holistic) -> bool {
    use super::holistic::Holistic::*;
    matches!(kind, BoolAnd | BoolOr | BitAnd | BitOr | BitXor)
}

/// `BitAndOperation`, `BitOrOperation` and `BitXorOperation`, and `BoolAndFunction` and `BoolOrFunction` of 0 and 1.
#[inline]
fn reduce_bits(kind: super::holistic::Holistic, a: i128, b: i128) -> i128 {
    use super::holistic::Holistic::*;
    match kind {
        BoolAnd | BitAnd => a & b,
        BoolOr | BitOr => a | b,
        BitXor => a ^ b,
        _ => unreachable!("{kind:?} keeps no bits"),
    }
}

/// The numbers of the state of an aggregate that [`AggregateFunction::folds_numbers`], started with its first row; the
/// `constants` of such states are none, shared by all.
#[inline]
fn numbers_of<'a>(
    kind: super::holistic::Holistic,
    state: &'a mut AggregateState,
    constants: &mut Option<Arc<Vec<Option<Value>>>>,
) -> Result<&'a mut super::holistic_states::Folding> {
    if let AggregateState::Rows(rows) = state
        && rows.is_empty()
    {
        let constants = Arc::clone(constants.get_or_insert_with(Arc::default));
        let numbers = super::holistic_states::Folding::numbers(kind, constants);
        *state = AggregateState::Folding(Box::new(numbers));
    }
    match state {
        AggregateState::Folding(numbers) => Ok(numbers),
        _ => Err(state_failure()),
    }
}

/// The members of a STRUCT vector of the arguments of an aggregate, for `count` rows.
fn packed_arguments(input: &Vector, count: usize) -> Vec<Vector> {
    let mut packed = input.clone();
    if packed.vector_type() != VectorType::Flat {
        packed.flatten(count);
    }
    packed.struct_children().to_vec()
}

/// What a value of `ty` takes in a column, room to grow included, besides the bytes of a text.
fn kept_width(ty: &LogicalType) -> usize {
    let width = match ty.physical_type() {
        PhysicalType::Varchar => std::mem::size_of::<usize>(),
        physical => physical.size().max(1),
    };
    width + width / 2
}

/// About what the texts of `rows` rows of `input` take.
pub fn text_bytes(input: &Vector, rows: Option<&[usize]>, count: usize) -> usize {
    if input.physical_type() != PhysicalType::Varchar {
        return 0;
    }
    let len = |row: usize| input.str_at(row).map_or(0, <[u8]>::len);
    match rows {
        Some(rows) => rows.iter().map(|&row| len(row)).sum(),
        None => (0..count).map(len).sum(),
    }
}

/// Whether a value of `ty` can be long: a text, or a nested value with one or with a list.
fn can_be_long(ty: &LogicalType) -> bool {
    match ty.physical_type() {
        PhysicalType::Varchar | PhysicalType::List => true,
        PhysicalType::Struct => ty.struct_children().iter().any(|(_, child)| can_be_long(child)),
        PhysicalType::Array => true,
        _ => false,
    }
}

/// How many texts of a chunk [`long_value_bytes`] looks at.
const SAMPLED_TEXTS: usize = 32;

/// About what the values of `rows` rows of `input` take that don't fit into a state themselves. Of many texts only some
/// are looked at: looking up each would take longer than `min` of them does.
fn long_value_bytes(input: &Vector, rows: Option<&[usize]>, count: usize) -> usize {
    if input.physical_type() == PhysicalType::Varchar {
        let long = |picked: usize, at: &dyn Fn(usize) -> usize| {
            let mut bytes = 0;
            let rows = (0..picked).map(|i| rows.map_or(at(i), |rows| rows[at(i)]));
            input.each_str_length(rows, |length| {
                bytes += if length > ExtremeText::INLINE { length } else { 0 }
            });
            bytes
        };
        let taken = rows.map_or(count, <[usize]>::len);
        if taken <= SAMPLED_TEXTS {
            return long(taken, &|i| i);
        }
        // (one of each `step` rows, not always the same one of them, as the lengths may follow a pattern)
        let step = taken / SAMPLED_TEXTS;
        let sampled = long(SAMPLED_TEXTS, &|i| i * step + i * 7919 % step);
        return sampled * taken / SAMPLED_TEXTS;
    }
    if input.physical_type() == PhysicalType::Struct {
        let fields = packed_arguments(input, count);
        return fields.iter().map(|field| long_value_bytes(field, rows, count)).sum();
    }
    if !can_be_long(input.logical_type()) {
        return 0;
    }
    let values = KeptRows::new(input, count);
    rows.map_or_else(|| values.bytes_of_range(0..count), |rows| values.bytes(rows))
}

impl AggregateFunction {
    /// Whether its state is the bits of an `input` of this type so far, in an [`AggregateState::Integer`] with a count
    /// that is not 0: `bit_and`, `bit_or` and `bit_xor` of integers, `bool_and` and `bool_or`. Its rows may come in any
    /// order and split in any way.
    pub fn reduces_bits(&self, input: &LogicalType) -> bool {
        use PhysicalType::*;
        let AggregateKind::Holistic(kind) = self.kind else {
            return false;
        };
        self.export.is_none()
            && reduces(kind)
            && *input == kind.return_type(&LogicalType::BOOLEAN, std::slice::from_ref(input))
            && matches!(
                input.physical_type(),
                Bool | Int8 | Int16 | Int32 | Int64 | Int128 | UInt8 | UInt16 | UInt32 | UInt64 | UInt128
            )
    }

    /// Whether the DOUBLEs of an `input` of this type go into its state as they come, an
    /// [`AggregateState::Folding`] of numbers.
    pub fn folds_numbers(&self, input: &LogicalType) -> bool {
        use super::holistic_states::{takes_numbers, takes_pairs};
        let AggregateKind::Holistic(kind) = self.kind else {
            return false;
        };
        match input.id() {
            LogicalTypeId::Struct => {
                let arguments = input.struct_children();
                takes_pairs(kind) && arguments.len() == 2 && arguments.iter().all(|(_, ty)| *ty == LogicalType::DOUBLE)
            }
            _ => takes_numbers(kind) && *input == LogicalType::DOUBLE,
        }
    }

    /// How its states keep rows of an `input` of this type; `None` for an aggregate that keeps none.
    fn kept_form(&self, input: &LogicalType) -> Option<KeptForm> {
        use super::holistic::Holistic as H;
        let kind = match self.kind {
            AggregateKind::List => {
                let kept = KeptColumn::keeps(input);
                return Some(if kept { KeptForm::Listed } else { KeptForm::Values });
            }
            AggregateKind::Holistic(_) if self.kind.keeps_best_row() => return None,
            AggregateKind::Holistic(H::CombineAggr) => return None,
            AggregateKind::Holistic(kind) => kind,
            _ => return None,
        };
        // (its state is [`AggregateState::Deviation`])
        if is_deviation(kind) && input.physical_type() == PhysicalType::Double {
            return None;
        }
        if self.reduces_bits(input) || self.folds_numbers(input) {
            return None;
        }
        let arguments = match input.id() {
            LogicalTypeId::Struct => input.struct_children(),
            _ => &[],
        };
        let is_text = |ty: &LogicalType| ty.id() == LogicalTypeId::Varchar;
        let form = match kind {
            H::Median if KeptQuantile::orders(input) => KeptForm::Quantile,
            H::Mad if *input == LogicalType::DOUBLE => KeptForm::Quantile,
            H::QuantileCont | H::QuantileDisc if arguments.first().is_some_and(|(_, ty)| KeptQuantile::orders(ty)) => {
                KeptForm::Quantile
            }
            H::StringAgg if is_text(input) || (arguments.len() == 2 && arguments.iter().all(|(_, ty)| is_text(ty))) => {
                KeptForm::Joined
            }
            H::Lttb => KeptForm::Points,
            kind if super::holistic_states::folds(kind) => KeptForm::Folded,
            kind if reduces(kind) && *input == kind.return_type(&LogicalType::BOOLEAN, std::slice::from_ref(input)) => {
                KeptForm::Folded
            }
            _ => KeptForm::Values,
        };
        // (the other exported states are made from the rows)
        let made_from_rows = self.export.is_some() && !matches!(form, KeptForm::Folded | KeptForm::Points);
        Some(if made_from_rows { KeptForm::Values } else { form })
    }

    /// Whether its states grow with the rows of an `input` of this type, whose values they keep.
    pub fn keeps_values(&self, input: &LogicalType) -> bool {
        self.kept_form(input).is_some()
    }

    /// Whether the aggregate keeps values of an `input` of this type and gives the very same result however its rows are
    /// split between states that are then combined, in any order: the quantiles of values of which equal ones are the
    /// same, AND, OR and XOR, and `approx_count_distinct`. Not `approx_quantile` and `approx_top_k`, which depend on
    /// the order of the rows, nor sums of DOUBLEs.
    pub fn splits_exactly(&self, input: &LogicalType) -> bool {
        if self.reduces_bits(input) {
            return true;
        }
        let AggregateKind::Holistic(kind) = self.kind else {
            return false;
        };
        if self.export.is_some() {
            return false;
        }
        match self.kept_form(input) {
            Some(KeptForm::Quantile) => {
                let values = match input.id() {
                    LogicalTypeId::Struct => input.struct_children().first().map(|(_, ty)| ty),
                    _ => Some(input),
                };
                values.is_some_and(KeptQuantile::orders_exactly)
            }
            Some(KeptForm::Folded) => reduces(kind) || kind == Holistic::ApproxCountDistinct,
            _ => false,
        }
    }

    /// What a row of an `input` of this type takes until its state folds it, what the state of one of `groups` groups
    /// takes at most, with the rows it has yet to fold, and what it takes from its first row on. None for the aggregates that fold none.
    /// A text of the input (a BIT, say) takes `text` bytes besides: it is only asked for aggregates that fold, as adding
    /// up the texts of the rows takes longer than most others take for them.
    pub fn folding_bytes(
        &self,
        input: &LogicalType,
        groups: usize,
        text: impl FnOnce() -> usize,
    ) -> Option<(usize, usize, usize)> {
        let (Some(KeptForm::Folded), AggregateKind::Holistic(kind)) = (self.kept_form(input), self.kind) else {
            return None;
        };
        if kind == Holistic::ApproxQuantile && self.export.is_none() {
            // (the values go into the digest as they come)
            let state = std::mem::size_of::<super::holistic_states::Folding>() + 32;
            let row = 2 * std::mem::size_of::<super::tdigest::Centroid>();
            return Some((row, super::holistic_states::DIGEST_BYTES, state));
        }
        if kind == Holistic::ApproxCountDistinct {
            // (the hash of a value goes into the sketch as it comes: 2 bytes, in a list with room to grow, until it has
            // all registers)
            let state = std::mem::size_of::<super::holistic_states::Folding>() + 32;
            return Some((4, super::hyperloglog::M + 16, state));
        }
        let values = match input.id() {
            LogicalTypeId::Struct => 1 + input.struct_children().len(),
            _ => 1,
        };
        let text = text();
        let row = values * std::mem::size_of::<Value>() + text;
        let state = std::mem::size_of::<super::holistic_states::Folding>() + 16 + if reduces(kind) { text } else { 0 };
        Some((
            row,
            state + (super::holistic_states::fold_rows(kind, groups) - 1) * row,
            0,
        ))
    }

    /// Whether its states keep each value once rather than once per row, so that they take less than
    /// [`Self::kept_bytes`] says, about as much as [`Self::condensed_bytes`].
    pub fn condenses(&self) -> bool {
        self.kind == AggregateKind::Holistic(super::holistic::Holistic::ApproxTopK) && self.export.is_none()
    }

    /// Whether its states keep one value each of an `input` of this type that can be long. [`Self::kept_bytes`] counts
    /// those of all rows, [`Self::condensed_bytes`] those that the states have.
    fn keeps_long_value(&self, input: &LogicalType) -> bool {
        use AggregateKind::*;
        (matches!(self.kind, Min | Max | First | Last | AnyValue) || self.kind.keeps_best_row())
            && self.user.is_none()
            && self.kept_form(input).is_none()
            && can_be_long(input)
    }

    /// Whether [`Self::kept_bytes`] counts more than its states keep of an `input` of this type, so that
    /// [`Self::condensed_bytes`] has to correct it.
    pub fn is_recounted(&self, input: &LogicalType) -> bool {
        self.condenses() || self.keeps_long_value(input)
    }

    /// What the states in `states` of a user-defined aggregate took on the heap when they were last counted; 0 for those
    /// of others.
    pub fn user_bytes(states: &StateList) -> usize {
        let StateList::States(states) = states else {
            return 0;
        };
        // (the states of a list are all of one aggregate)
        if !matches!(states.first(), Some(AggregateState::User(_))) {
            return 0;
        }
        let bytes = states.iter().map(|state| match state {
            AggregateState::User(Some(state)) => state.bytes(),
            _ => 0,
        });
        bytes.sum()
    }

    /// Whether threads can collect its values in [`AggregateState::Collecting`], for a digest that takes them in order.
    pub fn collects_values(&self) -> bool {
        self.kind == AggregateKind::Holistic(super::holistic::Holistic::ApproxQuantile)
            && self.export.is_none()
            && self.user.is_none()
    }

    /// Whether its result is the values in the order of the input: `list` and `string_agg`.
    pub fn joins_rows(&self) -> bool {
        matches!(
            self.kind,
            AggregateKind::List | AggregateKind::Holistic(super::holistic::Holistic::StringAgg)
        ) && self.export.is_none()
            && self.user.is_none()
    }

    /// Adds the values of `rows`, or of all rows, of an `approx_quantile` that are finite as doubles.
    fn collect_values(
        &self,
        input: &Vector,
        count: usize,
        rows: Option<&[(usize, usize)]>,
        collected: &mut super::holistic_states::DigestInput,
    ) -> Result<()> {
        let arguments = packed_arguments(input, count);
        let [values, fractions] = arguments.as_slice() else {
            return Err(state_failure());
        };
        let mut values = values.clone();
        values.flatten(count);
        let numbers = super::holistic_states::quantile_inputs(&values, count);
        let valid = values.to_unified(count);
        if collected.fractions.is_none() {
            // (the fractions are bound to a constant)
            let first = match rows {
                Some(rows) => rows.iter().map(|&(row, _)| row).find(|&row| valid.is_valid(row)),
                None => (0..count).find(|&row| valid.is_valid(row)),
            };
            collected.fractions = first.map(|row| fractions.get_value(row));
        }
        let all_valid = valid.validity.all_valid();
        let taken = |&row: &usize| (all_valid || valid.is_valid(row)) && numbers[row].is_finite();
        if rows.is_none() && all_valid && numbers.iter().all(|number| number.is_finite()) {
            collected.extend_from_slice(&numbers);
            return Ok(());
        }
        let numbers: Vec<f64> = match rows {
            None => (0..count).filter(taken).map(|row| numbers[row]).collect(),
            Some(rows) => {
                let rows = rows.iter().map(|&(row, _)| row);
                rows.filter(taken).map(|row| numbers[row]).collect()
            }
        };
        collected.extend_from_slice(&numbers);
        Ok(())
    }

    /// Whether its state is a list of the values of its rows as columns, NULLs included, so that threads can each make a
    /// part of it ([`AggregateState::Parts`]).
    pub fn lists_in_parts(&self, input: &LogicalType) -> bool {
        self.kind == AggregateKind::List
            && self.user.is_none()
            && self.export.is_none()
            && matches!(self.kept_form(input), Some(KeptForm::Listed))
    }

    /// What a state of a list of nested values takes besides those values; 0 for other states.
    pub fn list_state_bytes(&self, input: &LogicalType) -> usize {
        match self.kept_form(input) {
            Some(KeptForm::Listed) => KeptColumn::empty_bytes(input),
            _ => 0,
        }
    }

    /// About what the values in `states` take.
    pub fn condensed_bytes(states: &StateList) -> usize {
        let counted: usize = match states {
            StateList::States(states) => states
                .iter()
                .map(|state| match state {
                    AggregateState::Counted(counted) => counted.bytes(),
                    _ => 0,
                })
                .sum(),
            _ => 0,
        };
        counted + states.kept_value_bytes()
    }

    /// About what a state takes that [`SpilledStates`] wrote as `bytes` bytes.
    pub fn read_bytes(&self, input: &LogicalType, bytes: usize) -> usize {
        match self.kept_form(input) {
            Some(KeptForm::Folded | KeptForm::Values) => bytes * 3,
            _ => bytes * 3 / 2,
        }
    }

    /// Whether [`SpilledStates`] writes its states: not those of a user-defined aggregate, nor of `combine_aggr`, whose
    /// states are another aggregate's.
    pub fn can_spill_states(&self) -> bool {
        !matches!(
            self.kind,
            AggregateKind::User | AggregateKind::Holistic(Holistic::CombineAggr)
        )
    }

    /// About what its states grow by for `rows` of `input` (all `count` if `None`), besides what each state takes.
    pub fn kept_bytes(&self, input: &Vector, rows: Option<&[usize]>, count: usize) -> usize {
        let taken = rows.map_or(count, <[usize]>::len);
        let ty = input.logical_type();
        let arguments = |input: &Vector| match ty.id() {
            LogicalTypeId::Struct => packed_arguments(input, count),
            _ => vec![input.clone()],
        };
        match self.kept_form(ty) {
            None if self.keeps_long_value(ty) => long_value_bytes(input, rows, count),
            None | Some(KeptForm::Folded) => 0,
            Some(KeptForm::Listed) if ty.is_nested() => {
                let values = KeptRows::new(input, count);
                rows.map_or_else(|| values.bytes_of_range(0..count), |rows| values.bytes(rows))
            }
            Some(KeptForm::Listed) => taken * kept_width(ty) + text_bytes(input, rows, count) * 3 / 2,
            Some(KeptForm::Quantile) => {
                let values = &arguments(input)[0];
                taken * kept_width(values.logical_type()) + text_bytes(values, rows, count) * 3 / 2
            }
            Some(KeptForm::Points) => {
                let axes = arguments(input);
                taken
                    * axes
                        .iter()
                        .take(2)
                        .map(|axis| kept_width(axis.logical_type()))
                        .sum::<usize>()
            }
            Some(KeptForm::Joined) => {
                let texts: usize = arguments(input)
                    .iter()
                    .map(|input| text_bytes(input, rows, count))
                    .sum();
                (texts + taken) * 3 / 2
            }
            // the values, room for more of them, and their copies while the result is worked out
            Some(KeptForm::Values) => {
                let arguments = arguments(input);
                let texts: usize = arguments.iter().map(|input| text_bytes(input, rows, count)).sum();
                let values = 1 + arguments.len() + usize::from(self.condenses());
                2 * (taken * values * std::mem::size_of::<Value>() + texts)
            }
        }
    }

    /// [`Self::update`] of the states that keep the values of their rows as they are stored, or their texts joined.
    /// False, with `states` untouched, for the others.
    fn keep_rows(
        &self,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<bool> {
        let ty = input.logical_type();
        // of arguments that do not lie as they are, only the rows asked for are made so: a window asks for a few rows of
        // the same vector many times
        let gathers = rows.len() < count
            && match self.kept_form(ty) {
                Some(KeptForm::Quantile | KeptForm::Joined | KeptForm::Points) => {
                    ty.id() == LogicalTypeId::Struct && input.vector_type() != VectorType::Flat
                }
                Some(KeptForm::Listed) => ty.is_nested() && !KeptRows::lies_ready(input),
                _ => false,
            };
        if gathers {
            let mut taken = input.clone();
            let of = rows.iter().map(|&(row, _)| row as u32).collect();
            taken.slice(&SelectionVector::from_vec(of), rows.len());
            taken.flatten(rows.len());
            let rows: Vec<(usize, usize)> = rows.iter().map(|&(_, group)| group).enumerate().collect();
            return self.keep_rows(&taken, rows.len(), &rows, states);
        }
        let packed = |input: &Vector| match ty.id() {
            LogicalTypeId::Struct => packed_arguments(input, count),
            _ => vec![input.clone()],
        };
        match self.kept_form(ty) {
            Some(KeptForm::Quantile) => {
                let Some(&(first, _)) = rows.first() else {
                    return Ok(true);
                };
                let values = &packed(input)[0];
                // the fractions are the same in all rows; made once for the states that begin here
                let mut arguments = None;
                let row = (ty.id() == LogicalTypeId::Struct).then_some(first);
                super::kept::keep_values(&values.to_unified(count), rows, states, |state| {
                    if let AggregateState::Rows(_) = state {
                        let arguments = arguments.get_or_insert_with(|| {
                            let row = row.map(|row| input.get_value(row));
                            Arc::new(QuantileArguments::new(values.logical_type().clone(), row.as_ref()))
                        });
                        *state = AggregateState::Quantile(Box::new(KeptQuantile::new(arguments.clone())?));
                    }
                    match state {
                        AggregateState::Quantile(kept) => Ok(kept),
                        _ => Err(state_failure()),
                    }
                })?;
            }
            Some(KeptForm::Listed) => {
                let column = kept_list;
                if ty.is_nested() {
                    super::kept::keep_nested(&KeptRows::new(input, count), rows, states, |state| column(state, ty))?;
                } else {
                    super::kept::keep_column(&input.to_unified(count), rows, states, |state| column(state, ty))?;
                }
            }
            Some(KeptForm::Points) => {
                let arguments = packed(input);
                let [xs, ys, n] = arguments.as_slice() else {
                    return Err(state_failure());
                };
                let (x, y) = (xs.to_unified(count), ys.to_unified(count));
                let all_valid = x.validity.all_valid() && y.validity.all_valid();
                // (the number of points is bound to a constant)
                let mut target = None;
                for &(row, group) in rows {
                    if !(all_valid || x.is_valid(row) && y.is_valid(row)) {
                        continue;
                    }
                    let state = &mut states[group];
                    if let AggregateState::Rows(_) = state {
                        let target = match target {
                            Some(target) => target,
                            None if self.export.is_some() => usize::MAX,
                            None => super::lttb::target_of(&n.get_value(row))?,
                        };
                        let points = super::lttb::Points::new(xs.physical_type(), ys.physical_type(), target)?;
                        *state = AggregateState::Points(Box::new(points));
                    }
                    let AggregateState::Points(points) = state else {
                        return Err(state_failure());
                    };
                    target.get_or_insert(points.target());
                    points.push(&x, &y, row);
                }
            }
            Some(KeptForm::Joined) => {
                let arguments = packed(input);
                let texts = arguments[0].to_unified(count);
                let separators = arguments.get(1).map(|separators| separators.to_unified(count));
                for &(row, group) in rows {
                    if !texts.is_valid(row) {
                        continue;
                    }
                    // `StringAggBind`: a NULL separator leaves the bound one, a comma
                    let separator = match &separators {
                        Some(separators) if separators.is_valid(row) => separators.str_at(row),
                        _ => b",",
                    };
                    match &mut states[group] {
                        AggregateState::Joined(joined) => joined.push(separator, texts.str_at(row)),
                        state => *state = AggregateState::Joined(Joined::new(separator, texts.str_at(row))),
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// [`Self::finalize_list_into`] of states that are not needed afterwards: the values they keep change places, and
    /// texts and values go into the column without a copy of all of them.
    pub(crate) fn finish_list_into(
        &self,
        states: &mut StateList,
        range: std::ops::Range<usize>,
        return_type: &LogicalType,
        input: Option<&LogicalType>,
        column: &mut Vector,
        run: super::ranks::Run,
    ) -> Result<()> {
        if self.export.is_none()
            && let StateList::States(states) = &mut *states
        {
            let states = &mut states[range.clone()];
            let empty = || self.kind.initial_state();
            if states.iter().any(|state| matches!(state, AggregateState::Joined(_))) {
                let mut nulls = Vec::new();
                let mut ends = Vec::with_capacity(states.len());
                let mut bytes = Vec::new();
                for (row, state) in states.iter_mut().enumerate() {
                    match std::mem::replace(state, empty()) {
                        AggregateState::Joined(joined) if bytes.is_empty() => bytes = joined.into_text(),
                        AggregateState::Joined(joined) => bytes.extend_from_slice(joined.text()),
                        _ => nulls.push(row),
                    }
                    ends.push(bytes.len());
                }
                column.set_strs_owned(bytes, &ends);
                nulls.into_iter().for_each(|row| column.set_null(row, true));
                return Ok(());
            }
            if let AggregateKind::Holistic(kind) = self.kind
                && states.iter().any(|state| matches!(state, AggregateState::Quantile(_)))
            {
                for (row, state) in states.iter_mut().enumerate() {
                    let AggregateState::Quantile(mut kept) = std::mem::replace(state, empty()) else {
                        column.set_null(row, true);
                        continue;
                    };
                    match kept.double(kind, return_type, run)? {
                        Some(Some(result)) => column.data_mut::<f64>()[row] = result,
                        Some(None) => column.set_null(row, true),
                        None => column.set_value(row, &kept.finish(kind, return_type, run)?)?,
                    }
                }
                return Ok(());
            }
        }
        if let StateList::States(states) = &mut *states
            && states[range.clone()].iter().any(AggregateState::is_listed)
        {
            return write_lists(&mut states[range], column, run);
        }
        self.finalize_list_into(states, range, return_type, input, column)
    }
}

/// Where the values of the list `state` go, of type `ty`.
#[inline(always)]
fn kept_list<'a>(state: &'a mut AggregateState, ty: &LogicalType) -> Result<&'a mut KeptColumn> {
    if let AggregateState::List(None) = state {
        let column = KeptColumn::new(ty).ok_or_else(state_failure)?;
        *state = AggregateState::Listed(Box::new(column));
    }
    match state {
        AggregateState::Listed(column) => Ok(column),
        AggregateState::Parts(parts) => parts.last_mut().ok_or_else(state_failure),
        _ => Err(state_failure()),
    }
}

/// The lists `states` keep, which give them up, into `column`; those of many values with the threads of `run`.
fn write_lists(states: &mut [AggregateState], column: &mut Vector, run: super::ranks::Run) -> Result<()> {
    /// a list of fewer values goes into the column on this thread, its texts copied
    const MANY_VALUES: usize = 1 << 14;
    let mut at = reserve_lists(states, column);
    for (row, state) in states.iter_mut().enumerate() {
        let parts = match std::mem::replace(state, AggregateState::List(None)) {
            AggregateState::Listed(kept) if kept.len() >= MANY_VALUES => vec![*kept],
            AggregateState::Parts(parts) => parts,
            state => {
                at = write_list(&state, column, row, at);
                continue;
            }
        };
        let len: usize = parts.iter().map(KeptColumn::len).sum();
        KeptColumn::write_parts(parts, column.list_child_mut(), at, run)?;
        column.data_mut::<ListEntry>()[row] = ListEntry::new(at as u64, len as u64);
        at += len;
    }
    Ok(())
}

/// [`write_lists`] of states that keep them.
fn copy_lists(states: &[AggregateState], column: &mut Vector) {
    let mut at = reserve_lists(states, column);
    for (row, state) in states.iter().enumerate() {
        at = write_list(state, column, row, at);
    }
}

/// Makes room in `column` for the values of `states`, and says where the first goes.
fn reserve_lists(states: &[AggregateState], column: &mut Vector) -> usize {
    let total = states.iter().map(|state| match state {
        AggregateState::Listed(kept) => kept.len(),
        AggregateState::Parts(parts) => parts.iter().map(KeptColumn::len).sum(),
        AggregateState::Nested(values) => values.len(),
        AggregateState::Points(points) => points.picked(),
        _ => 0,
    });
    let at = column.list_size();
    column.set_list_size(at + total.sum::<usize>());
    at
}

/// The list `state` keeps, or NULL, into row `row` of `column`, its values from `at` on; where the next one's go.
fn write_list(state: &AggregateState, column: &mut Vector, row: usize, at: usize) -> usize {
    let len = match state {
        AggregateState::Listed(kept) => {
            kept.write(column.list_child_mut(), at);
            kept.len()
        }
        AggregateState::Parts(parts) => {
            let mut next = at;
            for part in parts {
                part.write(column.list_child_mut(), next);
                next += part.len();
            }
            next - at
        }
        AggregateState::Nested(values) => {
            values.write(column.list_child_mut(), at);
            values.len()
        }
        AggregateState::Points(points) => {
            points.write(column.list_child_mut(), at);
            points.picked()
        }
        _ => {
            column.set_null(row, true);
            return at;
        }
    };
    column.data_mut::<ListEntry>()[row] = ListEntry::new(at as u64, len as u64);
    at + len
}

/// What the arguments of an aggregate were bound to, `None` for those that are not constants.
type Constants = Arc<Vec<Option<Value>>>;

/// The states of an aggregate on their way to spill files and back: what states have in common, the arguments of a
/// quantile, is made and read once for as long as it stays the same.
#[derive(Debug, Default)]
pub struct SpilledStates {
    written: Option<(Arc<QuantileArguments>, Vec<u8>)>,
    read: Option<(Vec<u8>, Arc<QuantileArguments>)>,
    /// the same of what the arguments of a digest were bound to, read or written last
    constants: Option<(Constants, Vec<u8>)>,
}

impl SpilledStates {
    /// A part of `state`, from `from` on, for a spill file, and where the next one starts if there is more: parts read
    /// back by [`Self::read`] and combined in their order are the state.
    pub fn write(&mut self, state: &AggregateState, from: usize) -> Result<(Vec<u8>, Option<usize>)> {
        use AggregateState as S;
        let mut out = Vec::new();
        let serialize = |tag: u8, value: &Value| {
            let mut bytes = vec![tag];
            bytes.extend(BinarySerializer::serialize(value, SerializationOptions::default()));
            bytes
        };
        let (taken, len) = match state {
            S::Quantile(kept) => {
                out.push(1);
                let arguments = kept.arguments();
                if self
                    .written
                    .as_ref()
                    .is_none_or(|(written, _)| !Arc::ptr_eq(written, arguments))
                {
                    let value = Value::struct_value(vec![
                        ("value".into(), Value::null(arguments.ty().clone())),
                        ("row".into(), arguments.row().clone()),
                    ]);
                    let bytes = BinarySerializer::serialize(&value, SerializationOptions::default());
                    self.written = Some((arguments.clone(), bytes));
                }
                let arguments = self.written.as_ref().map_or(&[][..], |(_, bytes)| bytes);
                out.extend_from_slice(&(arguments.len() as u64).to_le_bytes());
                out.extend_from_slice(arguments);
                (kept.put(&mut out, from), kept.len())
            }
            S::Joined(joined) => {
                out.push(2);
                (joined.put(&mut out, from), joined.len())
            }
            S::Listed(column) => {
                out.push(3);
                (column.put(&mut out, from), column.len())
            }
            S::Points(points) => {
                out.push(14);
                (points.put(&mut out, from), points.len())
            }
            S::Deviation(dev) => {
                out.push(4);
                out.extend(dev.to_bytes());
                return Ok((out, None));
            }
            S::Folding(folding) if let Some(bytes) = folding.sketch_bytes() => {
                out.push(13);
                let constants = folding.constants();
                if self
                    .constants
                    .as_ref()
                    .is_none_or(|(written, _)| !Arc::ptr_eq(written, constants) && written != constants)
                {
                    let values = constants
                        .iter()
                        .map(|value| value.clone().unwrap_or_else(Value::sql_null));
                    let fields = values
                        .enumerate()
                        .map(|(at, value)| (format!("a{at}"), value))
                        .collect();
                    let bytes =
                        BinarySerializer::serialize(&Value::struct_value(fields), SerializationOptions::default());
                    self.constants = Some((constants.clone(), bytes));
                }
                let constants = self.constants.as_ref().map_or(&[][..], |(_, bytes)| bytes);
                out.extend_from_slice(&(constants.len() as u64).to_le_bytes());
                out.extend_from_slice(constants);
                out.extend(bytes);
                return Ok((out, None));
            }
            S::Folding(folding) => {
                let Some(bytes) = folding.to_bytes()? else {
                    return Ok((serialize(5, &folding.to_value()?), None));
                };
                out.push(11);
                out.extend(bytes);
                return Ok((out, None));
            }
            S::Counted(counted) => return Ok((serialize(12, &counted.to_value()?), None)),
            S::Exported(value) => return Ok((serialize(6, value), None)),
            S::Best(best) => {
                let key = best.0.clone().map_or_else(Value::sql_null, Value::blob);
                let value = Value::struct_value(vec![("key".into(), key), ("row".into(), best.1.clone())]);
                return Ok((serialize(7, &value), None));
            }
            S::Count(count) => {
                out.push(8);
                out.extend_from_slice(&count.to_le_bytes());
                return Ok((out, None));
            }
            S::Integer { sum, count } => {
                out.push(9);
                out.extend_from_slice(&sum.to_le_bytes());
                out.extend_from_slice(&count.to_le_bytes());
                return Ok((out, None));
            }
            S::Double { sum, count } => {
                // (whole, not as the double it comes to, which would depend on what was written when)
                out.push(10);
                out.extend(sum.to_words().iter().flat_map(|word| word.to_le_bytes()));
                out.extend_from_slice(&count.to_le_bytes());
                return Ok((out, None));
            }
            state => {
                out.push(0);
                out.extend(encode_state(state)?);
                return Ok((out, None));
            }
        };
        let next = from + taken;
        Ok((out, (next < len).then_some(next)))
    }

    /// The state [`Self::write`] wrote of an aggregate of `kind`, of an `input` of this type.
    pub fn read(&mut self, kind: AggregateKind, input: Option<&LogicalType>, bytes: &[u8]) -> Result<AggregateState> {
        use AggregateState as S;
        let (&tag, mut bytes) = bytes.split_first().ok_or_else(state_failure)?;
        let value = |bytes: &[u8]| -> Result<Value> { BinaryDeserializer::deserialize(bytes) };
        let fields = |value: Value| match value.data() {
            ValueData::Struct(fields) => Ok(fields.clone()),
            _ => Err(state_failure()),
        };
        Ok(match tag {
            0 => decode_state(bytes)?,
            1 => {
                let (len, rest) = bytes.split_first_chunk::<8>().ok_or_else(state_failure)?;
                let (arguments, mut rest) = rest
                    .split_at_checked(u64::from_le_bytes(*len) as usize)
                    .ok_or_else(state_failure)?;
                let arguments = match &self.read {
                    Some((read, made)) if read == arguments => made.clone(),
                    _ => {
                        let read = fields(value(arguments)?)?;
                        let [of, row] = read.as_slice() else {
                            return Err(state_failure());
                        };
                        let made = Arc::new(QuantileArguments::new(of.logical_type().clone(), Some(row)));
                        self.read = Some((arguments.to_vec(), made.clone()));
                        made
                    }
                };
                let mut kept = KeptQuantile::new(arguments)?;
                kept.take(&mut rest)?;
                S::Quantile(Box::new(kept))
            }
            2 => S::Joined(Joined::take(bytes)?),
            3 => {
                let ty = input.ok_or_else(state_failure)?;
                S::Listed(Box::new(KeptColumn::take(ty, &mut bytes)?))
            }
            14 => S::Points(Box::new(super::lttb::Points::take(bytes)?)),
            4 => S::Deviation(Dev::from_bytes(bytes)?),
            5 | 11 => {
                let AggregateKind::Holistic(kind) = kind else {
                    return Err(state_failure());
                };
                use super::holistic_states::Folding;
                S::Folding(Box::new(match tag {
                    5 => Folding::from_value(kind, &value(bytes)?)?,
                    _ => Folding::from_bytes(kind, bytes)?,
                }))
            }
            13 => {
                let AggregateKind::Holistic(kind) = kind else {
                    return Err(state_failure());
                };
                let (len, rest) = bytes.split_first_chunk::<8>().ok_or_else(state_failure)?;
                let (constants, sketch) = rest
                    .split_at_checked(u64::from_le_bytes(*len) as usize)
                    .ok_or_else(state_failure)?;
                if self.constants.as_ref().is_none_or(|(_, read)| read != constants) {
                    let values = fields(value(constants)?)?.into_iter().map(Some).collect();
                    self.constants = Some((Arc::new(values), constants.to_vec()));
                }
                let constants = self
                    .constants
                    .as_ref()
                    .map_or_else(Arc::default, |(values, _)| values.clone());
                let folding = super::holistic_states::Folding::from_sketch_bytes(kind, sketch, constants)?;
                S::Folding(Box::new(folding))
            }
            12 => S::Counted(Box::new(CountedValues::from_value(&value(bytes)?)?)),
            6 => S::Exported(Box::new(value(bytes)?)),
            7 => {
                let best = fields(value(bytes)?)?;
                let [key, row] = best.as_slice() else {
                    return Err(state_failure());
                };
                let key = match key.data() {
                    ValueData::Bytes(key) => Some(key.clone()),
                    _ => None,
                };
                S::Best(Box::new((key, row.clone())))
            }
            8 => S::Count(i64::from_le_bytes(bytes.try_into().map_err(|_| state_failure())?)),
            9 => {
                let (sum, count) = bytes.split_first_chunk::<16>().ok_or_else(state_failure)?;
                S::Integer {
                    sum: i128::from_le_bytes(*sum),
                    count: u64::from_le_bytes(count.try_into().map_err(|_| state_failure())?),
                }
            }
            10 => {
                let (sum, count) = bytes.split_first_chunk::<32>().ok_or_else(state_failure)?;
                let (words, _) = sum.as_chunks::<8>();
                let words = [0, 1, 2, 3].map(|word| u64::from_le_bytes(words[word]));
                S::Double {
                    sum: Box::new(ExactSum::from_words(words)),
                    count: u64::from_le_bytes(count.try_into().map_err(|_| state_failure())?),
                }
            }
            _ => return Err(state_failure()),
        })
    }
}

/// Combines the states in `input`, of an aggregate that [`folds_states`] names, into those of the groups of their rows.
fn add_folded_states(
    kind: super::holistic::Holistic,
    input: &Vector,
    count: usize,
    rows: &[(usize, usize)],
    states: &mut [AggregateState],
) -> Result<()> {
    use super::holistic_states::Folding;
    if rows.is_empty() {
        return Ok(());
    }
    let constants = Arc::default();
    let folding = |state: &mut AggregateState, add: &dyn Fn(&mut Folding) -> Result<()>| {
        if let AggregateState::Rows(_) = state {
            *state = AggregateState::Folding(Box::new(Folding::numbers(kind, Arc::clone(&constants))));
        }
        match state {
            AggregateState::Folding(state) => add(state),
            _ => Err(state_failure()),
        }
    };
    if kind == super::holistic::Holistic::ApproxCountDistinct {
        return read_sketches(input, count, rows, |group, registers| {
            folding(&mut states[group], &|state| {
                state.add_registers(registers);
                Ok(())
            })
        });
    }
    let layout = input.logical_type().state_layout();
    for &(row, group) in rows {
        let value = input.get_value(row);
        if !value.is_null() {
            let value = Value::new(layout.clone(), value.data().clone())?;
            folding(&mut states[group], &|state| state.add_state(&value))?;
        }
    }
    Ok(())
}

/// Combines `added` into `state`, which is an empty [`AggregateState::Rows`] before the first.
fn add_state(kind: AggregateKind, state: &mut AggregateState, added: &AggregateState) -> Result<()> {
    if let (
        AggregateState::Double { sum, count },
        AggregateState::Double {
            sum: other,
            count: more,
        },
    ) = (&mut *state, added)
        && let Some(total) = count.checked_add(*more)
    {
        sum.combine(other);
        *count = total;
        return Ok(());
    }
    let current = match std::mem::replace(state, AggregateState::Count(0)) {
        AggregateState::Rows(_) => kind.initial_state(),
        current => current,
    };
    *state = combine_states(kind, current, added.clone())?;
    Ok(())
}

/// The values of `input` into the least (`least`) or greatest of the groups of their rows, as keys
/// ([`StateList::Extremes`]): `MinMaxState<T>` of the C++ baseline, one compare a row.
fn update_extremes<T: ExtremeKey, R: GroupedRows + ?Sized>(
    input: &Vector,
    count: usize,
    rows: &R,
    keys: &mut [Option<u128>],
    least: bool,
) {
    let u = input.to_unified(count);
    let data = u.data::<T>();
    let mut take = |index: usize, group: usize| {
        let key = data[index].key();
        let slot = &mut keys[group];
        match slot {
            None => *slot = Some(key),
            Some(have) if (least && key < *have) || (!least && key > *have) => *have = key,
            Some(_) => {}
        }
    };
    if u.validity.all_valid() {
        for (row, group) in rows.pairs() {
            take(u.sel.get(row), group);
        }
    } else {
        for (row, group) in rows.pairs() {
            let index = u.sel.get(row);
            if u.validity.is_valid(index) {
                take(index, group);
            }
        }
    }
}

impl AggregateFunction {
    /// [`Self::update`] of a [`StateList`]: counts are counted as numbers.
    pub fn update_list(
        &self,
        input: Option<&Vector>,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut StateList,
    ) -> Result<()> {
        if self.update_listed(input, count, rows, states)? {
            return Ok(());
        }
        self.update(input, count, rows, states.states_mut())
    }

    /// [`Self::update_list`], and by how many bytes the states grew that say what they take: those of a user-defined
    /// aggregate ([`super::udf::AggregateUdf::state_bytes`]).
    pub fn update_list_counted(
        &self,
        input: Option<&Vector>,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut StateList,
    ) -> Result<isize> {
        match &self.user {
            Some(user) if self.kind == AggregateKind::User => {
                user.update(self, input, count, rows, states.states_mut())
            }
            _ => self.update_list(input, count, rows, states).map(|()| 0),
        }
    }

    /// Whether it is a user-defined aggregate that gives the same however its rows are split between threads.
    pub fn is_order_independent_user(&self) -> bool {
        self.user.as_ref().is_some_and(|user| user.0.order_independent())
    }

    /// [`Self::update_list`] of every row of a chunk in turn, `groups[row]` the group of each, where the list keeps
    /// its states as counts or sums; false, with nothing done, where it takes them as (row, group) pairs.
    pub fn update_list_each(
        &self,
        input: Option<&Vector>,
        count: usize,
        groups: &[usize],
        states: &mut StateList,
    ) -> Result<bool> {
        self.update_listed(input, count, &EachRow(groups), states)
    }

    /// For the states by slot of a perfect hash aggregate, whose rows per group it keeps apart: adds the values of
    /// `input` to the sums of groups `groups` (a row each) without counting them, as every value is valid, so that
    /// each count lags by the rows its group had since ([`StateList::add_counts`]). False, with nothing done, for
    /// other aggregates and inputs, which are counted as they go.
    pub fn add_uncounted(
        &self,
        input: Option<&Vector>,
        count: usize,
        groups: &[usize],
        states: &mut StateList,
    ) -> Result<bool> {
        use AggregateKind::*;
        if self.user.is_some() || groups.len() != count {
            return Ok(false);
        }
        if let (StateList::Counts(_), CountStar) = (&*states, self.kind) {
            return Ok(true);
        }
        let Some(input) = input else {
            return Ok(false);
        };
        let u = input.to_unified(count);
        if !matches!(u.sel, SelectionVector::Identity) || u.validity.count_valid(count) != count {
            return Ok(false);
        }
        match (states, self.kind) {
            (StateList::Counts(_), Count) => {}
            // a sum of values of 64 bits or fewer in 128 bits doesn't overflow; an unproven `int64_t` sum checks
            (StateList::IntegerSums(sums), SumInteger | SumDecimal | AvgInteger | AvgDecimal)
            | (StateList::IntegerSums(sums), SumNoOverflow)
                if self.kind != SumNoOverflow || self.proven_no_overflow =>
            {
                let sums = sums.as_mut_slice();
                macro_rules! add {
                    ($t:ty) => {{
                        for (&group, &value) in groups.iter().zip(&u.data::<$t>()[..count]) {
                            sums[group].sum += i128::from(value);
                        }
                    }};
                }
                match input.physical_type() {
                    PhysicalType::Int8 => add!(i8),
                    PhysicalType::Int16 => add!(i16),
                    PhysicalType::Int32 => add!(i32),
                    PhysicalType::Int64 => add!(i64),
                    _ => return Ok(false),
                }
            }
            // 64-bit sums of SMALLINTs: no addition of a chunk's rows can leave them
            (StateList::NarrowSums(sums), SumInteger | SumDecimal | AvgInteger | AvgDecimal)
                if input.physical_type() == PhysicalType::Int16 =>
            {
                let sums = sums.as_mut_slice();
                for (&group, &value) in groups.iter().zip(&u.data::<i16>()[..count]) {
                    sums[group].sum += i64::from(value);
                }
            }
            (StateList::NarrowSums(sums), SumNoOverflow | SumDecimal) if self.proven_no_overflow => {
                let sums = sums.as_mut_slice();
                macro_rules! add {
                    ($t:ty) => {{
                        for (&group, &value) in groups.iter().zip(&u.data::<$t>()[..count]) {
                            sums[group].sum.add_proven(i64::from(value));
                        }
                    }};
                }
                match input.physical_type() {
                    PhysicalType::Int32 => add!(i32),
                    PhysicalType::Int64 => add!(i64),
                    _ => return Ok(false),
                }
            }
            (StateList::DoubleSums(sums), SumDouble | AvgDouble) => {
                let sums = sums.as_mut_slice();
                for (&group, &value) in groups.iter().zip(&u.data::<f64>()[..count]) {
                    sums[group].sum.add(value);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// What [`Self::add_uncounted`] adds of a chunk of `count` rows, for a loop that adds those of several
    /// aggregates at once: nothing for a count, or the chunk's values and the sums they go into. `None` where it
    /// would add none (other aggregates, inputs that aren't flat or have NULLs, integers that aren't `int64_t`).
    pub fn uncounted_values<'a>(
        &self,
        input: Option<&'a Vector>,
        count: usize,
        states: &'a mut StateList,
    ) -> Option<UncountedValues<'a>> {
        use AggregateKind::*;
        if self.user.is_some() {
            return None;
        }
        if let (StateList::Counts(_), CountStar) = (&*states, self.kind) {
            return Some(UncountedValues::Nothing);
        }
        let input = input?;
        if input.vector_type() != VectorType::Flat || input.validity().count_valid(count) != count {
            return None;
        }
        let physical = input.physical_type();
        let integers = (physical == PhysicalType::Int64)
            .then(|| input.data::<i64>().get(..count))
            .flatten();
        let doubles = (physical == PhysicalType::Double)
            .then(|| input.data::<f64>().get(..count))
            .flatten();
        let integer_sum = match self.kind {
            SumInteger | SumDecimal | AvgInteger | AvgDecimal => true,
            SumNoOverflow => self.proven_no_overflow,
            _ => false,
        };
        let double_sum = matches!(self.kind, SumDouble | AvgDouble);
        match states {
            StateList::Counts(_) if self.kind == Count => Some(UncountedValues::Nothing),
            StateList::IntegerSums(sums) if integer_sum => {
                Some(UncountedValues::Integers(integers?, sums.as_mut_slice()))
            }
            StateList::NarrowSums(sums)
                if self.proven_no_overflow && matches!(self.kind, SumNoOverflow | SumDecimal) =>
            {
                Some(UncountedValues::Narrow(integers?, sums.as_mut_slice()))
            }
            StateList::DoubleSums(sums) if double_sum => Some(UncountedValues::Doubles(doubles?, sums.as_mut_slice())),
            _ => None,
        }
    }

    /// [`Self::update_list`] of a list that keeps counts or sums as they are: false for the others.
    fn update_listed<R: GroupedRows + ?Sized>(
        &self,
        input: Option<&Vector>,
        count: usize,
        rows: &R,
        states: &mut StateList,
    ) -> Result<bool> {
        use AggregateKind::*;
        match (states, self.kind, input) {
            (StateList::Counts(counts), CountStar, _) => {
                for (_, group) in rows.pairs() {
                    counts[group] += 1;
                }
            }
            (StateList::Counts(counts), Count, Some(input)) => {
                let u = input.to_unified(count);
                if u.validity.all_valid() {
                    for (_, group) in rows.pairs() {
                        counts[group] += 1;
                    }
                } else {
                    for (row, group) in rows.pairs() {
                        if u.is_valid(row) {
                            counts[group] += 1;
                        }
                    }
                }
            }
            (StateList::IntegerSums(sums), _, Some(input)) if self.user.is_none() => {
                self.update_sums(input, count, rows, sums.as_mut_slice())?;
            }
            (StateList::NarrowSums(sums), _, Some(input)) if self.user.is_none() => {
                self.update_sums(input, count, rows, sums.as_mut_slice())?;
            }
            (StateList::DoubleSums(sums), SumDouble | AvgDouble, Some(input)) if self.user.is_none() => {
                add_doubles(input, count, rows, sums.as_mut_slice());
            }
            (StateList::Extremes(keys, of), Min | Max, Some(input))
                if self.user.is_none() && *input.logical_type() == of.ty =>
            {
                by_extreme_type!(
                    of.ty.physical_type(),
                    T => update_extremes::<T, R>(input, count, rows, keys, of.least),
                    return Ok(false)
                );
            }
            (StateList::Values(list, of), Min | Max, Some(input))
                if self.user.is_none() && *input.logical_type() == of.ty =>
            {
                each_value!(list, values => ExtremeValue::update(input, count, rows, values, of.least));
            }
            (StateList::Bests(list, of), Holistic(_), Some(input))
                if self.user.is_none() && *input.logical_type() == of.input =>
            {
                each_best!(list, states => of.update(input, count, rows, states));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The integer `sum`s and `avg`s of [`Self::update_keyed`], into sums wherever they are kept.
    fn update_sums<R: GroupedRows + ?Sized, S: IntegerSlots + ?Sized>(
        &self,
        input: &Vector,
        count: usize,
        rows: &R,
        states: &mut S,
    ) -> Result<()> {
        use AggregateKind::*;
        match self.kind {
            // statistics proved that every sum fits in an `int64_t`
            SumNoOverflow | SumDecimal if self.proven_no_overflow => match input.physical_type() {
                PhysicalType::Int32 => add_proven::<i32, _, _>(input, count, rows, states),
                _ => add_proven::<i64, _, _>(input, count, rows, states),
            },
            // the `int64_t` sum: an addition past it fails as the repeated combine of a constant does
            SumNoOverflow => {
                match input.physical_type() {
                    PhysicalType::Int32 => add_integers::<i32, _, _>(input, count, rows, states)?,
                    _ => add_integers::<i64, _, _>(input, count, rows, states)?,
                }
                for (_, group) in rows.pairs() {
                    if let Some((sum, _)) = states.slot(group)
                        && i64::try_from(sum.wide()).is_err()
                    {
                        return Err(Error::new(
                            ErrorKind::OutOfRange,
                            "Overflow in repeated aggregate state combine",
                        ));
                    }
                }
            }
            SumInteger | SumDecimal | AvgInteger | AvgDecimal => match input.physical_type() {
                PhysicalType::Bool => add_integers::<bool, _, _>(input, count, rows, states)?,
                PhysicalType::Int16 => add_integers::<i16, _, _>(input, count, rows, states)?,
                PhysicalType::Int32 => add_integers::<i32, _, _>(input, count, rows, states)?,
                PhysicalType::Int64 => add_integers::<i64, _, _>(input, count, rows, states)?,
                PhysicalType::Int128 => add_integers::<i128, _, _>(input, count, rows, states)?,
                other => unreachable!("integer aggregate over {other}"),
            },
            other => unreachable!("{other:?} is not an integer sum"),
        }
        Ok(())
    }

    /// Adds the totals of rows of group `group` into its state: `rows` rows, and of the column the aggregate reads
    /// (`None` for `count(*)`), the sum of its values in them and how many are not NULL. As [`combine_states`] puts
    /// together the states of two threads, from a state made of the totals.
    pub fn add_totals(
        &self,
        states: &mut StateList,
        group: usize,
        rows: u64,
        column: Option<(i128, u64)>,
    ) -> Result<()> {
        use AggregateKind::*;
        let count = |n: u64| i64::try_from(n).map_err(|_| Error::new(ErrorKind::OutOfRange, "Overflow in COUNT"));
        let partial = match (self.kind, column) {
            (CountStar, _) => AggregateState::Count(count(rows)?),
            (Count, Some((_, valid))) => AggregateState::Count(count(valid)?),
            (SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal, Some((sum, valid))) => {
                AggregateState::Integer { sum, count: valid }
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("{} takes no totals", self.name),
                ));
            }
        };
        if let (StateList::Counts(counts), AggregateState::Count(n)) = (&mut *states, &partial) {
            let slot = &mut counts[group];
            *slot = slot
                .checked_add(*n)
                .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Overflow in COUNT"))?;
            return Ok(());
        }
        let sum = match (&mut *states, IntegerSum::of_state(&partial)) {
            (StateList::IntegerSums(sums), Some(partial)) => {
                sums[group].combine(partial)?;
                sums[group].sum
            }
            (StateList::NarrowSums(sums), _) if let Some(partial) = IntegerSum::<i64>::of_state(&partial) => {
                sums[group].combine(partial)?;
                i128::from(sums[group].sum)
            }
            _ => {
                let slot = &mut states.states_mut()[group];
                let current = std::mem::replace(slot, self.kind.initial_state());
                *slot = combine_states(self.kind, current, partial)?;
                match slot {
                    AggregateState::Integer { sum, .. } => *sum,
                    _ => 0,
                }
            }
        };
        // the `int64_t` sum, as `update` checks it
        if self.kind == SumNoOverflow && i64::try_from(sum).is_err() {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                "Overflow in repeated aggregate state combine",
            ));
        }
        Ok(())
    }

    /// [`Self::update_clustered`] of a [`StateList`].
    pub fn update_clustered_list(
        &self,
        input: Option<&Vector>,
        count: usize,
        clustered: &ClusteredRows,
        states: &mut StateList,
    ) -> Result<bool> {
        let counts = match states {
            StateList::Counts(counts) => counts,
            StateList::IntegerSums(sums) => {
                return match input {
                    Some(input) => self.update_clustered_sums(input, count, clustered, sums.as_mut_slice()),
                    None => Ok(false),
                };
            }
            StateList::NarrowSums(sums) => {
                return match input {
                    Some(input) => self.update_clustered_sums(input, count, clustered, sums.as_mut_slice()),
                    None => Ok(false),
                };
            }
            StateList::DoubleSums(_) | StateList::Extremes(..) | StateList::Values(..) | StateList::Bests(..) => {
                return Ok(false);
            }
            StateList::States(states) => return self.update_clustered(input, count, clustered, states),
        };
        if self.kind != AggregateKind::CountStar
            || input.is_some()
            || counts.len() != clustered.groups()
            || clustered.rows_total() != count
        {
            return Ok(false);
        }
        for (n, &rows) in counts.iter_mut().zip(&clustered.counts) {
            *n += i64::from(rows);
        }
        Ok(true)
    }

    /// [`Self::finalize_into`] of states `range` of a [`StateList`]: counts that are the result go into the column as
    /// they are, and sums and averages of the states as the list has them.
    pub fn finalize_list_into(
        &self,
        states: &StateList,
        range: std::ops::Range<usize>,
        return_type: &LogicalType,
        input: Option<&LogicalType>,
        column: &mut Vector,
    ) -> Result<()> {
        if let StateList::Counts(counts) = states
            && self.export.is_none()
            && self.user.is_none()
            && return_type.physical_type() == PhysicalType::Int64
        {
            column.data_mut::<i64>()[..range.len()].copy_from_slice(&counts[range]);
            return Ok(());
        }
        if self.export.is_none() && self.user.is_none() {
            let range = range.clone();
            let written = match states {
                StateList::IntegerSums(sums) => {
                    finalize_states_typed(self.kind, &sums[range], return_type, input, column)?
                }
                StateList::NarrowSums(sums) => {
                    finalize_states_typed(self.kind, &sums[range], return_type, input, column)?
                }
                StateList::DoubleSums(sums) => {
                    finalize_states_typed(self.kind, &sums[range], return_type, input, column)?
                }
                _ => false,
            };
            if written {
                return Ok(());
            }
        }
        if let StateList::Bests(list, of) = states
            && self.export.is_none()
            && self.user.is_none()
            && return_type == of.arg_type()
            && column.logical_type() == return_type
        {
            each_best!(list, rows => of.finalize(&rows[range], column));
            return Ok(());
        }
        if let StateList::Values(list, of) = states
            && self.export.is_none()
            && self.user.is_none()
            && *return_type == of.ty
            && column.logical_type() == return_type
        {
            each_value!(list, values => ExtremeValue::write(column, &values[range]));
            return Ok(());
        }
        if let StateList::Extremes(keys, of) = states
            && self.export.is_none()
            && self.user.is_none()
            && *return_type == of.ty
            && column.logical_type() == return_type
        {
            let keys = &keys[range];
            by_extreme_type!(of.ty.physical_type(), T => {
                let data = column.data_mut::<T>();
                for (slot, key) in data.iter_mut().zip(keys) {
                    if let Some(key) = key {
                        *slot = T::of_key(*key);
                    }
                }
            }, unreachable!("a type with extreme keys"));
            let validity = column.validity_mut();
            for (row, key) in keys.iter().enumerate() {
                if key.is_none() {
                    validity.set_invalid(row);
                }
            }
            return Ok(());
        }
        self.finalize_into(&states.states_of(range), return_type, input, column)
    }

    /// `update`: adds `rows` (row of `input`, group) to the states of their groups. Rows are
    /// given explicitly because a FILTER or DISTINCT may skip some.
    pub fn update(
        &self,
        input: Option<&Vector>,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<()> {
        self.update_keyed(input, count, rows, states, None)
    }

    /// [`Self::update`] of one row into one state, for a window whose frame grows by a row at a time: the sums and
    /// averages of numbers, and counts, which [`Self::update`] sets up more for than one row takes. False, with
    /// `state` untouched, for the others and for a sum that overflows, which [`Self::update`] has the error of.
    pub fn update_row(&self, input: &UnifiedFormat, row: usize, state: &mut AggregateState) -> bool {
        use AggregateKind::*;
        if self.user.is_some() || self.export.is_some() {
            return false;
        }
        let index = input.sel.get(row);
        let valid = input.validity.is_valid(index);
        match (self.kind, state) {
            (Count, AggregateState::Count(n)) => *n += i64::from(valid),
            (SumDouble | AvgDouble, AggregateState::Double { sum, count })
                if input.physical_type() == PhysicalType::Double =>
            {
                if valid {
                    sum.add(input.data::<f64>()[index]);
                    *count += 1;
                }
            }
            (
                SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal,
                AggregateState::Integer { sum, count },
            ) => {
                let value = match input.physical_type() {
                    _ if !valid => return true,
                    PhysicalType::Int16 => i128::from(input.data::<i16>()[index]),
                    PhysicalType::Int32 => i128::from(input.data::<i32>()[index]),
                    PhysicalType::Int64 => i128::from(input.data::<i64>()[index]),
                    PhysicalType::Int128 => input.data::<i128>()[index],
                    _ => return false,
                };
                let Some(total) = sum.checked_add(value) else {
                    return false;
                };
                if self.kind == SumNoOverflow && i64::try_from(total).is_err() {
                    return false;
                }
                *sum = total;
                *count += 1;
            }
            _ => return false,
        }
        true
    }

    /// [`Self::update`] of every row of `input` into the one state of an aggregate without groups
    /// (`UngroupedAggregateState::Sink`): counts, and the sums of integers of 64 bits or fewer, in one loop over the
    /// vector. False, with `state` untouched, for the others, which take their rows as pairs.
    pub fn update_all(&self, input: Option<&Vector>, count: usize, state: &mut AggregateState) -> Result<bool> {
        use AggregateKind::*;
        if self.user.is_some() {
            return Ok(false);
        }
        match (self.kind, input, state) {
            (_, Some(input), AggregateState::Collecting(collected)) => {
                self.collect_values(input, count, None, collected)?;
                Ok(true)
            }
            // a list: the vector column by column
            (List, Some(input), state) if self.lists_in_parts(input.logical_type()) => {
                let ty = input.logical_type();
                let column = kept_list(state, ty)?;
                if ty.is_nested() {
                    column.extend_rows(&KeptRows::new(input, count), 0..count);
                } else {
                    column.extend(&input.to_unified(count), 0..count);
                }
                Ok(true)
            }
            (CountStar, None, AggregateState::Count(n)) => {
                *n += count as i64;
                Ok(true)
            }
            // numbers, dates, times, intervals and booleans: the best row of the vector, then a key of it alone
            (Min | Max, Some(input), state @ AggregateState::Extreme(_))
                if ordered_as_stored(input.logical_type())
                    || matches!(
                        input.logical_type().id(),
                        LogicalTypeId::Float | LogicalTypeId::Double | LogicalTypeId::Boolean | LogicalTypeId::Interval
                    ) =>
            {
                let row = match input.logical_type().physical_type() {
                    PhysicalType::Int8 => self.extreme_row::<i8>(input, count, state),
                    PhysicalType::Int16 => self.extreme_row::<i16>(input, count, state),
                    PhysicalType::Int32 => self.extreme_row::<i32>(input, count, state),
                    PhysicalType::Int64 => self.extreme_row::<i64>(input, count, state),
                    PhysicalType::Int128 => self.extreme_row::<i128>(input, count, state),
                    PhysicalType::UInt8 => self.extreme_row::<u8>(input, count, state),
                    PhysicalType::UInt16 => self.extreme_row::<u16>(input, count, state),
                    PhysicalType::UInt32 => self.extreme_row::<u32>(input, count, state),
                    PhysicalType::UInt64 => self.extreme_row::<u64>(input, count, state),
                    PhysicalType::UInt128 => self.extreme_row::<u128>(input, count, state),
                    PhysicalType::Float => self.extreme_row::<f32>(input, count, state),
                    PhysicalType::Double => self.extreme_row::<f64>(input, count, state),
                    PhysicalType::Bool => self.extreme_row::<bool>(input, count, state),
                    PhysicalType::Interval => self.extreme_interval(input, count),
                    _ => return Ok(false),
                };
                if let Some(row) = row {
                    self.settle_extreme(input, row, state)?;
                }
                Ok(true)
            }
            (Count, Some(input), AggregateState::Count(n)) => {
                let u = input.to_unified(count);
                let valid = if u.validity.all_valid() || matches!(u.sel, SelectionVector::Identity) {
                    u.validity.count_valid(count)
                } else {
                    (0..count).filter(|&row| u.is_valid(row)).count()
                };
                *n += valid as i64;
                Ok(true)
            }
            (
                SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal,
                Some(input),
                AggregateState::Integer { sum, count: seen },
            ) => {
                let kind = self.kind;
                macro_rules! add {
                    ($t:ty) => {{
                        let u = input.to_unified(count);
                        let data = u.data::<$t>();
                        let (added, rows) = match (&u.sel, u.validity.all_valid()) {
                            (sel, true) => (selected_sum(data, sel, count), count as u64),
                            (sel, false) => selected_sum_of_valid(data, sel, &u.validity, count),
                        };
                        // a sum of values of 64 bits or fewer can't overflow 128 bits within a chunk; the total can
                        *sum = sum
                            .checked_add(added)
                            .ok_or_else(|| Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine"))?;
                        *seen += rows;
                        // the `int64_t` sum: an addition past it fails as the repeated combine of a constant does
                        if kind == SumNoOverflow && i64::try_from(*sum).is_err() {
                            return Err(Error::new(
                                ErrorKind::OutOfRange,
                                "Overflow in repeated aggregate state combine",
                            ));
                        }
                        Ok(true)
                    }};
                }
                match input.physical_type() {
                    PhysicalType::Bool => add!(bool),
                    PhysicalType::Int16 => add!(i16),
                    PhysicalType::Int32 => add!(i32),
                    PhysicalType::Int64 => add!(i64),
                    _ => Ok(false),
                }
            }
            (SumDouble | AvgDouble, Some(input), AggregateState::Double { sum, count: seen })
                if input.physical_type() == PhysicalType::Double =>
            {
                let u = input.to_unified(count);
                let data = u.data::<f64>();
                if matches!(u.sel, SelectionVector::Identity) {
                    *seen += match u.validity.entries() {
                        Some(entries) if u.validity.count_valid(count) < count => {
                            sum.add_valid(&data[..count], entries)
                        }
                        _ => {
                            sum.add_all(&data[..count]);
                            count as u64
                        }
                    };
                    return Ok(true);
                }
                *seen += sum.add_some((0..count).map(|row| {
                    let index = u.sel.get(row);
                    u.validity.is_valid(index).then(|| data[index])
                }));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// `min`/`max` of VARCHARs: the order of their sort keys is the order of their bytes (each byte plus one, then
    /// a delimiter below them all), so the rows of a chunk are compared by their bytes, the best of each group
    /// against what the group has, and a key is made only of a row that takes its group's place. Encoding every
    /// row of every chunk was most of what these aggregates cost.
    fn update_extreme_strings(
        &self,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<()> {
        let least = self.kind == AggregateKind::Min;
        let better = |candidate: &[u8], current: &[u8]| {
            if least {
                candidate < current
            } else {
                candidate > current
            }
        };
        let u = input.to_unified(count);
        let strings = u.data::<StringT>();
        // the first bytes of a string, which order the strings where they differ (the padding of a short one
        // is zeros, which no byte orders before), and of an inlined string all of them, and its length for those
        // that only differ in trailing zeros
        let order_of = |row: usize| {
            let header = &strings[u.sel.get(row)];
            let prefix = u32::from_be_bytes(header.prefix());
            let inlined = header
                .inlined_words()
                .map(|(head, tail)| (head.swap_bytes(), tail.swap_bytes(), header.len()));
            (prefix, inlined)
        };
        let wins = |order: std::cmp::Ordering| order == if least { Less } else { Greater };
        // the row of the chunk that is the best of its group so far, its order and its bytes; of equal ones the
        // first, as with keys
        type Order = (u32, Option<(u64, u32, usize)>);
        let mut best: Vec<Option<(usize, Order, &[u8])>> = vec![None; states.len()];
        for &(row, group) in rows {
            if !u.is_valid(row) {
                continue;
            }
            let order = order_of(row);
            let take = match best[group] {
                None => true,
                Some((_, have, bytes)) => match (order.1, have.1) {
                    (Some(words), Some(have_words)) => wins(words.cmp(&have_words)),
                    _ => match order.0.cmp(&have.0) {
                        std::cmp::Ordering::Equal => better(u.str_at(row), bytes),
                        other => wins(other),
                    },
                },
            };
            if take {
                best[group] = Some((row, order, u.str_at(row)));
            }
        }
        for (group, best) in best.into_iter().enumerate() {
            let Some((row, _, _)) = best else {
                continue;
            };
            let AggregateState::Extreme(current) = &mut states[group] else {
                unreachable!("a min/max state");
            };
            let text = u.str_at(row);
            let wins = match current.as_deref() {
                None => true,
                Some((_, value)) => match value.data() {
                    ValueData::Bytes(have) => better(text, have),
                    // (a state of strings holds a string: this is not reached)
                    _ => true,
                },
            };
            if wins {
                let value = input.get_value(row);
                let mut one = Vector::new(input.logical_type().clone(), 1);
                one.set_value(0, &value)?;
                let key = value_keys(&one, 1)?.pop().expect("the key of one row");
                *current = Some(Box::new((key, value)));
            }
        }
        Ok(())
    }

    /// `update_extreme_strings` of values that order as they are stored: the best of each group in the chunk is
    /// found by comparing the values, and only it gets a key, to compare with what the group has.
    fn update_extreme_native<T: NativeType + DuckOrd>(
        &self,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<()> {
        let least = self.kind == AggregateKind::Min;
        let u = input.to_unified(count);
        let data = u.data::<T>();
        // the row of the chunk that is the best of its group so far, and its value; of equal ones the first
        let mut best: Vec<Option<(usize, T)>> = vec![None; states.len()];
        for &(row, group) in rows {
            let index = u.sel.get(row);
            if !u.validity.is_valid(index) {
                continue;
            }
            let value = data[index];
            // `DuckOrd` orders as the keys do: a NaN is the greatest, and -0.0 is 0.0
            let take = best[group].is_none_or(|(_, have)| value.duck_cmp(&have) == if least { Less } else { Greater });
            if take {
                best[group] = Some((row, value));
            }
        }
        for (group, best) in best.into_iter().enumerate() {
            if let Some((row, _)) = best {
                self.settle_extreme(input, row, &mut states[group])?;
            }
        }
        Ok(())
    }

    /// The row `row` of `input`, the best of a chunk for a `min`/`max` state, compared with what the state has by
    /// its key, and taken where it wins: a key is made once a chunk, not for each row.
    fn settle_extreme(&self, input: &Vector, row: usize, state: &mut AggregateState) -> Result<()> {
        let least = self.kind == AggregateKind::Min;
        let AggregateState::Extreme(current) = state else {
            unreachable!("a min/max state");
        };
        let value = input.get_value(row);
        let mut one = Vector::new(input.logical_type().clone(), 1);
        one.set_value(0, &value)?;
        let key = value_keys(&one, 1)?.pop().expect("the key of one row");
        let wins = current
            .as_ref()
            .is_none_or(|extreme| if least { key < extreme.0 } else { key > extreme.0 });
        if wins {
            *current = Some(Box::new((key, value)));
        }
        Ok(())
    }

    /// The row of the first `count` of `input` that is the least (`min`) or greatest (`max`) of them, the first of
    /// equal ones; `None` where all are NULL or none is better than what `state` has. The best value first, without the
    /// pairs of rows and groups, and its row only where the state takes it, as it does of few chunks.
    fn extreme_row<T: NativeType + DuckOrd>(
        &self,
        input: &Vector,
        count: usize,
        state: &AggregateState,
    ) -> Option<usize> {
        if count == 0 {
            return None;
        }
        let least = self.kind == AggregateKind::Min;
        let want = if least { Less } else { Greater };
        let u = input.to_unified(count);
        let data = u.data::<T>();
        let is_new = |best: T| {
            Self::extreme_of_state::<T>(state, input.logical_type()).is_none_or(|have| best.duck_cmp(&have) == want)
        };
        if u.validity.all_valid() {
            if matches!(u.sel, SelectionVector::Identity) {
                let values = &data[..count];
                let best = T::extreme(values, least);
                let row = || values.iter().position(|value| value.duck_eq(&best));
                return is_new(best).then(row).flatten();
            }
            if let Some(indices) = u.sel.indices() {
                // a loop for each of the two, so that the compare is not of what is looked for
                let indices = &indices[..count];
                let first = data[indices[0] as usize];
                let values = indices.iter().map(|&index| data[index as usize]);
                let best = if least {
                    values.fold(
                        first,
                        |best, value| if value.duck_cmp(&best) == Less { value } else { best },
                    )
                } else {
                    values.fold(
                        first,
                        |best, value| if value.duck_cmp(&best) == Greater { value } else { best },
                    )
                };
                let row = || indices.iter().position(|&index| data[index as usize].duck_eq(&best));
                return is_new(best).then(row).flatten();
            }
        }
        // a value of the rows in place of each NULL among them changes neither bound
        let valid = |row: usize| Some(u.sel.get(row)).filter(|&index| u.validity.is_valid(index));
        let first = data[(0..count).find_map(valid)?];
        let best = match (&u.sel, u.validity.entries()) {
            (SelectionVector::Identity, Some(entries)) => {
                T::extreme(&nulls_replaced(&data[..count], entries, first), least)
            }
            (sel, _) => (0..count).fold(first, |best, row| {
                let index = sel.get(row);
                let value = if u.validity.is_valid(index) { data[index] } else { first };
                if value.duck_cmp(&best) == want { value } else { best }
            }),
        };
        let row = || (0..count).position(|row| valid(row).is_some_and(|index| data[index].duck_eq(&best)));
        is_new(best).then(row).flatten()
    }

    /// The value of a `min`/`max` state of values of type `ty`, stored as `T`; `None` before its first.
    fn extreme_of_state<T: NativeType>(state: &AggregateState, ty: &LogicalType) -> Option<T> {
        let AggregateState::Extreme(Some(extreme)) = state else {
            return None;
        };
        let mut one = Vector::new(ty.clone(), 1);
        one.set_value(0, &extreme.1).ok()?;
        Some(one.data::<T>()[0])
    }

    /// [`Self::extreme_row`] of intervals, whose parts are carried into one another once a row to be compared.
    fn extreme_interval(&self, input: &Vector, count: usize) -> Option<usize> {
        let least = self.kind == AggregateKind::Min;
        let u = input.to_unified(count);
        let data = u.data::<Interval>();
        let mut best: Option<(usize, i128)> = None;
        for row in 0..count {
            let index = u.sel.get(row);
            if !u.validity.is_valid(index) {
                continue;
            }
            let value = data[index].total_micros();
            if best.is_none_or(|(_, have)| if least { value < have } else { value > have }) {
                best = Some((row, value));
            }
        }
        best.map(|(row, _)| row)
    }

    /// [`Self::update`] of every row of `input` into the state of its group, from the rows of the chunk in the
    /// order of their groups (`UpdateStatesClustered`): counts, and the sums of integers of 64 bits or fewer without
    /// NULLs. False, with `states` untouched, for the others and where a total would overflow, which then take their
    /// rows as pairs (and the error of the row that overflows).
    pub fn update_clustered(
        &self,
        input: Option<&Vector>,
        count: usize,
        clustered: &ClusteredRows,
        states: &mut [AggregateState],
    ) -> Result<bool> {
        use AggregateKind::*;
        if self.user.is_some() || states.len() != clustered.groups() || clustered.rows_total() != count {
            return Ok(false);
        }
        let Some(input) = input else {
            if self.kind != CountStar {
                return Ok(false);
            }
            for (state, &rows) in states.iter_mut().zip(&clustered.counts) {
                if let AggregateState::Count(n) = state {
                    *n += i64::from(rows);
                }
            }
            return Ok(true);
        };
        if !states
            .iter()
            .all(|state| matches!(state, AggregateState::Integer { .. }))
        {
            return Ok(false);
        }
        self.update_clustered_sums(input, count, clustered, states)
    }

    /// The integer sums of [`Self::update_clustered`], into sums wherever they are kept, every one a sum.
    fn update_clustered_sums<S: IntegerSlots + ?Sized>(
        &self,
        input: &Vector,
        count: usize,
        clustered: &ClusteredRows,
        states: &mut S,
    ) -> Result<bool> {
        use AggregateKind::*;
        if self.user.is_some()
            || states.groups() != clustered.groups()
            || clustered.rows_total() != count
            || !matches!(
                self.kind,
                SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal
            )
        {
            return Ok(false);
        }
        let u = input.to_unified(count);
        if !u.validity.all_valid() {
            return Ok(false);
        }
        let added = match input.physical_type() {
            PhysicalType::Int16 => clustered.sums(u.data::<i16>(), &u.sel),
            PhysicalType::Int32 => clustered.sums(u.data::<i32>(), &u.sel),
            PhysicalType::Int64 => clustered.sums(u.data::<i64>(), &u.sel),
            _ => return Ok(false),
        };
        let mut totals = Vec::with_capacity(states.groups());
        for (group, added) in added.into_iter().enumerate() {
            let Some((sum, _)) = states.slot(group) else {
                return Ok(false);
            };
            let Some(total) = sum.checked_add_wide(added) else {
                return Ok(false);
            };
            // the `int64_t` sum: the rows in turn give the error of the one past it
            if self.kind == SumNoOverflow && i64::try_from(total.wide()).is_err() {
                return Ok(false);
            }
            totals.push(total);
        }
        for (group, (total, &rows)) in totals.into_iter().zip(&clustered.counts).enumerate() {
            if let Some((sum, count)) = states.slot(group) {
                *sum = total;
                *count += u64::from(rows);
            }
        }
        Ok(true)
    }

    /// `update`, with the [`value_key_buffer`] of `input` when the caller has them. A window updates one
    /// state many times from the same input, so `min`/`max` must not encode all of it each time.
    pub fn update_keyed(
        &self,
        input: Option<&Vector>,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
        keys: Option<&SortKeys>,
    ) -> Result<()> {
        use AggregateKind::*;
        if self.kind == User && input.is_none() {
            let user = self.user.as_ref().expect("a user-defined aggregate has its callbacks");
            return user.update(self, None, count, rows, states).map(|_| ());
        }
        let Some(input) = input else {
            // count_star counts rows, whatever they hold: for few groups, counted apart and then added to the states
            if states.len() == 1 {
                if let AggregateState::Count(n) = &mut states[0] {
                    *n += rows.len() as i64;
                }
                return Ok(());
            }
            if states.len() <= LOCAL_SUM_GROUPS && rows.len() >= states.len() {
                let mut counts = vec![0i64; states.len()];
                for &(_, group) in rows {
                    counts[group] += 1;
                }
                for (state, added) in states.iter_mut().zip(counts) {
                    if let AggregateState::Count(n) = state {
                        *n += added;
                    }
                }
                return Ok(());
            }
            for &(_, group) in rows {
                if let AggregateState::Count(n) = &mut states[group] {
                    *n += 1;
                }
            }
            return Ok(());
        };
        match self.kind {
            User => {
                let user = self.user.as_ref().expect("a user-defined aggregate has its callbacks");
                return user.update(self, Some(input), count, rows, states).map(|_| ());
            }
            Holistic(holistic) if is_deviation(holistic) && input.physical_type() == PhysicalType::Double => {
                let u = input.to_unified(count);
                let data = u.data::<f64>();
                for &(row, group) in rows {
                    let index = u.sel.get(row);
                    if !u.validity.is_valid(index) {
                        continue;
                    }
                    let state = &mut states[group];
                    if let AggregateState::Rows(_) = state {
                        *state = AggregateState::Deviation(Dev::default());
                    }
                    let AggregateState::Deviation(dev) = state else {
                        unreachable!("the state of a deviation");
                    };
                    dev.update(data[index]);
                }
            }
            Holistic(_) | List if self.keep_rows(input, count, rows, states)? => {}
            Holistic(super::holistic::Holistic::CombineAggr) if self.add_states(input, count, rows, states)? => {}
            Holistic(_) if self.update_best_rows(input, count, rows, states)? => {}
            Holistic(super::holistic::Holistic::ApproxQuantile)
                if let [AggregateState::Collecting(collected)] = &mut *states =>
            {
                self.collect_values(input, count, Some(rows), collected)?;
            }
            Holistic(super::holistic::Holistic::ApproxQuantile) if self.export.is_none() => {
                let arguments = packed_arguments(input, count);
                let [values, fractions] = arguments.as_slice() else {
                    return Err(state_failure());
                };
                let mut values = values.clone();
                values.flatten(count);
                let numbers = super::holistic_states::quantile_inputs(&values, count);
                let valid = values.to_unified(count);
                // (the fractions are bound to a constant)
                let mut constants = None;
                for &(row, group) in rows {
                    if !valid.is_valid(row) {
                        continue;
                    }
                    let state = &mut states[group];
                    if let AggregateState::Rows(_) = state {
                        let constants =
                            constants.get_or_insert_with(|| Arc::new(vec![None, Some(fractions.get_value(row))]));
                        let digest = super::holistic_states::Folding::digest(constants.clone());
                        *state = AggregateState::Folding(Box::new(digest));
                    }
                    let AggregateState::Folding(digest) = state else {
                        return Err(state_failure());
                    };
                    digest.push_number(numbers[row]);
                }
            }
            Holistic(holistic) if self.reduces_bits(input.logical_type()) => {
                let u = input.to_unified(count);
                let all_valid = u.validity.all_valid();
                macro_rules! reduce {
                    ($t:ty) => {{
                        let data = u.data::<$t>();
                        for &(row, group) in rows {
                            let index = u.sel.get(row);
                            if !all_valid && !u.validity.is_valid(index) {
                                continue;
                            }
                            let value = data[index] as i128;
                            match &mut states[group] {
                                AggregateState::Integer { sum: bits, .. } => {
                                    *bits = reduce_bits(holistic, *bits, value);
                                }
                                // (a group before its first value)
                                state => match state {
                                    AggregateState::Rows(rows) if rows.is_empty() => {
                                        *state = AggregateState::Integer {
                                            sum: value,
                                            count: 1,
                                        };
                                    }
                                    _ => return Err(state_failure()),
                                },
                            }
                        }
                    }};
                }
                match input.physical_type() {
                    PhysicalType::Bool => reduce!(bool),
                    PhysicalType::Int8 => reduce!(i8),
                    PhysicalType::Int16 => reduce!(i16),
                    PhysicalType::Int32 => reduce!(i32),
                    PhysicalType::Int64 => reduce!(i64),
                    PhysicalType::Int128 => reduce!(i128),
                    PhysicalType::UInt8 => reduce!(u8),
                    PhysicalType::UInt16 => reduce!(u16),
                    PhysicalType::UInt32 => reduce!(u32),
                    PhysicalType::UInt64 => reduce!(u64),
                    PhysicalType::UInt128 => reduce!(u128),
                    _ => return Err(state_failure()),
                }
            }
            Holistic(holistic) if self.folds_numbers(input.logical_type()) => {
                // of arguments that do not lie as they are, only the rows asked for are made so (as in `keep_rows`)
                if input.logical_type().id() == LogicalTypeId::Struct
                    && input.vector_type() != VectorType::Flat
                    && rows.len() < count
                {
                    let mut taken = input.clone();
                    let of = rows.iter().map(|&(row, _)| row as u32).collect();
                    taken.slice(&SelectionVector::from_vec(of), rows.len());
                    taken.flatten(rows.len());
                    let rows: Vec<(usize, usize)> = rows.iter().map(|&(_, group)| group).enumerate().collect();
                    return self.update_keyed(Some(&taken), rows.len(), &rows, states, None);
                }
                let mut constants = None;
                let whole = input.to_unified(count);
                let whole_valid = whole.validity.all_valid();
                if input.logical_type().id() != LogicalTypeId::Struct {
                    let data = whole.data::<f64>();
                    for &(row, group) in rows {
                        let index = whole.sel.get(row);
                        if whole_valid || whole.validity.is_valid(index) {
                            numbers_of(holistic, &mut states[group], &mut constants)?.add_number(data[index]);
                        }
                    }
                    return Ok(());
                }
                let arguments = packed_arguments(input, count);
                let [ys, xs] = arguments.as_slice() else {
                    return Err(state_failure());
                };
                let (ys, xs) = (ys.to_unified(count), xs.to_unified(count));
                let (y_data, x_data) = (ys.data::<f64>(), xs.data::<f64>());
                let all_valid = whole_valid && ys.validity.all_valid() && xs.validity.all_valid();
                for &(row, group) in rows {
                    if all_valid || (whole.is_valid(row) && ys.is_valid(row) && xs.is_valid(row)) {
                        let (y, x) = (y_data[ys.sel.get(row)], x_data[xs.sel.get(row)]);
                        numbers_of(holistic, &mut states[group], &mut constants)?.add_pair(y, x);
                    }
                }
            }
            Holistic(super::holistic::Holistic::ApproxCountDistinct) => {
                let mut hashes = pintaildb_common::hash::hash_vector(input, count)?;
                hashes.flatten(count);
                let hashes = hashes.data::<u64>();
                let valid = input.to_unified(count);
                let all_valid = valid.validity.all_valid();
                let constants = std::cell::OnceCell::new();
                // (rows, which this never keeps, stay as they are, and fail below rather than not count)
                let start = |state: &mut AggregateState| {
                    if let AggregateState::Rows(rows) = state
                        && rows.is_empty()
                    {
                        let constants = constants.get_or_init(Arc::default);
                        let sketch = super::holistic_states::Folding::sketch(Arc::clone(constants));
                        *state = AggregateState::Folding(Box::new(sketch));
                    }
                };
                if let [state] = states {
                    start(state);
                    let AggregateState::Folding(sketch) = state else {
                        return Err(state_failure());
                    };
                    let taken = rows.iter().map(|&(row, _)| row);
                    match all_valid {
                        true => sketch.push_hashes(taken.map(|row| hashes[row])),
                        false => sketch.push_hashes(taken.filter(|&row| valid.is_valid(row)).map(|row| hashes[row])),
                    }
                    return Ok(());
                }
                for &(row, group) in rows {
                    if !all_valid && !valid.is_valid(row) {
                        continue;
                    }
                    let state = &mut states[group];
                    start(state);
                    let AggregateState::Folding(sketch) = state else {
                        return Err(state_failure());
                    };
                    sketch.push_hashes([hashes[row]]);
                }
            }
            Holistic(super::holistic::Holistic::ApproxTopK) if self.export.is_none() => {
                let arguments = packed_arguments(input, count);
                let [values, top] = arguments.as_slice() else {
                    return Err(state_failure());
                };
                let keys = value_key_buffer(values, count)?;
                let valid = values.to_unified(count);
                for &(row, group) in rows {
                    if !valid.is_valid(row) {
                        continue;
                    }
                    let state = &mut states[group];
                    if let AggregateState::Rows(_) = state {
                        *state = AggregateState::Counted(Box::new(CountedValues::new(top.get_value(row))));
                    }
                    let AggregateState::Counted(counted) = state else {
                        return Err(state_failure());
                    };
                    counted.add(&keys[row], 1, || values.get_value(row));
                }
            }
            Holistic(holistic) => {
                let fold_rows = match self.kept_form(input.logical_type()) {
                    Some(KeptForm::Folded) => super::holistic_states::fold_rows(holistic, states.len()),
                    _ => usize::MAX,
                };
                for &(row, group) in rows {
                    let state = &mut states[group];
                    let kept = match state {
                        AggregateState::Rows(kept) => kept,
                        AggregateState::Folding(folding) => {
                            folding.push(input.get_value(row), fold_rows)?;
                            continue;
                        }
                        _ => unreachable!("a holistic state"),
                    };
                    kept.push(input.get_value(row));
                    if kept.len() >= fold_rows {
                        let kept = std::mem::take(kept);
                        *state = if reduces(holistic) {
                            AggregateState::Rows(vec![super::holistic::finish(holistic, &kept, input.logical_type())?])
                        } else {
                            AggregateState::Folding(Box::new(super::holistic_states::Folding::new(holistic, kept)?))
                        };
                    }
                }
            }
            CountStar => unreachable!("count_star takes no argument"),
            Count => {
                let u = input.to_unified(count);
                for &(row, group) in rows {
                    if u.is_valid(row)
                        && let AggregateState::Count(n) = &mut states[group]
                    {
                        *n += 1;
                    }
                }
            }
            SumNoOverflow | SumDecimal | SumInteger | AvgInteger | AvgDecimal => {
                self.update_sums(input, count, rows, states)?;
            }
            List => {
                for &(row, group) in rows {
                    let AggregateState::List(state) = &mut states[group] else {
                        unreachable!("a list state");
                    };
                    state.get_or_insert_with(Vec::new).push(input.get_value(row));
                }
            }
            SumBignum => {
                for &(row, group) in rows {
                    let value = input.get_value(row);
                    if value.is_null() {
                        continue;
                    }
                    let AggregateState::Value(state) = &mut states[group] else {
                        unreachable!("a value state");
                    };
                    *state = Some(Box::new(match state.take() {
                        Some(sum) => add_bignums(&sum, &value)?,
                        None => value,
                    }));
                }
            }
            SumDouble | AvgDouble => add_doubles(input, count, rows, states),
            // of few groups, the strings of a chunk are compared as they are, and only the one that is a group's
            // new least or greatest gets its key
            Min | Max
                if keys.is_none()
                    && input.logical_type().id() == LogicalTypeId::Varchar
                    && states.len() <= LOCAL_SUM_GROUPS
                    && rows.len() >= states.len() =>
            {
                self.update_extreme_strings(input, count, rows, states)?;
            }
            // so are numbers, dates and times, whose keys order as their values do
            Min | Max
                if keys.is_none()
                    && ordered_as_stored(input.logical_type())
                    && states.len() <= LOCAL_SUM_GROUPS
                    && rows.len() >= states.len() =>
            {
                match input.logical_type().physical_type() {
                    PhysicalType::Int8 => self.update_extreme_native::<i8>(input, count, rows, states)?,
                    PhysicalType::Int16 => self.update_extreme_native::<i16>(input, count, rows, states)?,
                    PhysicalType::Int32 => self.update_extreme_native::<i32>(input, count, rows, states)?,
                    PhysicalType::Int64 => self.update_extreme_native::<i64>(input, count, rows, states)?,
                    PhysicalType::Int128 => self.update_extreme_native::<i128>(input, count, rows, states)?,
                    PhysicalType::UInt8 => self.update_extreme_native::<u8>(input, count, rows, states)?,
                    PhysicalType::UInt16 => self.update_extreme_native::<u16>(input, count, rows, states)?,
                    PhysicalType::UInt32 => self.update_extreme_native::<u32>(input, count, rows, states)?,
                    PhysicalType::UInt64 => self.update_extreme_native::<u64>(input, count, rows, states)?,
                    PhysicalType::UInt128 => self.update_extreme_native::<u128>(input, count, rows, states)?,
                    other => unreachable!("{other:?} is not ordered as stored"),
                }
            }
            // and floating point numbers, booleans and intervals, by the order of their keys
            Min | Max
                if keys.is_none()
                    && matches!(
                        input.logical_type().id(),
                        LogicalTypeId::Float | LogicalTypeId::Double | LogicalTypeId::Boolean | LogicalTypeId::Interval
                    )
                    && states.len() <= LOCAL_SUM_GROUPS
                    && rows.len() >= states.len() =>
            {
                match input.logical_type().physical_type() {
                    PhysicalType::Float => self.update_extreme_native::<f32>(input, count, rows, states)?,
                    PhysicalType::Double => self.update_extreme_native::<f64>(input, count, rows, states)?,
                    PhysicalType::Bool => self.update_extreme_native::<bool>(input, count, rows, states)?,
                    PhysicalType::Interval => {
                        self.update_extreme_native::<Interval>(input, count, rows, states)?;
                    }
                    other => unreachable!("{other:?} is not a float, a boolean or an interval"),
                }
            }
            Min | Max => {
                let u = input.to_unified(count);
                let mut take = |row: usize, group: usize, key: &[u8]| {
                    let AggregateState::Extreme(current) = &mut states[group] else {
                        unreachable!("a min/max state");
                    };
                    let better = current.as_ref().is_none_or(|extreme| {
                        if self.kind == Min {
                            key < extreme.0.as_slice()
                        } else {
                            key > extreme.0.as_slice()
                        }
                    });
                    match current {
                        _ if !better => {}
                        Some(extreme) => {
                            extreme.0.clear();
                            extreme.0.extend_from_slice(key);
                            extreme.1 = input.get_value(row);
                        }
                        None => *current = Some(Box::new((key.to_vec(), input.get_value(row)))),
                    }
                };
                let valid = rows.iter().filter(|&&(row, _)| u.is_valid(row));
                if let Some(keys) = keys {
                    valid.for_each(|&(row, group)| take(row, group, &keys[row]));
                } else {
                    // the rows of a constant have one key
                    let constant = input.vector_type() == VectorType::Constant;
                    let keys = value_key_buffer(input, if constant { count.min(1) } else { count })?;
                    valid.for_each(|&(row, group)| take(row, group, &keys[if constant { 0 } else { row }]));
                }
            }
            First | Last | AnyValue => {
                for (at, &(row, group)) in rows.iter().enumerate() {
                    let AggregateState::Value(current) = &mut states[group] else {
                        unreachable!("a value state");
                    };
                    let take = match self.kind {
                        First => current.is_none(),
                        // of rows of a group that follow each other, such as all rows without GROUP BY, only the last
                        Last => rows.get(at + 1).is_none_or(|&(_, next)| next != group),
                        // any_value skips NULLs
                        _ => current.as_ref().is_none_or(|value| value.is_null()),
                    };
                    if take {
                        *current = Some(Box::new(input.get_value(row)));
                    }
                }
            }
        }
        Ok(())
    }

    /// [`Self::update`] of `combine_aggr`, for the states [`added_states`] names: each is combined into its group's
    /// as it comes. `input` is the states, or a STRUCT of them and how often each counts. False, with `states`
    /// untouched, for the others, which are kept as values.
    fn add_states(
        &self,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<bool> {
        if self.export.is_some() {
            return Ok(false);
        }
        let ty = input.logical_type();
        if ty.aggregate_state_info().is_some() {
            if let Some(buffered) = BufferedStates::of(ty)? {
                let rows: Vec<_> = rows.iter().map(|&(row, group)| (row, group, 1)).collect();
                buffered.add(input, count, &rows, states)?;
                return Ok(true);
            }
            let Some(kind) = added_states(ty)? else {
                return Ok(false);
            };
            if let AggregateKind::Holistic(holistic) = kind
                && folds_states(holistic)
            {
                add_folded_states(holistic, input, count, rows, states)?;
                return Ok(true);
            }
            let Some((added, _)) = import_states_typed(kind, input, count) else {
                return Ok(false);
            };
            for &(row, group) in rows {
                add_state(kind, &mut states[group], &added[row])?;
            }
            return Ok(true);
        }
        if ty.id() != LogicalTypeId::Struct {
            return Ok(false);
        }
        let mut input = input.clone();
        input.flatten(count);
        let [values, times] = input.struct_children() else {
            return Ok(false);
        };
        if times.physical_type() != PhysicalType::Int64 {
            return Ok(false);
        }
        if let Some(buffered) = BufferedStates::of(values.logical_type())? {
            let times = times.to_unified(count);
            let repeats = times.data::<i64>();
            let mut taken = Vec::with_capacity(rows.len());
            for &(row, group) in rows {
                if !input.validity().is_valid(row) || !times.is_valid(row) {
                    continue;
                }
                let times = u64::try_from(repeats[times.sel.get(row)]).map_err(|_| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "combine_aggr multiplicity must be non-negative",
                    )
                })?;
                taken.push((row, group, times));
            }
            buffered.add(values, count, &taken, states)?;
            return Ok(true);
        }
        let Some(kind) = added_states(values.logical_type())? else {
            return Ok(false);
        };
        if let AggregateKind::Holistic(holistic) = kind
            && folds_states(holistic)
        {
            return self.add_repeated_states(holistic, &input, count, rows, states);
        }
        let Some((added, nulls)) = import_states_typed(kind, values, count) else {
            return Ok(false);
        };
        let mut is_null = vec![false; count];
        nulls.into_iter().for_each(|row| is_null[row] = true);
        let times = times.to_unified(count);
        let repeats = times.data::<i64>();
        for &(row, group) in rows {
            let at = times.sel.get(row);
            if !input.validity().is_valid(row) || !times.validity.is_valid(at) {
                continue;
            }
            match repeats[at] {
                n if n < 0 => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "combine_aggr multiplicity must be non-negative",
                    ));
                }
                0 => {}
                _ if is_null[row] => {}
                1 => add_state(kind, &mut states[group], &added[row])?,
                n => add_state(kind, &mut states[group], &repeat_numbers(kind, added[row].clone(), n)?)?,
            }
        }
        Ok(true)
    }

    /// [`Self::add_states`] of the states that [`folds_states`] names, each with how often it counts.
    fn add_repeated_states(
        &self,
        holistic: super::holistic::Holistic,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<bool> {
        let [values, times] = input.struct_children() else {
            return Ok(false);
        };
        let times = times.to_unified(count);
        let repeats = times.data::<i64>();
        let mut taken = Vec::with_capacity(rows.len());
        for &(row, group) in rows {
            let at = times.sel.get(row);
            if !input.validity().is_valid(row) || !times.validity.is_valid(at) || repeats[at] == 0 {
                continue;
            }
            if repeats[at] < 0 {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "combine_aggr multiplicity must be non-negative",
                ));
            }
            // (a sketch of rows seen twice is the sketch of the rows)
            if repeats[at] == 1 || holistic == super::holistic::Holistic::ApproxCountDistinct {
                taken.push((row, group));
                continue;
            }
            add_folded_states(holistic, values, count, &taken, states)?;
            taken.clear();
            let ty = values.logical_type();
            let state = repeat_state(&values.get_value(row), i128::from(repeats[at]), ty)?;
            add_folded_states(holistic, &Vector::constant(&state), 1, &[(0, group)], states)?;
        }
        add_folded_states(holistic, values, count, &taken, states)?;
        Ok(true)
    }

    /// [`Self::update`] of an `arg_min` or `arg_max`: each group keeps the row that decides its result
    /// ([`AggregateState::Best`]), found by the sort keys of the second arguments, made for the chunk at once; a row
    /// is copied out of the chunk only when it wins. False, with `states` untouched, for the other aggregates.
    fn update_best_rows(
        &self,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize)],
        states: &mut [AggregateState],
    ) -> Result<bool> {
        let Some((greatest, which)) = arg_extreme_of(self.kind) else {
            return Ok(false);
        };
        if input.logical_type().id() != LogicalTypeId::Struct {
            return Ok(false);
        }
        let mut input = input.clone();
        input.flatten(count);
        let [arg, by] = input.struct_children() else {
            return Ok(false);
        };
        let keys = value_key_buffer(by, count)?;
        let (arg, by) = (arg.to_unified(count), by.to_unified(count));
        // the row of the chunk that beats its group's state so far, and its key, by group: copied out once the chunk
        // is through, so that a group whose rows each win (rows in the order of the key) copies one, not each
        let mut winners: hashbrown::HashMap<usize, (usize, Option<&[u8]>)> = hashbrown::HashMap::new();
        for &(row, group) in rows {
            let keyed = by.validity.is_valid(by.sel.get(row));
            let counts = match which {
                ArgRows::Both => keyed && arg.validity.is_valid(arg.sel.get(row)),
                ArgRows::Keyed => keyed,
                ArgRows::KeyedElseFirst => true,
            };
            if !counts {
                continue;
            }
            let key = keyed.then(|| &keys[row]);
            if let Some((winner, have)) = winners.get_mut(&group) {
                if beats(key, *have, greatest) {
                    (*winner, *have) = (row, key);
                }
                continue;
            }
            match &mut states[group] {
                AggregateState::Rows(kept) if kept.is_empty() => {
                    winners.insert(group, (row, key));
                }
                AggregateState::Best(best) => {
                    if beats(key, best.0.as_deref(), greatest) {
                        winners.insert(group, (row, key));
                    }
                }
                // (a state read back keeps its rows; they come first)
                AggregateState::Rows(kept) => kept.push(input.get_value(row)),
                _ => unreachable!("the state of an arg_min or arg_max"),
            }
        }
        for (group, (row, key)) in winners {
            let state = &mut states[group];
            match state {
                AggregateState::Best(best) => {
                    let have = best.0.get_or_insert_with(Vec::new);
                    have.clear();
                    have.extend_from_slice(key.expect("a key beats"));
                    best.1 = input.get_value(row);
                }
                _ => *state = AggregateState::Best(Box::new((key.map(<[u8]>::to_vec), input.get_value(row)))),
            }
        }
        Ok(true)
    }

    /// [`finalize`](Self::finalize) of each of `states`, stored in `column` from its first row on. An exported
    /// state's layout is worked out once for all of them, rather than once for each state.
    pub fn finalize_into(
        &self,
        states: &[AggregateState],
        return_type: &LogicalType,
        input: Option<&LogicalType>,
        column: &mut Vector,
    ) -> Result<()> {
        if let Some(user) = &self.user
            && self.export.is_none()
        {
            return user.finalize(states, column);
        }
        if states.iter().any(AggregateState::is_listed) {
            copy_lists(states, column);
            return Ok(());
        }
        if self.export.is_some() && return_type.is_aggregate_state() {
            if export_states_typed(self.kind, states, column)? {
                return Ok(());
            }
            let layout = return_type.state_layout();
            for (row, state) in states.iter().enumerate() {
                column.set_value(row, &state_to_value_of(self.kind, state, return_type, &layout)?)?;
            }
            return Ok(());
        }
        if self.export.is_none()
            && self.kind == AggregateKind::Holistic(super::holistic::Holistic::CombineAggr)
            && let Some(kind) = added_states(return_type)?
        {
            // the states it added up, and the empty state of a group that had none
            let combined: std::borrow::Cow<[AggregateState]> =
                if states.iter().any(|state| matches!(state, AggregateState::Rows(_))) {
                    let filled = states.iter().map(|state| match state {
                        AggregateState::Rows(_) => kind.initial_state(),
                        state => state.clone(),
                    });
                    filled.collect()
                } else {
                    states.into()
                };
            if export_states_typed(kind, &combined, column)? {
                return Ok(());
            }
        }
        if self.export.is_none() && finalize_states_typed(self.kind, states, return_type, input, column)? {
            return Ok(());
        }
        for (row, state) in states.iter().enumerate() {
            column.set_value(row, &self.finalize(state, return_type, input)?)?;
        }
        Ok(())
    }

    /// `finalize`: the result of a state, of the bound `return_type`.
    pub fn finalize(
        &self,
        state: &AggregateState,
        return_type: &LogicalType,
        input: Option<&LogicalType>,
    ) -> Result<Value> {
        use AggregateKind::*;
        if let Some(user) = &self.user
            && self.export.is_none()
        {
            return user.finalize_one(state, return_type);
        }
        if state.is_listed() {
            let mut list = Vector::new(return_type.clone(), 1);
            copy_lists(std::slice::from_ref(state), &mut list);
            return Ok(list.get_value(0));
        }
        if self.export.is_some() {
            return write_state(self.kind, state, return_type);
        }
        let null = || Value::null(return_type.clone());
        Ok(match (self.kind, state) {
            (Holistic(kind), AggregateState::Rows(rows)) => finish(kind, rows, return_type)?,
            (Holistic(kind), AggregateState::Best(best)) => finish(kind, std::slice::from_ref(&best.1), return_type)?,
            (Holistic(super::holistic::Holistic::CombineAggr), AggregateState::Joined(joined)) => {
                Value::new(return_type.clone(), ValueData::Bytes(joined.text().to_vec()))?
            }
            // what `add_states` added up
            (Holistic(super::holistic::Holistic::CombineAggr), state) => {
                write_state(state_function(return_type)?.kind, state, return_type)?
            }
            (Holistic(kind), AggregateState::Integer { sum: bits, .. }) if reduces(kind) => {
                super::holistic::bits_value(*bits as u128, return_type)?
            }
            (Holistic(kind), AggregateState::Deviation(dev)) => dev.result(kind).map_or_else(null, Value::double),
            (Holistic(kind), AggregateState::Quantile(kept)) => {
                kept.clone().finish(kind, return_type, &super::ranks::alone)?
            }
            (Holistic(_), AggregateState::Joined(joined)) => {
                Value::varchar(String::from_utf8_lossy(joined.text()).into_owned())
            }
            (Holistic(_), AggregateState::Counted(counted)) => counted.finish(return_type)?,
            (Holistic(_), AggregateState::Folding(folding)) => folding.finish(return_type)?,
            (Holistic(kind), AggregateState::Exported(value)) => {
                super::holistic_states::finalize(kind, value, return_type, &[])?
            }
            (_, AggregateState::Count(n)) => Value::bigint(*n),
            (_, AggregateState::List(None)) => null(),
            (_, AggregateState::List(Some(values))) => {
                Value::new(return_type.clone(), ValueData::List(values.clone()))?
            }
            (_, AggregateState::Integer { count: 0, .. } | AggregateState::Double { count: 0, .. }) => null(),
            (SumInteger | SumNoOverflow, AggregateState::Integer { sum, .. }) => Value::hugeint(*sum),
            (SumDecimal, AggregateState::Integer { sum, .. }) => {
                let max_width = pintaildb_common::types::decimal::MAX_WIDTH;
                let (_, scale) = return_type.decimal_properties().expect("a DECIMAL result");
                if sum.unsigned_abs() >= 10u128.pow(max_width as u32) {
                    return Err(Error::new(
                        ErrorKind::OutOfRange,
                        format!("Overflow in SUM of DECIMAL: the result does not fit in DECIMAL({max_width})"),
                    ));
                }
                Value::decimal(*sum, max_width, scale)?
            }
            (AvgInteger, AggregateState::Integer { sum, count }) => Value::double(int_to_double(*sum) / *count as f64),
            (AvgDecimal, AggregateState::Integer { sum, count }) => {
                let (_, scale) = input.and_then(|t| t.decimal_properties()).expect("a DECIMAL argument");
                let divisor = *count as f64 * uhuge_to_double(10u128.pow(scale as u32));
                Value::double(int_to_double(*sum) / divisor)
            }
            (SumDouble, AggregateState::Double { sum, .. }) => Value::double(sum.value()),
            (AvgDouble, AggregateState::Double { sum, count }) => Value::double(sum.value() / *count as f64),
            (_, AggregateState::Extreme(Some(extreme))) => extreme.1.clone(),
            (_, AggregateState::Value(Some(value))) => Value::clone(value),
            (_, AggregateState::Extreme(None) | AggregateState::Value(None)) => null(),
            (kind, state) => unreachable!("{kind:?} with state {state:?}"),
        })
    }
}

#[cfg(test)]
mod tests {
    /// The counts of codes in 8-bit counters, emptied every 255 codes, are those of a count of each code, for runs
    /// of one code longer than 255 and codes of all 16 values.
    #[test]
    fn count_codes_counts_each_code() {
        let mut codes: Vec<u32> = (0..5000u32).map(|i| i.wrapping_mul(2_654_435_761) >> 28).collect();
        codes.extend(std::iter::repeat_n(3, 700));
        codes.extend(std::iter::repeat_n(15, 300));
        for len in [0, 1, 254, 255, 256, 511, codes.len()] {
            let codes = &codes[..len];
            let mut expected = [0u32; CODE_ENTRIES];
            for &code in codes {
                expected[code as usize] += 1;
            }
            assert_eq!(count_codes(codes), expected, "{len} codes");
        }
    }

    use super::*;

    /// The lengths of texts are added up for the aggregates that fold rows with them, not for `min`, `max` and others
    /// that keep none.
    #[test]
    fn only_folding_aggregates_need_the_lengths_of_texts() {
        use super::super::holistic::Holistic;
        let bytes = |kind: AggregateKind, input: LogicalType, text: &dyn Fn() -> usize| {
            let function = AggregateFunction {
                name: String::new(),
                arguments: vec![input.clone()],
                return_type: input.clone(),
                kind,
                export: None,
                user: None,
                proven_no_overflow: false,
            };
            function.folding_bytes(&input, 1, text)
        };
        for kind in [
            AggregateKind::Min,
            AggregateKind::Max,
            AggregateKind::First,
            AggregateKind::Count,
            AggregateKind::List,
        ] {
            let unasked = || -> usize { panic!("{kind:?} has no use for the lengths") };
            assert_eq!(bytes(kind, LogicalType::VARCHAR, &unasked), None);
        }
        let bits = || LogicalType::new(LogicalTypeId::Bit);
        let xor = |text: usize| bytes(AggregateKind::Holistic(Holistic::BitXor), bits(), &|| text).unwrap();
        assert_eq!(xor(100).0, xor(0).0 + 100);
    }

    /// Counts in a [`StateList`] combine as their states do: the groups new to the list take the counts they come
    /// with, a group seen again adds its count, and a gap before a group's id gets counts of 0.
    #[test]
    fn counts_absorb_as_states_combine() {
        let chunks = [(3, false)];
        // the groups 0 and 2 are new, 1 is too but comes after 2, 0 again
        let targets = [0, 2, 0];
        let sourced = || {
            vec![
                AggregateState::Count(4),
                AggregateState::Count(5),
                AggregateState::Count(6),
            ]
        };
        let mut counts = StateList::new(AggregateKind::CountStar);
        let mut placed = vec![false; 3];
        let mut source = StateList::new(AggregateKind::CountStar);
        sourced().into_iter().for_each(|state| source.push(state));
        counts
            .absorb(source, &chunks, &targets, 0, &mut placed, AggregateKind::CountStar)
            .unwrap();
        let mut states = StateList::States(Vec::new());
        let mut placed = vec![false; 3];
        states
            .absorb(
                StateList::States(sourced()),
                &chunks,
                &targets,
                0,
                &mut placed,
                AggregateKind::CountStar,
            )
            .unwrap();
        assert!(matches!(counts, StateList::Counts(_)));
        let got: Vec<i64> = counts
            .into_states()
            .into_iter()
            .map(|s| match s {
                AggregateState::Count(n) => n,
                other => panic!("{other:?}"),
            })
            .collect();
        let expected: Vec<i64> = states
            .into_states()
            .into_iter()
            .map(|s| match s {
                AggregateState::Count(n) => n,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(got, expected);
        assert_eq!(got, vec![10, 0, 5]);
    }

    /// Counts go to their partitions in order, and a count that would overflow fails as a state's combine does.
    #[test]
    fn counts_partition_and_overflow() {
        let mut counts = StateList::new(AggregateKind::Count);
        counts.resize(5, AggregateKind::Count);
        if let StateList::Counts(values) = &mut counts {
            values.copy_from_slice(&[1, 2, 3, 4, 5]);
        }
        let lists = counts.partition(|i| i % 2, &[3, 2]);
        let values: Vec<Vec<AggregateState>> = lists.into_iter().map(StateList::into_states).collect();
        assert!(matches!(
            values[0][..],
            [
                AggregateState::Count(1),
                AggregateState::Count(3),
                AggregateState::Count(5)
            ]
        ));
        assert!(matches!(
            values[1][..],
            [AggregateState::Count(2), AggregateState::Count(4)]
        ));
        let mut full = StateList::Counts(vec![i64::MAX]);
        assert!(
            full.combine_at(0, AggregateState::Count(1), AggregateKind::Count)
                .is_err()
        );
        // what has no way of its own for counts takes them as states
        full.states_mut();
        assert!(matches!(full, StateList::States(_)));
    }

    /// Texts kept of groups order as their bytes do and are written as they were, of every length around those whose
    /// bytes are kept in another way, differing at each place, with zero bytes too; a state of one takes 32 bytes.
    #[test]
    fn kept_texts_order_as_their_bytes() {
        assert_eq!(std::mem::size_of::<Option<ExtremeText>>(), 32);
        let mut texts: Vec<String> = Vec::new();
        for length in [0, 1, 4, 7, 8, 9, 12, 13, 29, 30, 31, 45] {
            let text = "m".repeat(length);
            for at in [0, 3, 7, 8, 12, 29, 30, 44] {
                if at < length {
                    texts.extend(["\0", "a", "z"].map(|other| format!("{}{other}{}", &text[..at], &text[at + 1..])));
                }
            }
            texts.extend([format!("{text}\0"), text]);
        }
        let kept: Vec<_> = texts
            .iter()
            .map(|text| Some(ExtremeText::new(text.as_bytes())))
            .collect();
        let mut column = Vector::new(LogicalType::VARCHAR, texts.len());
        ExtremeText::write(&mut column, &kept);
        let written = column.to_unified(texts.len());
        for (i, a) in texts.iter().enumerate() {
            assert_eq!(written.str_at(i), a.as_bytes());
            for (j, b) in texts.iter().enumerate() {
                let (x, y) = (kept[i].as_ref().unwrap(), kept[j].as_ref().unwrap());
                assert_eq!(x.beats(y, true), a < b, "{a:?} and {b:?}");
                assert_eq!(x.beats(y, false), a > b, "{a:?} and {b:?}");
                assert_eq!(x == y, a == b, "{a:?} and {b:?}");
                if x.head == y.head {
                    let order = y.order_after_head(a.as_bytes(), |_| unreachable!("no row"));
                    assert_eq!(order, a.cmp(b), "{a:?} and {b:?}");
                }
            }
        }
    }

    /// The least and greatest texts of groups, long ones too, whose first come in one chunk with others that take their
    /// place in it or later, are those of the groups' texts; those that stay share an allocation.
    #[test]
    fn long_texts_of_groups_are_the_extremes() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below) as usize
        };
        let of = |text: &str| Some(ExtremeText::new(text.as_bytes()));
        for (groups, count) in [(1, 300), (40, 300), (500, 300)] {
            for least in [true, false] {
                let mut values: Vec<Option<ExtremeText>> = vec![None; groups];
                let mut expected: Vec<Option<String>> = vec![None; groups];
                for _ in 0..4 {
                    // of few beginnings, so that many differ late, and of lengths on both sides of each limit
                    let texts: Vec<String> = (0..count)
                        .map(|_| {
                            let length = [3, 12, 29, 30, 31, 40, 40, 60, 256, 257, 400][random(11)];
                            let end = random(1000).to_string();
                            format!("{}{end}", ["m", "n"][random(2)].repeat(length - end.len().min(length)))
                        })
                        .collect();
                    let mut input = Vector::new(LogicalType::VARCHAR, count);
                    ExtremeText::write(&mut input, &texts.iter().map(|text| of(text)).collect::<Vec<_>>());
                    let mut rows = Vec::new();
                    for (row, text) in texts.iter().enumerate() {
                        if random(20) == 0 {
                            input.set_null(row, true);
                        }
                        let group = random(groups as u64);
                        rows.push((row, group));
                        let have = &mut expected[group];
                        let wins = |have: &String| if least { text < have } else { text > have };
                        if input.validity().is_valid(row) && have.as_ref().is_none_or(wins) {
                            *have = Some(text.clone());
                        }
                    }
                    ExtremeText::update(&input, count, rows.as_slice(), &mut values, least);
                    let right: Vec<_> = expected.iter().map(|text| text.as_deref().and_then(of)).collect();
                    assert!(values == right, "{groups} groups, least {least}");
                }
                let shared = values
                    .iter()
                    .flatten()
                    .filter(|text| matches!(text.rest, TextRest::Shared { .. }));
                let shared = shared.count();
                assert!(if groups == 1 {
                    shared == 0
                } else {
                    groups < 500 || shared > 0
                });
            }
        }
    }

    /// `min`s and `max`es kept as keys ([`StateList::Extremes`]) end as the states of the same rows do, of integers
    /// of each width, signed and not, dates and DECIMALs, with NULLs and few groups and many; they combine, are taken
    /// back from states, and are finalized as states are.
    #[test]
    fn listed_extremes_are_those_of_states() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let types = [
            LogicalType::TINYINT,
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::HUGEINT,
            LogicalType::UTINYINT,
            LogicalType::UBIGINT,
            LogicalType::UHUGEINT,
            LogicalType::DATE,
            LogicalType::decimal(9, 2),
            LogicalType::decimal(38, 2),
            LogicalType::FLOAT,
            LogicalType::DOUBLE,
            LogicalType::BOOLEAN,
            LogicalType::INTERVAL,
            LogicalType::VARCHAR,
        ];
        // those kept as values: equal ones that are not the same among them (-0.0 and 0.0, a month and 30 days), NaNs,
        // and texts that differ early, late, in their length only, and in a zero byte
        let value_of = |ty: &LogicalType, random: &mut dyn FnMut() -> u64| match ty.id() {
            LogicalTypeId::Float => {
                Value::float([0.0, -0.0, f32::NAN, 1.5, -7.25, f32::INFINITY][(random() % 6) as usize])
            }
            LogicalTypeId::Double => match random() % 5 {
                0 => Value::double([0.0, -0.0, f64::NAN, f64::NEG_INFINITY][(random() % 4) as usize]),
                _ => Value::double((random() % 2001) as f64 / 8.0 - 100.0),
            },
            LogicalTypeId::Boolean => Value::boolean(random() & 1 == 0),
            LogicalTypeId::Interval => Value::interval(Interval::new(
                (random() % 5) as i32 - 2,
                (random() % 90) as i32 - 45,
                (random() % 7) as i64 * 43_200_000_000 - 100_000_000_000,
            )),
            _ => {
                let start = [
                    "",
                    "a",
                    "abcd",
                    "abcdefgh",
                    "abcdefghijkl",
                    "a text past what is inlined ",
                    "a text that is longer than what a state keeps ",
                ][(random() % 7) as usize];
                let end = ["", "\0", "x", "\u{e9}", "zz"][(random() % 5) as usize];
                Value::varchar(format!("{start}{end}{}", ["", "1", "22"][(random() % 3) as usize]))
            }
        };
        let kept = |list: &StateList| matches!(list, StateList::Extremes(..) | StateList::Values(..));
        for ty in types {
            // numbers of the whole range, and of dates and DECIMALs a few days or cents either side of zero
            let small = matches!(ty.id(), LogicalTypeId::Date | LogicalTypeId::Decimal);
            for kind in [AggregateKind::Min, AggregateKind::Max] {
                let function = AggregateFunction {
                    name: "extreme".to_string(),
                    arguments: vec![ty.clone()],
                    return_type: ty.clone(),
                    kind,
                    export: None,
                    user: None,
                    proven_no_overflow: false,
                };
                for groups in [1usize, 7, 3000] {
                    let fresh = || {
                        let mut list = StateList::for_function(&function, Some(&ty), &ty, 0);
                        list.resize(groups, kind);
                        list
                    };
                    let (mut listed, mut other) = (fresh(), fresh());
                    assert!(kept(&listed), "{ty} kept as states");
                    let mut states = StateList::States(vec![kind.initial_state(); groups]);
                    let mut other_states = states.clone();
                    for chunk in 0..6 {
                        let count = STANDARD_VECTOR_SIZE - (random() % 3) as usize * 700;
                        let mut input = Vector::new(ty.clone(), count);
                        by_extreme_type!(ty.physical_type(), T => {
                            let data = input.data_mut::<T>();
                            for value in data.iter_mut().take(count) {
                                let key = if small {
                                    (((random() % 2001) as i128 - 1000) as u128) ^ (1 << 127)
                                } else {
                                    (u128::from(random()) << 64) | u128::from(random())
                                };
                                *value = T::of_key(key);
                            }
                        }, for row in 0..count {
                            input.set_value(row, &value_of(&ty, &mut random)).unwrap();
                        });
                        for row in 0..count {
                            if random() % 9 == 0 {
                                input.set_null(row, true);
                            }
                        }
                        let ids: Vec<usize> = (0..count).map(|_| (random() % groups as u64) as usize).collect();
                        let (into, into_states) = if chunk % 2 == 0 {
                            (&mut listed, &mut states)
                        } else {
                            (&mut other, &mut other_states)
                        };
                        assert!(function.update_list_each(Some(&input), count, &ids, into).unwrap());
                        let rows: Vec<(usize, usize)> = ids.iter().copied().enumerate().collect();
                        function.update_list(Some(&input), count, &rows, into_states).unwrap();
                    }
                    let describe = |list: &StateList| format!("{:?}", list.clone().into_states());
                    assert_eq!(describe(&listed), describe(&states), "{ty} {kind:?}, {groups} groups");
                    // taken back from their states, they are the same keys
                    let mut back = fresh();
                    back.clear();
                    for state in listed.clone().into_states() {
                        back.push(state);
                    }
                    assert!(kept(&back), "{ty} taken back as states");
                    assert_eq!(describe(&back), describe(&listed));
                    // combined, as states are
                    let which: Vec<bool> = (0..groups).map(|group| group % 3 != 1).collect();
                    listed.combine_each(other.clone(), kind, &which).unwrap();
                    states.combine_each(other_states, kind, &which).unwrap();
                    assert!(kept(&listed));
                    assert_eq!(describe(&listed), describe(&states), "{ty} {kind:?} combined");
                    for group in 0..groups.min(5) {
                        let state = other.states_of(group..group + 1)[0].clone();
                        listed.combine_at(group, state.clone(), kind).unwrap();
                        states.combine_at(group, state, kind).unwrap();
                    }
                    assert_eq!(describe(&listed), describe(&states), "{ty} {kind:?} combined at");
                    // and finalized as states are
                    let finalized = |list: &StateList| {
                        let mut column = Vector::new(ty.clone(), groups);
                        function
                            .finalize_list_into(list, 0..groups, &ty, Some(&ty), &mut column)
                            .unwrap();
                        (0..groups)
                            .map(|row| format!("{:?}", column.get_value(row)))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(finalized(&listed), finalized(&states), "{ty} {kind:?} finalized");
                }
            }
        }
    }

    /// Sums and averages are written from the lists that keep them as they are as from the same states.
    #[test]
    fn listed_sums_are_finalized_as_states_are() {
        use AggregateKind::*;
        let decimal = LogicalType::decimal(18, 2);
        let huge = LogicalType::decimal(pintaildb_common::types::decimal::MAX_WIDTH, 2);
        // a group of no rows among them, which is NULL
        let count = |group: usize| (group % 5) as u64;
        let sum = |group: usize| {
            if group.is_multiple_of(5) {
                0
            } else {
                group as i64 * 7919 - 9_000_000
            }
        };
        let groups = 3000;
        let narrow: Vec<IntegerSum<i64>> = (0..groups)
            .map(|group| IntegerSum {
                sum: sum(group),
                count: count(group),
            })
            .collect();
        let wide: Vec<IntegerSum> = (0..groups)
            .map(|group| IntegerSum {
                sum: i128::from(sum(group)) << 40,
                count: count(group),
            })
            .collect();
        let double: Vec<DoubleSum> = (0..groups)
            .map(|group| DoubleSum {
                sum: ExactSum::of(sum(group) as f64 / 3.0),
                count: count(group),
            })
            .collect();
        let integers = [
            (SumInteger, LogicalType::BIGINT, LogicalType::HUGEINT),
            (SumNoOverflow, LogicalType::BIGINT, LogicalType::HUGEINT),
            (AvgInteger, LogicalType::BIGINT, LogicalType::DOUBLE),
            (SumDecimal, decimal.clone(), huge.clone()),
            (AvgDecimal, decimal.clone(), LogicalType::DOUBLE),
        ];
        let doubles = [SumDouble, AvgDouble].map(|kind| (kind, LogicalType::DOUBLE, LogicalType::DOUBLE));
        let cases = integers
            .iter()
            .flat_map(|case| {
                [
                    (case, StateList::NarrowSums(narrow.clone())),
                    (case, StateList::IntegerSums(wide.clone())),
                ]
            })
            .chain(doubles.iter().map(|case| (case, StateList::DoubleSums(double.clone()))));
        let finalized = |kind: AggregateKind, list: &StateList, input: &LogicalType, ty: &LogicalType| {
            let function = AggregateFunction {
                name: "sum".to_string(),
                arguments: vec![input.clone()],
                return_type: ty.clone(),
                kind,
                export: None,
                user: None,
                proven_no_overflow: false,
            };
            let range = 100..100 + STANDARD_VECTOR_SIZE;
            let mut column = Vector::new(ty.clone(), range.len());
            function.finalize_list_into(list, range.clone(), ty, Some(input), &mut column)?;
            Ok::<_, Error>((0..range.len()).map(|row| column.get_value(row)).collect::<Vec<_>>())
        };
        for ((kind, input, ty), list) in cases {
            let states = StateList::States(list.clone().into_states());
            let listed = finalized(*kind, &list, input, ty).unwrap();
            assert_eq!(
                listed,
                finalized(*kind, &states, input, ty).unwrap(),
                "{kind:?} of {input}"
            );
            assert!(listed[0].is_null() && !listed[1].is_null(), "{kind:?} of {input}");
        }
        // a sum that its type can't have is the same error
        let list = StateList::IntegerSums(vec![
            IntegerSum {
                sum: i128::MAX,
                count: 1
            };
            groups
        ]);
        let states = StateList::States(list.clone().into_states());
        let [listed, states] = [list, states].map(|list| finalized(SumDecimal, &list, &decimal, &huge).unwrap_err());
        assert_eq!(listed.to_string(), states.to_string());
    }

    /// States read where they are, by id, are absorbed as a list of them in that order is: into new groups, groups
    /// there are, and both, and into a list of another form.
    #[test]
    fn states_absorbed_in_place() {
        let sums = |n: i128| {
            (0..n).map(|i| IntegerSum {
                sum: i * 7,
                count: i as u64,
            })
        };
        let narrow = |n: i64| {
            (0..n).map(|i| IntegerSum {
                sum: i * 3,
                count: i as u64,
            })
        };
        let doubles = |n: u64| {
            (0..n).map(|i| DoubleSum {
                sum: ExactSum::of(i as f64),
                count: i,
            })
        };
        for (kind, source, merged) in [
            (
                AggregateKind::Count,
                StateList::Counts((0..50).collect()),
                StateList::Counts(vec![100; 4]),
            ),
            (
                AggregateKind::SumInteger,
                StateList::IntegerSums(sums(50).collect()),
                StateList::IntegerSums(sums(4).collect()),
            ),
            (
                AggregateKind::SumInteger,
                StateList::NarrowSums(narrow(50).collect()),
                StateList::NarrowSums(narrow(4).collect()),
            ),
            (
                AggregateKind::SumDouble,
                StateList::DoubleSums(doubles(50).collect()),
                StateList::DoubleSums(doubles(4).collect()),
            ),
            (
                AggregateKind::SumInteger,
                StateList::IntegerSums(sums(50).collect()),
                StateList::States(sums(4).map(|sum| sum.state()).collect()),
            ),
        ] {
            assert!(source.reads_in_place());
            // three new groups in a run, then one there was, a new one, one just made and the first
            let (ids, chunks, targets) = (
                [40, 3, 17, 8, 0, 49, 21],
                [(3, true), (4, false)],
                [4, 5, 6, 1, 7, 5, 0],
            );
            let (mut read, mut taken) = (merged.clone(), merged);
            read.absorb_selected_in_order(&source, &ids, &chunks, &targets, kind)
                .unwrap();
            taken
                .absorb_in_order(source.select(&ids), &chunks, &targets, kind)
                .unwrap();
            assert_eq!(read.len(), 8);
            assert_eq!(format!("{read:?}"), format!("{taken:?}"));
        }
        assert!(!StateList::States(Vec::new()).reads_in_place());
        // values of their own type may be texts with bytes of their own: not read in place, but picked by id all the same
        let values = StateList::Values(
            ValueList::Doubles((0..50).map(|i| (i % 7 != 0).then_some(f64::from(i))).collect()),
            ExtremeOf {
                ty: LogicalType::DOUBLE,
                least: true,
            },
        );
        assert!(!values.reads_in_place());
        let StateList::Values(ValueList::Doubles(picked), _) = values.select(&[40, 7, 3, 40]) else {
            panic!("a list of the same kind");
        };
        assert_eq!(picked, [Some(40.0), None, Some(3.0), Some(40.0)]);
    }

    /// `arg_min`s and `arg_max`es (and their variants that take NULLs) kept as keys ([`StateList::Bests`]) end as the
    /// states of the same rows do, ties and NULLs of either argument included; they combine, are taken back from
    /// states, and are finalized as states are.
    #[test]
    fn listed_bests_are_those_of_states() {
        use super::super::holistic::Holistic;
        let mut seed = 0x51af_d7ed_558c_cd27_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let row = LogicalType::struct_type(vec![
            ("s".to_string(), LogicalType::VARCHAR),
            ("d".to_string(), LogicalType::DOUBLE),
            ("b".to_string(), LogicalType::BOOLEAN),
            ("i".to_string(), LogicalType::INTERVAL),
            ("n".to_string(), LogicalType::INTEGER),
        ]);
        let pairs = [
            (LogicalType::BIGINT, LogicalType::decimal(15, 2)),
            (LogicalType::INTEGER, LogicalType::DATE),
            (LogicalType::decimal(38, 2), LogicalType::UTINYINT),
            (LogicalType::HUGEINT, LogicalType::BIGINT),
            (LogicalType::VARCHAR, LogicalType::BIGINT),
            (LogicalType::BLOB, LogicalType::DATE),
            // a STRUCT kept as bytes, and a BLOB key: the sort key of an ORDER BY of several
            (row.clone(), LogicalType::BIGINT),
            (LogicalType::BIGINT, LogicalType::BLOB),
            (LogicalType::VARCHAR, LogicalType::BLOB),
            // values that a key is not made of, kept as their bits
            (LogicalType::DOUBLE, LogicalType::BLOB),
            (LogicalType::DOUBLE, LogicalType::INTEGER),
            (LogicalType::BOOLEAN, LogicalType::BLOB),
            (LogicalType::INTERVAL, LogicalType::BIGINT),
            (row, LogicalType::BLOB),
        ];
        let kinds = [
            Holistic::ArgMin,
            Holistic::ArgMax,
            Holistic::ArgMinNull,
            Holistic::ArgMaxNull,
            Holistic::ArgMinNullsLast,
            Holistic::ArgMaxNullsLast,
        ];
        for (arg, by) in pairs {
            let input_type =
                LogicalType::struct_type(vec![("a0".to_string(), arg.clone()), ("a1".to_string(), by.clone())]);
            for kind in kinds.map(AggregateKind::Holistic) {
                let function = AggregateFunction {
                    name: "arg_extreme".to_string(),
                    arguments: vec![arg.clone(), by.clone()],
                    return_type: arg.clone(),
                    kind,
                    export: None,
                    user: None,
                    proven_no_overflow: false,
                };
                for groups in [1usize, 7, 3000] {
                    let fresh = || {
                        let mut list = StateList::for_function(&function, Some(&input_type), &arg, 0);
                        list.resize(groups, kind);
                        list
                    };
                    let (mut listed, mut other) = (fresh(), fresh());
                    let typed = |list: &StateList| matches!(list, StateList::Bests(..));
                    assert!(typed(&listed), "{arg}, {by} kept as states");
                    let mut states = StateList::States(vec![kind.initial_state(); groups]);
                    let mut other_states = states.clone();
                    for chunk in 0..6 {
                        let count = STANDARD_VECTOR_SIZE - (random() % 3) as usize * 700;
                        // values a few either side of zero, so that keys tie
                        fn column(ty: &LogicalType, count: usize, random: &mut dyn FnMut() -> u64) -> Vector {
                            let mut out = Vector::new(ty.clone(), count);
                            match ty.physical_type() {
                                PhysicalType::Varchar => {
                                    // short (inlined) and long strings
                                    for row in 0..count {
                                        let n = random() % 41;
                                        let text = format!("{n:02}{}", "x".repeat((n % 4 * 7) as usize));
                                        out.set_str(row, text.as_bytes());
                                    }
                                }
                                PhysicalType::Struct => {
                                    let fields: Vec<Vector> = ty
                                        .struct_children()
                                        .iter()
                                        .map(|(_, field)| column(field, count, random))
                                        .collect();
                                    for (child, field) in out.struct_children_mut().iter_mut().zip(fields) {
                                        *child = field;
                                    }
                                }
                                PhysicalType::Double => {
                                    for value in out.data_mut::<f64>().iter_mut().take(count) {
                                        *value = (random() % 41) as f64 / 4.0 - 5.0;
                                    }
                                }
                                PhysicalType::Bool => {
                                    for value in out.data_mut::<bool>().iter_mut().take(count) {
                                        *value = random().is_multiple_of(2);
                                    }
                                }
                                PhysicalType::Interval => {
                                    for value in out.data_mut::<Interval>().iter_mut().take(count) {
                                        let n = (random() % 41) as i32 - 20;
                                        *value = Interval {
                                            months: n,
                                            days: -n,
                                            micros: i64::from(n) << 40,
                                        };
                                    }
                                }
                                // values a few either side of zero, so that keys tie
                                _ => by_extreme_type!(ty.physical_type(), T => {
                                    let data = out.data_mut::<T>();
                                    for value in data.iter_mut().take(count) {
                                        *value = T::of_key((((random() % 41) as i128 - 20) as u128) ^ (1 << 127));
                                    }
                                }, unreachable!()),
                            }
                            for row in 0..count {
                                if random().is_multiple_of(7) {
                                    out.set_null(row, true);
                                }
                            }
                            out
                        }
                        let mut input = Vector::new(input_type.clone(), count);
                        let (a, b) = (column(&arg, count, &mut random), column(&by, count, &mut random));
                        let children = input.struct_children_mut();
                        children[0] = a;
                        children[1] = b;
                        let ids: Vec<usize> = (0..count).map(|_| (random() % groups as u64) as usize).collect();
                        let (into, into_states) = if chunk % 2 == 0 {
                            (&mut listed, &mut states)
                        } else {
                            (&mut other, &mut other_states)
                        };
                        assert!(function.update_list_each(Some(&input), count, &ids, into).unwrap());
                        let rows: Vec<(usize, usize)> = ids.iter().copied().enumerate().collect();
                        function.update_list(Some(&input), count, &rows, into_states).unwrap();
                    }
                    let describe = |list: &StateList| format!("{:?}", list.clone().into_states());
                    assert_eq!(
                        describe(&listed),
                        describe(&states),
                        "{arg}, {by} {kind:?}, {groups} groups"
                    );
                    let mut back = fresh();
                    back.clear();
                    for state in listed.clone().into_states() {
                        back.push(state);
                    }
                    assert!(typed(&back), "{arg}, {by} taken back as states");
                    assert_eq!(describe(&back), describe(&listed));
                    let which: Vec<bool> = (0..groups).map(|group| group % 3 != 1).collect();
                    listed.combine_each(other.clone(), kind, &which).unwrap();
                    states.combine_each(other_states, kind, &which).unwrap();
                    assert!(typed(&listed));
                    assert_eq!(describe(&listed), describe(&states), "{arg}, {by} {kind:?} combined");
                    for group in 0..groups.min(5) {
                        let state = other.states_of(group..group + 1)[0].clone();
                        listed.combine_at(group, state.clone(), kind).unwrap();
                        states.combine_at(group, state, kind).unwrap();
                    }
                    assert!(typed(&listed));
                    assert_eq!(describe(&listed), describe(&states), "{arg}, {by} {kind:?} combined at");
                    // absorbed in order, the groups of `other` reversed, as a merge of parts does, and kept typed
                    let targets: Vec<usize> = (0..groups).rev().collect();
                    let other_as_states = StateList::States(other.clone().into_states());
                    listed
                        .absorb_in_order(other.clone(), &[(groups, false)], &targets, kind)
                        .unwrap();
                    states
                        .absorb_in_order(other_as_states, &[(groups, false)], &targets, kind)
                        .unwrap();
                    assert!(typed(&listed), "{arg}, {by} {kind:?} absorbed as states");
                    assert_eq!(describe(&listed), describe(&states), "{arg}, {by} {kind:?} absorbed");
                    let finalized = |list: &StateList| {
                        let mut column = Vector::new(arg.clone(), groups);
                        function
                            .finalize_list_into(list, 0..groups, &arg, Some(&input_type), &mut column)
                            .unwrap();
                        (0..groups).map(|row| column.get_value(row)).collect::<Vec<_>>()
                    };
                    assert_eq!(finalized(&listed), finalized(&states), "{arg}, {by} {kind:?} finalized");
                }
            }
        }
    }

    /// Counts and sums kept as they are ([`StateList::update_list_each`]) end as the states of the same rows do, with
    /// NULLs, few groups and many, sums proven to fit and not, and the error of a sum past `int64_t`; and they combine
    /// as states do.
    #[test]
    fn listed_sums_are_those_of_states() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let cases = [
            (AggregateKind::SumNoOverflow, LogicalType::BIGINT, true),
            (AggregateKind::SumNoOverflow, LogicalType::BIGINT, false),
            (AggregateKind::SumInteger, LogicalType::BIGINT, false),
            (AggregateKind::AvgInteger, LogicalType::INTEGER, false),
            (AggregateKind::SumDouble, LogicalType::DOUBLE, false),
            (AggregateKind::AvgDouble, LogicalType::DOUBLE, false),
            (AggregateKind::CountStar, LogicalType::BIGINT, false),
            (AggregateKind::Count, LogicalType::DOUBLE, false),
        ];
        for (kind, argument, proven) in cases {
            let function = AggregateFunction {
                name: "listed".to_string(),
                arguments: vec![argument.clone()],
                return_type: LogicalType::DOUBLE,
                kind,
                export: None,
                user: None,
                proven_no_overflow: proven,
            };
            for groups in [1usize, 7, 1000, 3000] {
                let mut listed = StateList::new(kind);
                listed.resize(groups, kind);
                let mut states = StateList::States(vec![kind.initial_state(); groups]);
                for _ in 0..6 {
                    let count = STANDARD_VECTOR_SIZE - (random() % 3) as usize * 700;
                    let mut input = Vector::new(argument.clone(), count);
                    for row in 0..count {
                        let value = (random() % 2001) as i64 - 1000;
                        match argument.physical_type() {
                            PhysicalType::Int64 => input.data_mut::<i64>()[row] = value,
                            PhysicalType::Int32 => input.data_mut::<i32>()[row] = value as i32,
                            _ => input.data_mut::<f64>()[row] = value as f64 / 4.0,
                        }
                        if !proven && random() % 9 == 0 {
                            input.set_null(row, true);
                        }
                    }
                    let ids: Vec<usize> = (0..count).map(|_| (random() % groups as u64) as usize).collect();
                    let input = (kind != AggregateKind::CountStar).then_some(&input);
                    assert!(
                        function.update_list_each(input, count, &ids, &mut listed).unwrap(),
                        "{kind:?}"
                    );
                    let rows: Vec<(usize, usize)> = ids.iter().copied().enumerate().collect();
                    function.update_list(input, count, &rows, &mut states).unwrap();
                }
                assert!(!matches!(listed, StateList::States(_)), "{kind:?} kept as states");
                let (listed, states) = (listed.into_states(), states.into_states());
                assert_eq!(
                    format!("{listed:?}"),
                    format!("{states:?}"),
                    "{kind:?}, {groups} groups"
                );
            }
        }
        // a sum past `int64_t` fails as kept either way
        let function = AggregateFunction {
            name: "sum_no_overflow".to_string(),
            arguments: vec![LogicalType::BIGINT],
            return_type: LogicalType::BIGINT,
            kind: AggregateKind::SumNoOverflow,
            export: None,
            user: None,
            proven_no_overflow: false,
        };
        let mut input = Vector::new(LogicalType::BIGINT, 2);
        input.data_mut::<i64>()[..2].copy_from_slice(&[i64::MAX, 1]);
        let mut listed = StateList::new(AggregateKind::SumNoOverflow);
        listed.resize(1, AggregateKind::SumNoOverflow);
        assert!(
            function
                .update_list_each(Some(&input), 2, &[0, 0], &mut listed)
                .is_err()
        );
        let mut states = StateList::States(vec![AggregateKind::SumNoOverflow.initial_state()]);
        assert!(
            function
                .update_list(Some(&input), 2, &[(0, 0), (1, 0)], &mut states)
                .is_err()
        );
        // sums combine, split and absorb as states do
        let sums = |values: &[(i128, u64)]| {
            let mut list = StateList::new(AggregateKind::SumInteger);
            values
                .iter()
                .for_each(|&(sum, count)| list.push(AggregateState::Integer { sum, count }));
            list
        };
        let mut merged = sums(&[(1, 1), (2, 2)]);
        let mut as_states = StateList::States(merged.clone().into_states());
        let (chunks, targets) = ([(3, false)], [3, 0, 5]);
        let mut placed = vec![false; 4];
        merged
            .absorb(
                sums(&[(4, 1), (5, 1), (6, 1)]),
                &chunks,
                &targets,
                2,
                &mut placed,
                AggregateKind::SumInteger,
            )
            .unwrap();
        let mut placed = vec![false; 4];
        as_states
            .absorb(
                StateList::States(sums(&[(4, 1), (5, 1), (6, 1)]).into_states()),
                &chunks,
                &targets,
                2,
                &mut placed,
                AggregateKind::SumInteger,
            )
            .unwrap();
        assert!(matches!(merged, StateList::IntegerSums(_)));
        assert_eq!(
            format!("{:?}", merged.clone().into_states()),
            format!("{:?}", as_states.into_states())
        );
        let parts = merged.partition(|i| i % 2, &[3, 3]);
        assert!(matches!(parts[0], StateList::IntegerSums(_)));
        assert_eq!(
            format!("{:?}", parts[1].clone().into_states()),
            format!(
                "{:?}",
                [(2, 2), (4, 1), (6, 1)].map(|(sum, count)| AggregateState::Integer { sum, count })
            )
        );
        let mut full = sums(&[(i128::MAX, 1)]);
        assert!(
            full.combine_at(
                0,
                AggregateState::Integer { sum: 1, count: 1 },
                AggregateKind::SumInteger
            )
            .is_err()
        );
    }

    /// `min`/`max` of strings give their states the same key and value whether the rows are compared by their bytes
    /// or by the keys of all of them.
    #[test]
    fn string_extremes_by_bytes_are_those_by_keys() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let words = [
            "",
            "a",
            "ab",
            "b",
            "ba",
            "é",
            "zz",
            "a longer string than twelve bytes",
            "A",
            "\u{1}",
            "ab\u{0}",
            // of the same first four bytes, inlined or not, and differing only in trailing zeros
            "abcd",
            "abcd\u{0}",
            "abce",
            "abcdefghijkl",
            "abcdefghijk",
            "abcdefghijkl\u{0}",
            "abcdefghijkm",
            "ORD-00010",
            "ORD-0001",
            "ORD-00010000000000",
            "ORD-0001000000000\u{0}",
        ];
        for kind in [AggregateKind::Min, AggregateKind::Max] {
            let function = AggregateFunction {
                name: "extreme".to_string(),
                arguments: vec![LogicalType::VARCHAR],
                return_type: LogicalType::VARCHAR,
                kind,
                export: None,
                user: None,
                proven_no_overflow: false,
            };
            for groups in [1usize, 3, 7] {
                let mut by_bytes: Vec<AggregateState> = (0..groups).map(|_| kind.initial_state()).collect();
                let mut by_keys = by_bytes.clone();
                // several chunks, so that a state meets rows that do and do not take its place
                for _ in 0..40 {
                    let count = 1 + (random() % 64) as usize;
                    let mut input = Vector::new(LogicalType::VARCHAR, count);
                    for row in 0..count {
                        if random() % 5 == 0 {
                            input.set_null(row, true);
                        } else {
                            input.set_str(row, words[(random() % words.len() as u64) as usize].as_bytes());
                        }
                    }
                    let mut rows: Vec<(usize, usize)> = Vec::new();
                    for row in 0..count {
                        if random() % 4 != 0 {
                            rows.push((row, (random() % groups as u64) as usize));
                        }
                    }
                    let keys = value_key_buffer(&input, count).expect("keys");
                    function
                        .update_keyed(Some(&input), count, &rows, &mut by_bytes, None)
                        .expect("by bytes");
                    function
                        .update_keyed(Some(&input), count, &rows, &mut by_keys, Some(&keys))
                        .expect("by keys");
                    assert_eq!(
                        format!("{by_bytes:?}"),
                        format!("{by_keys:?}"),
                        "{kind:?}, {groups} groups"
                    );
                }
            }
        }
    }

    /// So do those of floating point numbers and booleans, compared by their values: a NaN is the greatest,
    /// -0.0 is 0.0, and of equal ones the first is kept.
    #[test]
    fn native_extremes_by_values_are_those_by_keys() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let doubles = [
            0.0,
            -0.0,
            1.5,
            -1.5,
            f64::NAN,
            -f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
        ];
        let types = [LogicalType::DOUBLE, LogicalType::FLOAT, LogicalType::BOOLEAN];
        for ty in types {
            let value = |pick: u64| match ty.id() {
                LogicalTypeId::Double => Value::double(doubles[pick as usize % doubles.len()]),
                LogicalTypeId::Float => Value::float(doubles[pick as usize % doubles.len()] as f32),
                _ => Value::boolean(pick.is_multiple_of(2)),
            };
            for kind in [AggregateKind::Min, AggregateKind::Max] {
                let function = AggregateFunction {
                    name: "extreme".to_string(),
                    arguments: vec![ty.clone()],
                    return_type: ty.clone(),
                    kind,
                    export: None,
                    user: None,
                    proven_no_overflow: false,
                };
                for groups in [1usize, 3] {
                    let mut by_values: Vec<AggregateState> = (0..groups).map(|_| kind.initial_state()).collect();
                    let mut by_keys = by_values.clone();
                    for _ in 0..40 {
                        let count = 1 + (random() % 64) as usize;
                        let mut input = Vector::new(ty.clone(), count);
                        for row in 0..count {
                            let pick = random();
                            if pick % 7 == 0 {
                                input.set_null(row, true);
                            } else {
                                input.set_value(row, &value(pick / 7)).expect("a value of the type");
                            }
                        }
                        let mut rows: Vec<(usize, usize)> = Vec::new();
                        for row in 0..count {
                            if random() % 4 != 0 {
                                rows.push((row, (random() % groups as u64) as usize));
                            }
                        }
                        let keys = value_key_buffer(&input, count).expect("keys");
                        function
                            .update_keyed(Some(&input), count, &rows, &mut by_values, None)
                            .expect("by values");
                        function
                            .update_keyed(Some(&input), count, &rows, &mut by_keys, Some(&keys))
                            .expect("by keys");
                        assert_eq!(
                            format!("{by_values:?}"),
                            format!("{by_keys:?}"),
                            "{ty:?} {kind:?}, {groups} groups"
                        );
                    }
                }
            }
        }
    }

    /// A sum of a vector with NULLs is that of a plain loop over the others, also where it passes 64 bits.
    #[test]
    fn sums_leave_out_what_is_stored_for_nulls() {
        for (values, nulls) in [(40, 3), (300, 1000), (2048, 7), (2048, 2), (2047, 1), (3000, 5)] {
            // small values, and ones of which a few pass 64 bits; the NULLs hold the largest of all
            for scale in [1, i64::MAX / 3] {
                let mut validity = ValidityMask::new(values);
                let data: Vec<i64> = (0..values)
                    .map(|row| {
                        if row % nulls == 0 || (row / 100) % 4 == 1 {
                            validity.set_invalid(row);
                            return i64::MAX;
                        }
                        (row as i64 % 7 - 2) / 2 * scale
                    })
                    .collect();
                let some = SelectionVector::from_vec((0..values as u32).filter(|row| row % 5 != 1).collect());
                let kept = (0..values).filter(|row| row % 5 != 1).count();
                for (sel, count) in [(SelectionVector::Identity, values), (some, kept)] {
                    let valid = || (0..count).map(|row| sel.get(row)).filter(|&at| validity.is_valid(at));
                    let expected = (valid().map(|at| i128::from(data[at])).sum(), valid().count() as u64);
                    assert_eq!(selected_sum_of_valid(&data, &sel, &validity, count), expected);
                }
            }
        }
    }

    /// `min` and `max` without groups take whole vectors, chunk after chunk: flat ones, those a filter picked rows of,
    /// with NULLs and without, as their rows one by one are taken by their keys.
    #[test]
    fn extremes_of_whole_vectors_are_those_by_keys() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let doubles = [0.0, -0.0, 1.5, -1.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
        let types = [
            LogicalType::INTEGER,
            LogicalType::BIGINT,
            LogicalType::DOUBLE,
            LogicalType::BOOLEAN,
        ];
        for ty in types {
            let value = |pick: u64| match ty.id() {
                LogicalTypeId::Integer => Value::integer((pick % 2001) as i32 - 1000),
                LogicalTypeId::BigInt => Value::bigint((pick % 5) as i64 - 2),
                LogicalTypeId::Double => Value::double(doubles[pick as usize % doubles.len()]),
                _ => Value::boolean(pick.is_multiple_of(2)),
            };
            for kind in [AggregateKind::Min, AggregateKind::Max] {
                let function = AggregateFunction {
                    name: "extreme".to_string(),
                    arguments: vec![ty.clone()],
                    return_type: ty.clone(),
                    kind,
                    export: None,
                    user: None,
                    proven_no_overflow: false,
                };
                let mut whole = kind.initial_state();
                let mut by_keys = [kind.initial_state()];
                for chunk in 0..60 {
                    let mut count = 1 + (random() % 300) as usize;
                    let mut input = Vector::new(ty.clone(), count);
                    for row in 0..count {
                        let pick = random();
                        // chunks without NULLs, with some spread or in blocks, and of NULLs only
                        if (chunk % 3 == 1 && pick.is_multiple_of(5))
                            || (chunk % 3 == 2 && row / 70 % 2 == 1)
                            || chunk == 20
                        {
                            input.set_null(row, true);
                        } else {
                            input.set_value(row, &value(pick / 5)).expect("a value of the type");
                        }
                    }
                    if chunk % 2 == 1 {
                        let kept: Vec<u32> = (0..count as u32).filter(|_| random() % 3 != 0).collect();
                        if kept.is_empty() {
                            continue;
                        }
                        count = kept.len();
                        input.slice(&SelectionVector::from_vec(kept), count);
                    }
                    let rows: Vec<(usize, usize)> = (0..count).map(|row| (row, 0)).collect();
                    let keys = value_key_buffer(&input, count).expect("keys");
                    let taken = function.update_all(Some(&input), count, &mut whole).expect("whole");
                    assert!(taken, "{ty:?}");
                    function
                        .update_keyed(Some(&input), count, &rows, &mut by_keys, Some(&keys))
                        .expect("by keys");
                    assert_eq!(
                        format!("{whole:?}"),
                        format!("{:?}", by_keys[0]),
                        "{ty:?} {kind:?}, chunk {chunk}"
                    );
                }
            }
        }
    }

    /// Groups given as bytes are clustered as the same groups given as indexes are: the same counts, and the same
    /// sums of each group's values, of few groups (laid out directly) and of more (sorted).
    #[test]
    fn groups_as_bytes_cluster_as_indexes_do() {
        let data: Vec<i64> = (0..2048).map(|i| (i * 37 % 1001) - 500).collect();
        for groups in [1, 3, 7, 16, 17, 100] {
            let bytes: Vec<u8> = (0..2048).map(|i| ((i * 13 + i / 7) % groups) as u8).collect();
            let indexes: Vec<usize> = bytes.iter().map(|&b| usize::from(b)).collect();
            for rows in [2048, 64, 5] {
                let from_bytes = ClusteredRows::of_bytes(&Arc::new(bytes[..rows].to_vec()), groups);
                let from_indexes = ClusteredRows::new(&indexes[..rows], groups);
                assert_eq!(
                    from_bytes.is_some(),
                    from_indexes.is_some(),
                    "{groups} groups of {rows} rows"
                );
                let (Some(a), Some(b)) = (from_bytes, from_indexes) else {
                    continue;
                };
                assert_eq!(a.counts, b.counts, "{groups} groups of {rows} rows");
                let sel = SelectionVector::Identity;
                assert_eq!(
                    a.sums(&data[..rows], &sel),
                    b.sums(&data[..rows], &sel),
                    "{groups} groups of {rows} rows"
                );
            }
        }
    }
}
