// Ported from the `STATE_TYPE`s, `Operation`s, `Combine`s and `Finalize`s of
// cpp-baseline/extension/core_functions/aggregate/distributive/{bool,product}.cpp,
// include/core_functions/aggregate/algebraic/{stddev,covar,corr}.hpp,
// include/core_functions/aggregate/sum_helpers.hpp and aggregate/algebraic/avg.cpp @ rust-port-baseline
//
//! The states C++ exports for aggregates pintail computes from their rows ([`Holistic`]). The rows
//! are folded into the state the way C++ updates it, one at a time and in order, so the exported
//! state is C++'s; a state read back is combined and finalized as C++ does.

use super::holistic::Holistic;
use super::top_k::TopK;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::{Error, ErrorKind, Result};
use std::sync::Arc;

fn failure() -> Error {
    Error::new(ErrorKind::InvalidInput, "Invalid aggregate state")
}

fn overflow() -> Error {
    Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine")
}

fn struct_of(fields: &[(&str, LogicalType)]) -> LogicalType {
    LogicalType::struct_type(fields.iter().map(|(n, t)| (n.to_string(), t.clone())).collect())
}

fn stddev_type() -> LogicalType {
    let d = LogicalType::DOUBLE;
    struct_of(&[("count", LogicalType::UBIGINT), ("mean", d.clone()), ("dsquared", d)])
}

fn covar_type() -> LogicalType {
    let d = LogicalType::DOUBLE;
    struct_of(&[
        ("count", LogicalType::UBIGINT),
        ("meanx", d.clone()),
        ("meany", d.clone()),
        ("co_moment", d),
    ])
}

fn corr_type() -> LogicalType {
    struct_of(&[
        ("cov_pop", covar_type()),
        ("dev_pop_x", stddev_type()),
        ("dev_pop_y", stddev_type()),
    ])
}

fn slope_type() -> LogicalType {
    struct_of(&[("cov_pop", covar_type()), ("var_pop", stddev_type())])
}

/// `GetStateType` of the aggregates below for arguments and a result of these types; `None` for the others.
pub fn layout(kind: Holistic, arguments: &[LogicalType], result: &LogicalType) -> Option<LogicalType> {
    use Holistic::*;
    let d = LogicalType::DOUBLE;
    Some(match kind {
        // `ArgMinMaxState`: `OptionalStateType<StructStateType<OptionalStateType<StateTypedValue<A, StateReturnType>>,
        // OptionalStateType<StateTypedValue<B, StateInputType<1>>>>>`; the sort keys C++ keeps of nested values are
        // exported as the values
        ArgMin | ArgMax | ArgMinNull | ArgMaxNull | ArgMinNullsLast | ArgMaxNullsLast => {
            struct_of(&[("arg", result.clone()), ("by", arguments.get(1)?.clone())])
        }
        // `OptionalStateType<bool>`
        BoolAnd | BoolOr => LogicalType::BOOLEAN,
        // `BitState<T>`: `OptionalStateType<T>` of an integer or a BIT
        BitAnd | BitOr | BitXor if result.is_integral() || result.id() == LogicalTypeId::Bit => result.clone(),
        ApproxTopK => TopK::layout(arguments.first()?),
        // `LTTBStateLayout`: the points, as the result lists them
        Lttb if arguments.len() == 3 => result.clone(),
        // `StringAggState`: `OptionalStateType<StateString<StateReturnType>>`
        StringAgg => LogicalType::VARCHAR,
        // `OptionalStateType<double>`
        Product => d,
        // `StddevState`
        StddevSamp | StddevPop | VarSamp | VarPop | Sem => stddev_type(),
        // `CovarState`
        CovarPop | CovarSamp => covar_type(),
        // `CorrState`
        Corr => corr_type(),
        // `AvgState<hugeint_t>` (`TimestampAverageStateLayout`, `TimeAverageStateLayout`)
        AvgTimestamp | AvgTimeTz => struct_of(&[("count", LogicalType::UBIGINT), ("value", LogicalType::HUGEINT)]),
        // `IntervalAvgState`
        AvgInterval => struct_of(&[("count", LogicalType::BIGINT), ("value", LogicalType::INTERVAL)]),
        // `QuantileStateLayout`: the values buffered, `StateListType<StateInputType<0>>`
        QuantileCont | QuantileDisc | Median | Mad => LogicalType::list(arguments.first()?.clone()),
        // `ApproxQuantileExportType`: the count, the exact bounds and the centroids of the t-digest
        ApproxQuantile => struct_of(&[
            ("count", LogicalType::UBIGINT),
            ("min", d.clone()),
            ("max", d.clone()),
            (
                "centroids",
                LogicalType::list(struct_of(&[("mean", d.clone()), ("weight", d.clone())])),
            ),
        ]),
        // `ApproxCountDistinctExportType`: the sketch itself
        ApproxCountDistinct => struct_of(&[
            ("precision", LogicalType::UTINYINT),
            ("registers", LogicalType::list(LogicalType::UTINYINT)),
        ]),
        // `uint64_t`
        RegrCount => LogicalType::UBIGINT,
        // `RegrState`
        RegrAvgX | RegrAvgY => struct_of(&[("sum", d.clone()), ("count", LogicalType::UBIGINT)]),
        // `RegrSState`
        RegrSxx | RegrSyy => struct_of(&[("count", LogicalType::UBIGINT), ("var_pop", stddev_type())]),
        // `RegrSXyState`
        RegrSxy => struct_of(&[("count", LogicalType::UBIGINT), ("cov_pop", covar_type())]),
        // `RegrSlopeState`
        RegrSlope => slope_type(),
        // `RegrInterceptState`
        RegrIntercept => struct_of(&[
            ("count", LogicalType::UBIGINT),
            ("sum_x", d.clone()),
            ("sum_y", d.clone()),
            ("slope", slope_type()),
        ]),
        // `RegrR2State`
        RegrR2 => struct_of(&[
            ("corr", corr_type()),
            ("var_pop_x", stddev_type()),
            ("var_pop_y", stddev_type()),
        ]),
        // `SkewState`
        Skewness => struct_of(&[
            ("n", LogicalType::UBIGINT),
            ("mean", d.clone()),
            ("m2", d.clone()),
            ("m3", d.clone()),
        ]),
        // `KurtosisState`
        Kurtosis | KurtosisPop => struct_of(&[
            ("n", LogicalType::UBIGINT),
            ("mean", d.clone()),
            ("m2", d.clone()),
            ("m3", d.clone()),
            ("m4", d.clone()),
        ]),
        // `KahanSumState`: `OptionalStateType<StructStateType<double, double>>`
        Fsum => struct_of(&[("value", d.clone()), ("err", d)]),
        // `KahanAvgState`
        Favg => struct_of(&[("count", LogicalType::UBIGINT), ("value", d.clone()), ("err", d)]),
        _ => return None,
    })
}

/// `StddevState`, of the variances and the standard deviations
#[derive(Debug, Clone, Copy, Default)]
pub struct Dev {
    pub(crate) count: u64,
    pub(super) mean: f64,
    pub(super) dsquared: f64,
}

/// The aggregates whose state is a [`Dev`].
pub(crate) fn is_deviation(kind: Holistic) -> bool {
    use Holistic::*;
    matches!(kind, StddevSamp | StddevPop | VarSamp | VarPop | Sem)
}

impl Dev {
    /// `STDDevBaseOperation::Execute`
    pub(crate) fn update(&mut self, input: f64) {
        self.count += 1;
        let differential = (input - self.mean) / self.count as f64;
        let mean = self.mean + differential;
        self.dsquared += (input - mean) * (input - self.mean);
        self.mean = mean;
    }

    /// `STDDevBaseOperation::Combine`
    pub(crate) fn combine(&mut self, source: &Dev) -> Result<()> {
        if self.count == 0 {
            *self = *source;
        } else if source.count > 0 {
            let count = self.count.checked_add(source.count).ok_or_else(overflow)?;
            let (target_count, source_count, total) = (self.count as f64, source.count as f64, count as f64);
            let delta = source.mean - self.mean;
            let mean = (source_count / total).mul_add(delta, self.mean);
            self.dsquared = source.dsquared + self.dsquared + delta * delta * source_count * target_count / total;
            self.mean = mean;
            self.count = count;
        }
        Ok(())
    }

    pub(super) fn value(&self) -> Value {
        Value::struct_value(vec![
            ("count".into(), Value::ubigint(self.count)),
            ("mean".into(), Value::double(self.mean)),
            ("dsquared".into(), Value::double(self.dsquared)),
        ])
    }

    pub(super) fn read(value: &Value) -> Result<Dev> {
        let [count, mean, dsquared] = fields(value)? else {
            return Err(failure());
        };
        Ok(Dev {
            count: unsigned(count)?,
            mean: double(mean)?,
            dsquared: double(dsquared)?,
        })
    }

    fn variance(&self) -> f64 {
        if self.count > 1 {
            self.dsquared / self.count as f64
        } else {
            0.0
        }
    }

    fn population(&self) -> f64 {
        if self.count > 1 {
            (self.dsquared / self.count as f64).sqrt()
        } else {
            0.0
        }
    }

    /// `Finalize` of the aggregate `kind`; `None` for NULL.
    pub(super) fn result(&self, kind: Holistic) -> Option<f64> {
        use Holistic::*;
        let n = self.count as f64;
        match kind {
            VarSamp if self.count > 1 => Some(self.dsquared / (n - 1.0)),
            StddevSamp if self.count > 1 => Some((self.dsquared / (n - 1.0)).sqrt()),
            VarPop if self.count > 0 => Some(self.variance()),
            StddevPop if self.count > 0 => Some(self.population()),
            Sem if self.count > 0 => Some((self.dsquared / n).sqrt() / n.sqrt()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Covar {
    count: u64,
    meanx: f64,
    meany: f64,
    co_moment: f64,
}

impl Covar {
    /// `CovarOperation::Operation`
    fn update(&mut self, y: f64, x: f64) {
        self.count += 1;
        let n = self.count as f64;
        let dx = x - self.meanx;
        let meanx = self.meanx + dx / n;
        let dy = y - self.meany;
        let meany = self.meany + dy / n;
        self.co_moment += dx * (y - meany);
        self.meanx = meanx;
        self.meany = meany;
    }

    /// `CovarOperation::Combine`
    fn combine(&mut self, source: &Covar) -> Result<()> {
        if self.count == 0 {
            *self = *source;
        } else if source.count > 0 {
            let count = self.count.checked_add(source.count).ok_or_else(overflow)?;
            let (target_count, source_count, total) = (self.count as f64, source.count as f64, count as f64);
            let meanx = (source_count * source.meanx + target_count * self.meanx) / total;
            let meany = (source_count * source.meany + target_count * self.meany) / total;
            let deltax = self.meanx - source.meanx;
            let deltay = self.meany - source.meany;
            self.co_moment = source.co_moment + self.co_moment + deltax * deltay * source_count * target_count / total;
            self.meanx = meanx;
            self.meany = meany;
            self.count = count;
        }
        Ok(())
    }

    fn value(&self) -> Value {
        Value::struct_value(vec![
            ("count".into(), Value::ubigint(self.count)),
            ("meanx".into(), Value::double(self.meanx)),
            ("meany".into(), Value::double(self.meany)),
            ("co_moment".into(), Value::double(self.co_moment)),
        ])
    }

    fn read(value: &Value) -> Result<Covar> {
        let [count, meanx, meany, co_moment] = fields(value)? else {
            return Err(failure());
        };
        Ok(Covar {
            count: unsigned(count)?,
            meanx: double(meanx)?,
            meany: double(meany)?,
            co_moment: double(co_moment)?,
        })
    }
}

/// `SkewState` and `KurtosisState`: online central moments; skewness keeps no fourth one.
#[derive(Debug, Clone, Copy, Default)]
struct Moments {
    n: u64,
    mean: f64,
    m2: f64,
    m3: f64,
    m4: f64,
}

impl Moments {
    /// `KurtosisOperation::Operation` (and `SkewnessOperation::Operation`, which is the same without `m4`)
    fn update(&mut self, input: f64) {
        let n1 = self.n as f64;
        self.n += 1;
        let n = self.n as f64;
        let delta = input - self.mean;
        let delta_n = delta / n;
        let delta_n2 = delta_n * delta_n;
        let term1 = delta * delta_n * n1;
        self.mean += delta_n;
        self.m4 += term1 * delta_n2 * (n * n - 3.0 * n + 3.0) + 6.0 * delta_n2 * self.m2 - 4.0 * delta_n * self.m3;
        self.m3 += term1 * delta_n * (n - 2.0) - 3.0 * delta_n * self.m2;
        self.m2 += term1;
    }

    /// `KurtosisOperation::Combine`
    fn combine(&mut self, source: &Moments) -> Result<()> {
        if source.n == 0 {
            return Ok(());
        }
        if self.n == 0 {
            *self = *source;
            return Ok(());
        }
        let count = self.n.checked_add(source.n).ok_or_else(overflow)?;
        let (na, nb, n) = (self.n as f64, source.n as f64, count as f64);
        let delta = source.mean - self.mean;
        let delta_n = delta / n;
        let delta_n2 = delta_n * delta_n;
        self.m4 += source.m4
            + delta * delta_n * delta_n2 * na * nb * (na * na - na * nb + nb * nb)
            + 6.0 * delta_n2 * (na * na * source.m2 + nb * nb * self.m2)
            + 4.0 * delta_n * (na * source.m3 - nb * self.m3);
        self.m3 += source.m3 + delta * delta_n2 * na * nb * (na - nb) + 3.0 * delta_n * (na * source.m2 - nb * self.m2);
        self.m2 += source.m2 + delta * delta_n * na * nb;
        self.mean += delta_n * nb;
        self.n = count;
        Ok(())
    }

    fn value(&self, fourth: bool) -> Value {
        let mut fields = vec![
            ("n".into(), Value::ubigint(self.n)),
            ("mean".into(), Value::double(self.mean)),
            ("m2".into(), Value::double(self.m2)),
            ("m3".into(), Value::double(self.m3)),
        ];
        if fourth {
            fields.push(("m4".into(), Value::double(self.m4)));
        }
        Value::struct_value(fields)
    }

    fn read(value: &Value) -> Result<Moments> {
        let parts = fields(value)?;
        let (Some(n), Some(mean), Some(m2), Some(m3)) = (parts.first(), parts.get(1), parts.get(2), parts.get(3))
        else {
            return Err(failure());
        };
        Ok(Moments {
            n: unsigned(n)?,
            mean: double(mean)?,
            m2: double(m2)?,
            m3: double(m3)?,
            m4: parts.get(4).map_or(Ok(0.0), double)?,
        })
    }
}

fn corr_value(covar: &Covar, dev_x: &Dev, dev_y: &Dev) -> Value {
    Value::struct_value(vec![
        ("cov_pop".into(), covar.value()),
        ("dev_pop_x".into(), dev_x.value()),
        ("dev_pop_y".into(), dev_y.value()),
    ])
}

fn corr_read(value: &Value) -> Result<(Covar, Dev, Dev)> {
    let [covar, dev_x, dev_y] = fields(value)? else {
        return Err(failure());
    };
    Ok((Covar::read(covar)?, Dev::read(dev_x)?, Dev::read(dev_y)?))
}

/// `CorrOperation::Finalize`
fn corr_finalize(covar: &Covar, dev_x: &Dev, dev_y: &Dev) -> Option<f64> {
    if covar.count == 0 || dev_x.count == 0 || dev_y.count == 0 {
        return None;
    }
    let cov = covar.co_moment / covar.count as f64;
    let (std_x, std_y) = (dev_x.population(), dev_y.population());
    Some(if std_x * std_y != 0.0 {
        cov / (std_x * std_y)
    } else {
        f64::NAN
    })
}

fn slope_value(covar: &Covar, var: &Dev) -> Value {
    Value::struct_value(vec![("cov_pop".into(), covar.value()), ("var_pop".into(), var.value())])
}

fn slope_read(value: &Value) -> Result<(Covar, Dev)> {
    let [covar, var] = fields(value)? else {
        return Err(failure());
    };
    Ok((Covar::read(covar)?, Dev::read(var)?))
}

/// `RegrSlopeOperation::Finalize`
fn slope_finalize(covar: &Covar, var: &Dev) -> Option<f64> {
    if covar.count == 0 || var.count == 0 {
        return None;
    }
    let cov = covar.co_moment / covar.count as f64;
    let var_pop = var.variance();
    Some(if var_pop != 0.0 { cov / var_pop } else { f64::NAN })
}

/// `KahanAddInternal`
fn kahan_add(input: f64, summed: &mut f64, err: &mut f64) {
    let new = *summed + input;
    let input_part = new - *summed;
    let rounding = (*summed - (new - input_part)) + (input - input_part);
    *err -= rounding;
    *summed = new;
}

/// `KahanFinalize`
fn kahan_finalize(summed: f64, err: f64) -> f64 {
    if summed.is_finite() { summed - err } else { summed }
}

/// What a `BitState` holds: the bits of an integer, sign-extended, or a BIT as it is stored.
#[derive(Debug, Clone)]
enum Bits {
    Number(u128),
    Text(Vec<u8>),
}

impl Bits {
    /// `None` for a NULL.
    fn of(value: &Value) -> Result<Option<Self>> {
        Ok(match value.data() {
            ValueData::Null => None,
            ValueData::UInt128(bits) => Some(Self::Number(*bits)),
            ValueData::Bytes(bits) => Some(Self::Text(bits.clone())),
            _ => Some(Self::Number(value.as_i128().ok_or_else(failure)? as u128)),
        })
    }

    fn value(&self, ty: &LogicalType) -> Result<Value> {
        match self {
            Self::Number(bits) => super::holistic::bits_value(*bits, ty),
            Self::Text(bits) => Value::new(ty.clone(), ValueData::Bytes(bits.clone())),
        }
    }
}

/// A state, in the form of its layout.
#[derive(Debug, Clone)]
enum State {
    /// `ApproxTopKState`, `None` before the first value
    TopK(Option<Box<TopK>>),
    Bool(Option<bool>),
    /// `BitState`: unset, or the bits so far
    Bits(Option<Bits>),
    Text(Option<String>),
    Product(Option<f64>),
    Dev(Dev),
    Covar(Covar),
    Corr(Covar, Dev, Dev),
    RegrCount(u64),
    /// the sum and the count; of x or of y
    RegrAvg(f64, u64),
    RegrS(u64, Dev),
    RegrSxy(u64, Covar),
    RegrSlope(Covar, Dev),
    /// count, sum of x, sum of y, and the slope's state
    RegrIntercept(u64, f64, f64, Covar, Dev),
    /// the correlation's state, and the variances of x and y
    RegrR2(Covar, Dev, Dev, Dev, Dev),
    /// the count and the sum of the microseconds; a state that saw an infinity has the maximum count and the
    /// infinities as its value (`TimestampAverageOperation`)
    AvgDiscrete(u64, i128),
    AvgInterval(i64, pintaildb_common::types::Interval),
    Sketch(super::hyperloglog::HyperLogLog),
    /// `ApproxQuantileState`: the values seen, their digest, and the fractions asked for when they came as rows
    Digest(u64, super::tdigest::TDigest, Option<Value>),
    /// the values a quantile buffers, NULLs left out
    Buffer(Vec<Value>),
    /// the row recorded, as its argument and its "by" value, NULLs included
    ArgExtreme(Option<(Value, Value)>),
    /// the moments, and whether the fourth is kept (kurtosis) or not (skewness)
    Moments(Moments, bool),
    /// `KahanSumState`: unset, or the sum and its error
    Kahan(Option<(f64, f64)>),
    KahanAvg(u64, f64, f64),
}

/// Gives numbers of a state to `visit` as 8 bytes each, which it reads or replaces.
trait Numbers {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64));
}

impl Numbers for u64 {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64)) {
        visit(self);
    }
}

impl Numbers for f64 {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64)) {
        let mut bits = self.to_bits();
        visit(&mut bits);
        *self = Self::from_bits(bits);
    }
}

impl Numbers for i128 {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64)) {
        let (mut low, mut high) = (*self as u64, (*self >> 64) as u64);
        visit(&mut low);
        visit(&mut high);
        *self = (i128::from(high as i64) << 64) | i128::from(low);
    }
}

impl Numbers for Dev {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64)) {
        self.count.each(visit);
        self.mean.each(visit);
        self.dsquared.each(visit);
    }
}

impl Numbers for Covar {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64)) {
        self.count.each(visit);
        self.meanx.each(visit);
        self.meany.each(visit);
        self.co_moment.each(visit);
    }
}

impl Numbers for Moments {
    fn each(&mut self, visit: &mut impl FnMut(&mut u64)) {
        self.n.each(visit);
        self.mean.each(visit);
        self.m2.each(visit);
        self.m3.each(visit);
        self.m4.each(visit);
    }
}

impl State {
    /// [`Numbers::each`] of a state that is a fixed number of numbers; false, and none, for the others.
    fn each_number(&mut self, visit: &mut impl FnMut(&mut u64)) -> bool {
        macro_rules! each {
            ($($number:expr),*) => {{ $($number.each(visit);)* }};
        }
        match self {
            Self::Dev(a) => each!(a),
            Self::Covar(a) => each!(a),
            Self::Corr(a, b, c) => each!(a, b, c),
            Self::RegrCount(a) => each!(a),
            Self::RegrAvg(a, b) => each!(a, b),
            Self::RegrS(a, b) => each!(a, b),
            Self::RegrSxy(a, b) => each!(a, b),
            Self::RegrSlope(a, b) => each!(a, b),
            Self::RegrIntercept(a, b, c, d, e) => each!(a, b, c, d, e),
            Self::RegrR2(a, b, c, d, e) => each!(a, b, c, d, e),
            Self::Moments(a, _) => each!(a),
            Self::KahanAvg(a, b, c) => each!(a, b, c),
            Self::AvgDiscrete(a, b) => each!(a, b),
            _ => return false,
        }
        true
    }
}

impl Dev {
    pub(super) fn to_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(24);
        let mut dev = self;
        dev.each(&mut |number| bytes.extend_from_slice(&number.to_le_bytes()));
        bytes
    }

    pub(super) fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut dev = Self::default();
        let mut numbers = bytes.as_chunks::<8>().0.iter();
        dev.each(&mut |number| *number = numbers.next().map_or(0, |bytes| u64::from_le_bytes(*bytes)));
        (bytes.len() == 24).then_some(dev).ok_or_else(failure)
    }
}

/// `BitAndOperation`, `BitOrOperation` and `BitXorOperation`: `input` into `current`.
fn add_bits(kind: Holistic, current: &mut Option<Bits>, input: Bits) -> Result<()> {
    *current = Some(match (current.take(), input) {
        (None, input) => input,
        (Some(Bits::Number(a)), Bits::Number(b)) => Bits::Number(match kind {
            Holistic::BitAnd => a & b,
            Holistic::BitOr => a | b,
            Holistic::BitXor => a ^ b,
            _ => return Err(failure()),
        }),
        (Some(Bits::Text(a)), Bits::Text(b)) => Bits::Text(super::holistic::bit_strings_of(kind, &a, &b)?),
        _ => return Err(failure()),
    });
    Ok(())
}

fn empty(kind: Holistic) -> State {
    use Holistic::*;
    match kind {
        BoolAnd | BoolOr => State::Bool(None),
        BitAnd | BitOr | BitXor => State::Bits(None),
        ApproxTopK => State::TopK(None),
        StringAgg => State::Text(None),
        Product => State::Product(None),
        CovarPop | CovarSamp => State::Covar(Covar::default()),
        Corr => State::Corr(Covar::default(), Dev::default(), Dev::default()),
        Fsum => State::Kahan(None),
        Skewness => State::Moments(Moments::default(), false),
        RegrCount => State::RegrCount(0),
        ApproxCountDistinct => State::Sketch(super::hyperloglog::HyperLogLog::default()),
        ApproxQuantile => State::Digest(0, super::tdigest::TDigest::new(DIGEST_COMPRESSION), None),
        QuantileCont | QuantileDisc | Median | Mad | Lttb => State::Buffer(Vec::new()),
        AvgTimestamp | AvgTimeTz => State::AvgDiscrete(0, 0),
        AvgInterval => State::AvgInterval(0, pintaildb_common::types::Interval::default()),
        ArgMin | ArgMax | ArgMinNull | ArgMaxNull | ArgMinNullsLast | ArgMaxNullsLast => State::ArgExtreme(None),
        RegrAvgX | RegrAvgY => State::RegrAvg(0.0, 0),
        RegrSxx | RegrSyy => State::RegrS(0, Dev::default()),
        RegrSxy => State::RegrSxy(0, Covar::default()),
        RegrSlope => State::RegrSlope(Covar::default(), Dev::default()),
        RegrIntercept => State::RegrIntercept(0, 0.0, 0.0, Covar::default(), Dev::default()),
        RegrR2 => State::RegrR2(
            Covar::default(),
            Dev::default(),
            Dev::default(),
            Dev::default(),
            Dev::default(),
        ),
        Kurtosis | KurtosisPop => State::Moments(Moments::default(), true),
        Favg => State::KahanAvg(0, 0.0, 0.0),
        _ => State::Dev(Dev::default()),
    }
}

fn fields(value: &Value) -> Result<&[Value]> {
    match value.data() {
        ValueData::Struct(fields) => Ok(fields),
        _ => Err(failure()),
    }
}

fn double(value: &Value) -> Result<f64> {
    match value.data() {
        ValueData::Double(v) => Ok(*v),
        ValueData::Null => Ok(0.0),
        _ => Err(failure()),
    }
}

fn unsigned(value: &Value) -> Result<u64> {
    match value.data() {
        ValueData::Null => Ok(0),
        _ => value.as_i128().and_then(|v| u64::try_from(v).ok()).ok_or_else(failure),
    }
}

fn number(value: &Value) -> Option<f64> {
    match value.data() {
        ValueData::Null => None,
        ValueData::Double(v) => Some(*v),
        ValueData::Float(v) => Some(f64::from(*v)),
        ValueData::Bool(v) => Some(if *v { 1.0 } else { 0.0 }),
        _ if value.logical_type().id() == LogicalTypeId::Decimal => value.try_to_string().ok()?.parse().ok(),
        _ => value.as_i128().map(|v| v as f64),
    }
}

/// The members of a row of an aggregate of two arguments, as a pair of numbers.
fn pair(row: &Value) -> Option<(f64, f64)> {
    let ValueData::Struct(values) = row.data() else {
        return None;
    };
    Some((number(values.first()?)?, number(values.get(1)?)?))
}

/// `StringAggFunction::PerformOperation`
fn append(state: &mut Option<String>, text: &str, separator: &str) {
    match state {
        None => *state = Some(text.to_string()),
        Some(joined) => {
            joined.push_str(separator);
            joined.push_str(text);
        }
    }
}

const INFINITE_COUNT: u64 = u64::MAX;
const POSITIVE_INFINITY: i128 = 1;
const NEGATIVE_INFINITY: i128 = 2;

/// `TimestampAverageOperation::AddInfinities`
fn add_infinities(count: &mut u64, value: &mut i128, infinities: i128) {
    if *count != INFINITE_COUNT {
        *count = INFINITE_COUNT;
        *value = 0;
    }
    *value |= infinities;
}

/// The microseconds a TIMETZ is at +00, within the day (`Time::NormalizeTimeTZ`).
fn normalized_time_tz(bits: i64) -> i128 {
    use pintaildb_common::types::TimeTz;
    let value = TimeTz(bits as u64);
    let utc = value.time().0 - i64::from(value.offset()) * 1_000_000;
    i128::from(utc.rem_euclid(pintaildb_common::types::Interval::MICROS_PER_DAY))
}

/// The key `value` compares by, if `key` is the one that version 2.0.1 of the C++ baseline gives a VARIANT, or the
/// VARIANTs in a nested value: the two do not compare with each other.
fn current_key(value: &Value, key: &Value) -> Option<Value> {
    use pintaildb_common::sort_key::{variant_comparator_key, variant_comparator_key_2_0_1};
    match (value.data(), key.data()) {
        (ValueData::Bytes(variant), ValueData::Bytes(bytes))
            if value.logical_type().id() == LogicalTypeId::Variant
                && key.logical_type().id() == LogicalTypeId::Blob =>
        {
            let older = variant_comparator_key_2_0_1(variant).ok()?;
            (older[..] == bytes[..]).then(|| variant_comparator_key(variant).ok().map(Value::blob))?
        }
        (ValueData::List(values), ValueData::List(keys)) => {
            Value::new(key.logical_type().clone(), ValueData::List(current_keys(values, keys)?)).ok()
        }
        (ValueData::Struct(values), ValueData::Struct(keys)) => Value::new(
            key.logical_type().clone(),
            ValueData::Struct(current_keys(values, keys)?),
        )
        .ok(),
        _ => None,
    }
}

/// [`current_key`] of each of `keys`; `None` if all stay as they are.
fn current_keys(values: &[Value], keys: &[Value]) -> Option<Vec<Value>> {
    if values.len() != keys.len() {
        return None;
    }
    let new: Vec<Option<Value>> = values.iter().zip(keys).map(|(v, k)| current_key(v, k)).collect();
    new.iter().any(Option::is_some).then(|| {
        new.into_iter()
            .zip(keys)
            .map(|(new, key)| new.unwrap_or_else(|| key.clone()))
            .collect()
    })
}

/// `COMPARATOR::Operation(left, right)` of arg_min (`LessThan`) or arg_max (`GreaterThan`).
fn better(kind: Holistic, left: &Value, right: &Value) -> Result<bool> {
    use Holistic::*;
    let ordering = super::holistic::compare(left, right, left.logical_type())?;
    Ok(match kind {
        ArgMax | ArgMaxNull | ArgMaxNullsLast => ordering == std::cmp::Ordering::Greater,
        _ => ordering == std::cmp::Ordering::Less,
    })
}

/// `ArgMinMaxBase::Operation`: whether the row may start the state, by the null handling of the function.
fn may_start(kind: Holistic, arg: &Value, by: &Value) -> bool {
    use Holistic::*;
    match kind {
        ArgMin | ArgMax => !arg.is_null() && !by.is_null(),
        ArgMinNull | ArgMaxNull => !by.is_null(),
        _ => true,
    }
}

/// The aggregates of a DOUBLE whose states [`add_number`] adds to, but for those of a [`Dev`], which are kept as it is.
pub(crate) fn takes_numbers(kind: Holistic) -> bool {
    use Holistic::*;
    matches!(kind, Product | Skewness | Kurtosis | KurtosisPop | Fsum | Favg)
}

/// The aggregates of two DOUBLEs, whose states [`add_pair`] adds to.
pub(crate) fn takes_pairs(kind: Holistic) -> bool {
    use Holistic::*;
    matches!(
        kind,
        CovarPop
            | CovarSamp
            | Corr
            | RegrSlope
            | RegrIntercept
            | RegrR2
            | RegrSxx
            | RegrSyy
            | RegrSxy
            | RegrAvgX
            | RegrAvgY
            | RegrCount
    )
}

/// The update of the state of an aggregate of one number that is not NULL.
#[inline]
fn add_number(state: &mut State, input: f64) {
    match state {
        State::Product(value) => *value = Some(value.unwrap_or(1.0) * input),
        State::Dev(dev) => dev.update(input),
        State::Moments(moments, _) => moments.update(input),
        State::Kahan(state) => {
            let (summed, err) = state.get_or_insert((0.0, 0.0));
            kahan_add(input, summed, err);
        }
        State::KahanAvg(count, summed, err) => {
            *count += 1;
            kahan_add(input, summed, err);
        }
        _ => unreachable!("the state of an aggregate of a number"),
    }
}

/// The update of the state of an aggregate of two numbers, neither NULL.
#[inline]
fn add_pair(kind: Holistic, state: &mut State, y: f64, x: f64) {
    match state {
        State::Covar(covar) => covar.update(y, x),
        State::Corr(covar, dev_x, dev_y) => {
            covar.update(y, x);
            dev_x.update(x);
            dev_y.update(y);
        }
        State::RegrCount(count) => *count += 1,
        State::RegrAvg(sum, count) => {
            *sum += if kind == Holistic::RegrAvgX { x } else { y };
            *count += 1;
        }
        State::RegrS(count, dev) => {
            *count += 1;
            dev.update(if kind == Holistic::RegrSxx { x } else { y });
        }
        State::RegrSxy(count, covar) => {
            *count += 1;
            covar.update(y, x);
        }
        State::RegrSlope(covar, var) => {
            covar.update(y, x);
            var.update(x);
        }
        State::RegrIntercept(count, sum_x, sum_y, covar, var) => {
            *count += 1;
            *sum_x += x;
            *sum_y += y;
            covar.update(y, x);
            var.update(x);
        }
        State::RegrR2(covar, dev_x, dev_y, var_x, var_y) => {
            covar.update(y, x);
            dev_x.update(x);
            dev_y.update(y);
            var_x.update(x);
            var_y.update(y);
        }
        _ => unreachable!("the state of an aggregate of two numbers"),
    }
}

/// The state the rows update an empty state to.
fn fold(kind: Holistic, rows: &[Value]) -> Result<State> {
    fold_more(kind, empty(kind), rows)
}

/// The state the rows update `state` to.
fn fold_more(kind: Holistic, mut state: State, rows: &[Value]) -> Result<State> {
    use Holistic::*;
    // `ApproxQuantileOperation::Operation`: the values that are finite as doubles
    if let State::Digest(count, digest, fractions) = &mut state {
        for row in rows {
            let ValueData::Struct(values) = row.data() else {
                continue;
            };
            if fractions.is_none() {
                *fractions = values.get(1).cloned();
            }
            let Some(value) = encode_quantile_input(&values[0]) else {
                continue;
            };
            if !value.is_finite() {
                continue;
            }
            digest.add_value(value);
            *count += 1;
        }
        return Ok(state);
    }
    // `ApproxTopKUpdate`: the values that are not NULL, the first with how many are asked for
    if let State::TopK(top) = &mut state {
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            let [value, k] = fields(row)? else {
                return Err(failure());
            };
            if value.is_null() {
                continue;
            }
            if top.is_none() {
                *top = Some(Box::new(TopK::new(super::holistic::top_k_count(k)? as u64)?));
            }
            values.push(value.clone());
        }
        if let Some(top) = top {
            top.add(&values)?;
        }
        return Ok(state);
    }
    // `ApproxCountDistinctUpdateFunction`: the hashes of the values, as `VectorOperations::Hash` gives them
    if let State::Sketch(sketch) = &mut state {
        let values: Vec<&Value> = rows.iter().filter(|v| !v.is_null()).collect();
        if let Some(first) = values.first() {
            let mut vector = pintaildb_common::vector::Vector::new(first.logical_type().clone(), values.len());
            for (at, value) in values.iter().enumerate() {
                vector.set_value(at, value)?;
            }
            let hashes = pintaildb_common::hash::hash_vector(&vector, values.len())?;
            for at in 0..values.len() {
                if let Some(hash) = hashes.get_value(at).as_i128() {
                    sketch.insert(hash as u64);
                }
            }
        }
        return Ok(state);
    }
    for row in rows {
        match &mut state {
            State::ArgExtreme(current) => {
                let ValueData::Struct(values) = row.data() else {
                    continue;
                };
                let (arg, by) = (&values[0], &values[1]);
                match current {
                    None => {
                        if may_start(kind, arg, by) {
                            *current = Some((arg.clone(), by.clone()));
                        }
                    }
                    // `ArgMinMaxBase::Execute`
                    Some((current_arg, current_by)) => {
                        if !by.is_null()
                            && (current_by.is_null() || better(kind, by, current_by)?)
                            && (!matches!(kind, ArgMin | ArgMax) || !arg.is_null())
                        {
                            *current_arg = arg.clone();
                            *current_by = by.clone();
                        }
                    }
                }
            }
            State::Text(text) => {
                let (input, separator) = match row.data() {
                    ValueData::Struct(values) => (&values[0], values.get(1)),
                    _ => (row, None),
                };
                if input.is_null() {
                    continue;
                }
                let separator = match separator {
                    // `StringAggBind`: a NULL separator leaves the bound one, a comma
                    Some(separator) if separator.is_null() => ",".to_string(),
                    Some(separator) => separator.try_to_string()?,
                    None => ",".to_string(),
                };
                append(text, &input.try_to_string()?, &separator);
            }
            State::Bits(value) => {
                let Some(input) = Bits::of(row)? else { continue };
                add_bits(kind, value, input)?;
            }
            State::Bool(value) => {
                let ValueData::Bool(input) = row.data() else { continue };
                let current = value.unwrap_or(kind == BoolAnd);
                *value = Some(if kind == BoolAnd {
                    current && *input
                } else {
                    current || *input
                });
            }
            State::Product(_) | State::Dev(_) | State::Moments(..) | State::Kahan(_) | State::KahanAvg(..) => {
                if let Some(input) = number(row) {
                    add_number(&mut state, input);
                }
            }
            State::Covar(_)
            | State::Corr(..)
            | State::RegrCount(_)
            | State::RegrAvg(..)
            | State::RegrS(..)
            | State::RegrSxy(..)
            | State::RegrSlope(..)
            | State::RegrIntercept(..)
            | State::RegrR2(..) => {
                if let Some((y, x)) = pair(row) {
                    add_pair(kind, &mut state, y, x);
                }
            }
            State::Sketch(_) | State::Digest(..) | State::TopK(_) => unreachable!("folded above"),
            State::Buffer(values) => {
                // the arguments of a quantile come packed; a median's row is its value
                let input = match row.data() {
                    ValueData::Struct(fields) if kind != Median => &fields[0],
                    _ => row,
                };
                if !input.is_null() {
                    values.push(input.clone());
                }
            }
            State::AvgDiscrete(count, value) => {
                let ValueData::Int64(input) = row.data() else { continue };
                let input = if kind == AvgTimeTz {
                    normalized_time_tz(*input)
                } else {
                    i128::from(*input)
                };
                // TIME has no infinities, and its maximum is no timestamp's
                let infinite = kind == AvgTimestamp
                    && row.logical_type().id() != LogicalTypeId::Time
                    && (input == i128::from(i64::MAX) || input == -i128::from(i64::MAX));
                if infinite {
                    add_infinities(
                        count,
                        value,
                        if input > 0 {
                            POSITIVE_INFINITY
                        } else {
                            NEGATIVE_INFINITY
                        },
                    );
                } else if *count != INFINITE_COUNT {
                    *count += 1;
                    *value += input;
                }
            }
            State::AvgInterval(count, value) => {
                let ValueData::Interval(input) = row.data() else {
                    continue;
                };
                *count += 1;
                *value = add_intervals(*value, *input)?;
            }
        }
    }
    Ok(state)
}

/// The state a value of its layout holds; a NULL is the empty state.
fn read(kind: Holistic, value: &Value) -> Result<State> {
    if value.is_null() {
        return Ok(empty(kind));
    }
    Ok(match empty(kind) {
        State::Text(_) => State::Text(Some(value.try_to_string()?)),
        State::Bool(_) => match value.data() {
            ValueData::Bool(v) => State::Bool(Some(*v)),
            _ => return Err(failure()),
        },
        State::Bits(_) => State::Bits(Bits::of(value)?),
        State::TopK(_) => State::TopK(Some(Box::new(TopK::read(value)?))),
        State::Product(_) => State::Product(Some(double(value)?)),
        State::Dev(_) => State::Dev(Dev::read(value)?),
        State::Covar(_) => State::Covar(Covar::read(value)?),
        State::Corr(..) => {
            let (covar, dev_x, dev_y) = corr_read(value)?;
            State::Corr(covar, dev_x, dev_y)
        }
        State::Moments(_, fourth) => State::Moments(Moments::read(value)?, fourth),
        State::RegrCount(_) => State::RegrCount(unsigned(value)?),
        // `ApproxQuantileImportState`
        State::Digest(..) => {
            let invalid = |message: &str| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("Invalid approx_quantile state - {message}"),
                )
            };
            let [count, min, max, centroids] = fields(value)? else {
                return Err(failure());
            };
            let ValueData::List(centroids) = centroids.data() else {
                return Err(invalid("the state fields cannot be NULL"));
            };
            if count.is_null() || min.is_null() || max.is_null() {
                return Err(invalid("the state fields cannot be NULL"));
            }
            let count = unsigned(count)?;
            if count != 0 && centroids.is_empty() {
                return Err(invalid("non-zero count requires at least one centroid"));
            }
            let mut parsed: Vec<super::tdigest::Centroid> = Vec::with_capacity(centroids.len());
            let mut total = 0.0;
            for centroid in centroids {
                let ValueData::Struct(parts) = centroid.data() else {
                    return Err(invalid("the centroids cannot be NULL"));
                };
                let [mean, weight] = parts.as_slice() else {
                    return Err(failure());
                };
                if mean.is_null() || weight.is_null() {
                    return Err(invalid("the centroids cannot be NULL"));
                }
                let (mean, weight) = (double(mean)?, double(weight)?);
                if mean.is_nan() || !weight.is_finite() || weight <= 0.0 {
                    return Err(invalid("centroids must have a mean and a positive finite weight"));
                }
                if parsed.last().is_some_and(|last| mean < last.mean()) {
                    return Err(invalid("centroids must be sorted by their mean"));
                }
                total += weight;
                parsed.push(super::tdigest::Centroid::new(mean, weight));
            }
            if !total.is_finite() {
                return Err(invalid("the total centroid weight must be finite"));
            }
            let (min, max) = (double(min)?, double(max)?);
            if min.is_nan() || max.is_nan() {
                return Err(invalid("min and max cannot be NaN"));
            }
            State::Digest(
                count,
                super::tdigest::TDigest::from_parts(DIGEST_COMPRESSION, min, max, parsed),
                None,
            )
        }
        // `ApproxCountDistinctImportState`
        State::Sketch(_) => {
            let invalid = |message: String| Error::new(ErrorKind::InvalidInput, message);
            let [precision, registers] = fields(value)? else {
                return Err(failure());
            };
            let ValueData::List(registers) = registers.data() else {
                return Err(invalid(
                    "Invalid approx_count_distinct state - the state fields cannot be NULL".into(),
                ));
            };
            if precision.is_null() {
                return Err(invalid(
                    "Invalid approx_count_distinct state - the state fields cannot be NULL".into(),
                ));
            }
            let precision = precision.as_i128().unwrap_or(0);
            if precision != super::hyperloglog::PRECISION as i128 {
                return Err(invalid(format!(
                    "Invalid approx_count_distinct state - expected precision {}, got {precision}",
                    super::hyperloglog::PRECISION
                )));
            }
            if registers.len() != super::hyperloglog::M {
                return Err(invalid(format!(
                    "Invalid approx_count_distinct state - expected {} registers, got {}",
                    super::hyperloglog::M,
                    registers.len()
                )));
            }
            let mut read = [0; super::hyperloglog::M];
            for (at, register) in registers.iter().enumerate() {
                let Some(value) = register.as_i128() else {
                    return Err(invalid(
                        "Invalid approx_count_distinct state - the registers cannot be NULL".into(),
                    ));
                };
                let limit = super::hyperloglog::HyperLogLog::MAX_REGISTER;
                if value > i128::from(limit) {
                    return Err(invalid(format!(
                        "Invalid approx_count_distinct state - register value {value} exceeds {limit}"
                    )));
                }
                read[at] = value as u8;
            }
            State::Sketch(super::hyperloglog::HyperLogLog::of_registers(read))
        }
        State::Buffer(_) => match value.data() {
            ValueData::List(items) => {
                // `reject_null_elements`: the finalize assumes every buffered value is valid (that of lttb does not)
                if kind != Holistic::Lttb && items.iter().any(Value::is_null) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "Invalid aggregate state - the list cannot contain NULL values",
                    ));
                }
                State::Buffer(items.clone())
            }
            _ => return Err(failure()),
        },
        State::AvgDiscrete(..) => {
            let [count, sum] = fields(value)? else {
                return Err(failure());
            };
            State::AvgDiscrete(unsigned(count)?, sum.as_i128().unwrap_or(0))
        }
        State::AvgInterval(..) => {
            let [count, sum] = fields(value)? else {
                return Err(failure());
            };
            let interval = match sum.data() {
                ValueData::Interval(i) => *i,
                ValueData::Null => pintaildb_common::types::Interval::default(),
                _ => return Err(failure()),
            };
            State::AvgInterval(count.as_i128().unwrap_or(0) as i64, interval)
        }
        State::ArgExtreme(_) => {
            let [arg, by] = fields(value)? else {
                return Err(failure());
            };
            State::ArgExtreme(Some((arg.clone(), current_key(arg, by).unwrap_or_else(|| by.clone()))))
        }
        State::RegrAvg(..) => {
            let [sum, count] = fields(value)? else {
                return Err(failure());
            };
            State::RegrAvg(double(sum)?, unsigned(count)?)
        }
        State::RegrS(..) => {
            let [count, dev] = fields(value)? else {
                return Err(failure());
            };
            State::RegrS(unsigned(count)?, Dev::read(dev)?)
        }
        State::RegrSxy(..) => {
            let [count, covar] = fields(value)? else {
                return Err(failure());
            };
            State::RegrSxy(unsigned(count)?, Covar::read(covar)?)
        }
        State::RegrSlope(..) => {
            let (covar, var) = slope_read(value)?;
            State::RegrSlope(covar, var)
        }
        State::RegrIntercept(..) => {
            let [count, sum_x, sum_y, slope] = fields(value)? else {
                return Err(failure());
            };
            let (covar, var) = slope_read(slope)?;
            State::RegrIntercept(unsigned(count)?, double(sum_x)?, double(sum_y)?, covar, var)
        }
        State::RegrR2(..) => {
            let [corr, var_x, var_y] = fields(value)? else {
                return Err(failure());
            };
            let (covar, dev_x, dev_y) = corr_read(corr)?;
            State::RegrR2(covar, dev_x, dev_y, Dev::read(var_x)?, Dev::read(var_y)?)
        }
        State::Kahan(_) => {
            let [summed, err] = fields(value)? else {
                return Err(failure());
            };
            State::Kahan(Some((double(summed)?, double(err)?)))
        }
        State::KahanAvg(..) => {
            let [count, summed, err] = fields(value)? else {
                return Err(failure());
            };
            State::KahanAvg(unsigned(count)?, double(summed)?, double(err)?)
        }
    })
}

/// The value of the layout `ty` a state is; an unset optional state is NULL.
fn write(state: &State, ty: &LogicalType) -> Result<Value> {
    let value = match state {
        State::ArgExtreme(Some((arg, by))) => {
            Value::struct_value(vec![("arg".into(), arg.clone()), ("by".into(), by.clone())])
        }
        State::Bool(None)
        | State::Bits(None)
        | State::TopK(None)
        | State::Product(None)
        | State::Kahan(None)
        | State::Text(None)
        | State::ArgExtreme(None) => {
            return Ok(Value::null(ty.clone()));
        }
        State::Bits(Some(bits)) => bits.value(&ty.state_layout())?,
        State::TopK(Some(top)) => return top.write(ty),
        State::Text(Some(text)) => Value::varchar(text.clone()),
        State::Bool(Some(v)) => Value::boolean(*v),
        State::Product(Some(v)) => Value::double(*v),
        State::Dev(dev) => dev.value(),
        State::Covar(covar) => covar.value(),
        State::Corr(covar, dev_x, dev_y) => corr_value(covar, dev_x, dev_y),
        State::Moments(moments, fourth) => moments.value(*fourth),
        State::RegrCount(count) => Value::ubigint(*count),
        // `ApproxQuantileExportState`: no values is NULL; the unprocessed values are folded in first
        State::Digest(0, ..) => return Ok(Value::null(ty.clone())),
        State::Digest(count, digest, _) => {
            let mut digest = digest.clone();
            digest.compress();
            let centroid = struct_of(&[("mean", LogicalType::DOUBLE), ("weight", LogicalType::DOUBLE)]);
            let centroids = digest
                .processed()
                .iter()
                .map(|c| {
                    Value::new(
                        centroid.clone(),
                        ValueData::Struct(vec![Value::double(c.mean()), Value::double(c.weight())]),
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            Value::struct_value(vec![
                ("count".into(), Value::ubigint(*count)),
                ("min".into(), Value::double(digest.min())),
                ("max".into(), Value::double(digest.max())),
                (
                    "centroids".into(),
                    Value::new(LogicalType::list(centroid), ValueData::List(centroids))?,
                ),
            ])
        }
        // an empty sketch is exported as it is: approx_count_distinct of no values is 0, not NULL
        State::Sketch(sketch) => Value::struct_value(vec![
            (
                "precision".into(),
                Value::new(
                    LogicalType::UTINYINT,
                    ValueData::UInt8(super::hyperloglog::PRECISION as u8),
                )?,
            ),
            (
                "registers".into(),
                Value::new(
                    LogicalType::list(LogicalType::UTINYINT),
                    ValueData::List(
                        sketch
                            .registers()
                            .iter()
                            .map(|r| Value::new(LogicalType::UTINYINT, ValueData::UInt8(*r)))
                            .collect::<Result<Vec<_>>>()?,
                    ),
                )?,
            ),
        ]),
        State::Buffer(values) if values.is_empty() => return Ok(Value::null(ty.clone())),
        State::Buffer(values) => {
            let element = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            Value::new(LogicalType::list(element), ValueData::List(values.clone()))?
        }
        State::AvgDiscrete(count, sum) => Value::struct_value(vec![
            ("count".into(), Value::ubigint(*count)),
            ("value".into(), Value::hugeint(*sum)),
        ]),
        State::AvgInterval(count, sum) => Value::struct_value(vec![
            ("count".into(), Value::bigint(*count)),
            ("value".into(), Value::interval(*sum)),
        ]),
        State::RegrAvg(sum, count) => Value::struct_value(vec![
            ("sum".into(), Value::double(*sum)),
            ("count".into(), Value::ubigint(*count)),
        ]),
        State::RegrS(count, dev) => Value::struct_value(vec![
            ("count".into(), Value::ubigint(*count)),
            ("var_pop".into(), dev.value()),
        ]),
        State::RegrSxy(count, covar) => Value::struct_value(vec![
            ("count".into(), Value::ubigint(*count)),
            ("cov_pop".into(), covar.value()),
        ]),
        State::RegrSlope(covar, var) => slope_value(covar, var),
        State::RegrIntercept(count, sum_x, sum_y, covar, var) => Value::struct_value(vec![
            ("count".into(), Value::ubigint(*count)),
            ("sum_x".into(), Value::double(*sum_x)),
            ("sum_y".into(), Value::double(*sum_y)),
            ("slope".into(), slope_value(covar, var)),
        ]),
        State::RegrR2(covar, dev_x, dev_y, var_x, var_y) => Value::struct_value(vec![
            ("corr".into(), corr_value(covar, dev_x, dev_y)),
            ("var_pop_x".into(), var_x.value()),
            ("var_pop_y".into(), var_y.value()),
        ]),
        State::Kahan(Some((summed, err))) => Value::struct_value(vec![
            ("value".into(), Value::double(*summed)),
            ("err".into(), Value::double(*err)),
        ]),
        State::KahanAvg(count, summed, err) => Value::struct_value(vec![
            ("count".into(), Value::ubigint(*count)),
            ("value".into(), Value::double(*summed)),
            ("err".into(), Value::double(*err)),
        ]),
    };
    Value::new(ty.clone(), value.data().clone())
}

fn add_intervals(
    left: pintaildb_common::types::Interval,
    right: pintaildb_common::types::Interval,
) -> Result<pintaildb_common::types::Interval> {
    let overflow = |ty: &str| Error::new(ErrorKind::OutOfRange, format!("Overflow in addition of {ty}"));
    Ok(pintaildb_common::types::Interval::new(
        left.months.checked_add(right.months).ok_or_else(|| overflow("INT32"))?,
        left.days.checked_add(right.days).ok_or_else(|| overflow("INT32"))?,
        left.micros.checked_add(right.micros).ok_or_else(|| overflow("INT64"))?,
    ))
}

/// `IntervalAverageOperation::Finalize`: the remainders shifted to the smaller units, as Postgres does.
fn average_interval(value: pintaildb_common::types::Interval, count: i64) -> pintaildb_common::types::Interval {
    let mut target = pintaildb_common::types::Interval::new(
        (i64::from(value.months) / count) as i32,
        (i64::from(value.days) / count) as i32,
        value.micros / count,
    );
    let months_remainder = (i64::from(value.months) % count) * 30;
    let mut days_remainder = i64::from(value.days) % count;
    let mut micros_remainder = value.micros % count;
    target.days += (months_remainder / count) as i32;
    days_remainder += months_remainder % count;
    let shifted = i128::from(days_remainder) * i128::from(pintaildb_common::types::Interval::MICROS_PER_DAY);
    micros_remainder += (shifted / i128::from(count)) as i64;
    target.micros += micros_remainder;
    target
}

/// `validate_state` of the layouts that have one: what an imported state cannot hold.
pub fn validate(kind: Holistic, arguments: &[LogicalType], value: &Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let State::AvgDiscrete(count, sum) = read(kind, value)? else {
        return Ok(());
    };
    let time = matches!(
        arguments.first().map(LogicalType::id),
        Some(LogicalTypeId::Time | LogicalTypeId::TimeTz)
    );
    if time {
        // `ValidateTimeAverageStates`
        if count != 0
            && (sum < 0 || sum > i128::from(count) * i128::from(pintaildb_common::types::Interval::MICROS_PER_DAY))
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid avg state - the average of {sum} over {count} values is not a valid time"),
            ));
        }
    } else if count == INFINITE_COUNT && !(POSITIVE_INFINITY..=POSITIVE_INFINITY | NEGATIVE_INFINITY).contains(&sum) {
        // `ValidateTimestampAverageStates`
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!(
                "Invalid avg state - with a count of {count} the value must be 1 (infinity), 2 (-infinity) or 3 \
                 (both), not {sum}"
            ),
        ));
    }
    Ok(())
}

/// The compression `ApproxQuantileOperation` builds its digests with.
const DIGEST_COMPRESSION: f64 = 100.0;

/// `ApproxQuantileCoding::Encode`: a value as the double the digest keeps; `None` for a NULL.
fn encode_quantile_input(value: &Value) -> Option<f64> {
    use LogicalTypeId as L;
    if value.is_null() {
        return None;
    }
    match (value.logical_type().id(), value.data()) {
        (L::Float, ValueData::Float(v)) => Some(f64::from(*v)),
        (L::Double, ValueData::Double(v)) => Some(*v),
        // the sort key of a TIMETZ, which orders the instants
        (L::TimeTz, ValueData::Int64(bits)) => Some(pintaildb_common::types::TimeTz(*bits as u64).sort_key() as f64),
        _ => value.as_i128().map(|v| v as f64),
    }
}

/// [`encode_quantile_input`] of the first `count` rows of `input`, which must be flat; anything for a NULL.
pub(super) fn quantile_inputs(input: &pintaildb_common::vector::Vector, count: usize) -> Vec<f64> {
    use pintaildb_common::types::PhysicalType as P;
    macro_rules! numbers {
        ($ty:ty) => {
            input.data::<$ty>()[..count].iter().map(|&v| v as f64).collect()
        };
    }
    match input.physical_type() {
        _ if input.logical_type().id() == LogicalTypeId::TimeTz => (0..count)
            .map(|row| encode_quantile_input(&input.get_value(row)).unwrap_or(f64::NAN))
            .collect(),
        P::Int8 => numbers!(i8),
        P::Int16 => numbers!(i16),
        P::Int32 => numbers!(i32),
        P::Int64 => numbers!(i64),
        P::Int128 => numbers!(i128),
        P::Float => numbers!(f32),
        P::Double => numbers!(f64),
        _ => (0..count)
            .map(|row| encode_quantile_input(&input.get_value(row)).unwrap_or(f64::NAN))
            .collect(),
    }
}

/// `ApproxQuantileCoding::Decode`: the double the digest gives, as a value of `ty`, clamped to what the type holds
/// since the result is approximate.
fn decode_quantile_output(source: f64, ty: &LogicalType) -> Result<Value> {
    use LogicalTypeId as L;
    // `TryCast` of a double to an integer rounds to the nearest, ties to even
    let integer = |min: i128, max: i128| -> i128 {
        let rounded = source.round_ties_even();
        // a cast of a double to i128 saturates, so the bounds are compared exactly
        if rounded.is_nan() {
            0
        } else {
            (rounded as i128).clamp(min, max)
        }
    };
    let physical = |ty: &LogicalType| match ty.physical_type() {
        pintaildb_common::types::PhysicalType::Int8 => (i128::from(i8::MIN), i128::from(i8::MAX)),
        pintaildb_common::types::PhysicalType::Int16 => (i128::from(i16::MIN), i128::from(i16::MAX)),
        pintaildb_common::types::PhysicalType::Int32 => (i128::from(i32::MIN), i128::from(i32::MAX)),
        pintaildb_common::types::PhysicalType::Int64 => (i128::from(i64::MIN), i128::from(i64::MAX)),
        _ => (i128::MIN, i128::MAX),
    };
    Ok(match ty.id() {
        L::Double => Value::double(source),
        L::Float => Value::float(source as f32),
        L::Time => {
            let micros = integer(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            Value::new(ty.clone(), ValueData::Int64(micros.clamp(0, Interval_MICROS_PER_DAY)))?
        }
        L::TimeTz => {
            use pintaildb_common::types::{Time, TimeTz};
            const MAX_OFFSET: i64 = 16 * 60 * 60 - 1;
            let sort_key = integer(0, i128::from(u64::MAX)) as u64;
            let micros = (sort_key >> 24) as i64 - MAX_OFFSET * 1_000_000;
            let micros = micros.rem_euclid(Interval_MICROS_PER_DAY);
            Value::time_tz(TimeTz::new(Time(micros), 0))
        }
        // the infinities are the largest and smallest timestamps
        L::Timestamp | L::TimestampTz | L::TimestampNs | L::TimestampTzNs | L::TimestampSec | L::TimestampMs => {
            let value = integer(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            Value::new(ty.clone(), ValueData::Int64(value.clamp(-i64::MAX, i64::MAX)))?
        }
        L::Decimal => {
            let (min, max) = physical(ty);
            let mut value = integer(min, max);
            let width = ty.decimal_properties().map_or(18, |(w, _)| w);
            let limit = 10i128.pow(u32::from(width)) - 1;
            value = value.clamp(-limit, limit);
            let data = match ty.physical_type() {
                pintaildb_common::types::PhysicalType::Int16 => ValueData::Int16(value as i16),
                pintaildb_common::types::PhysicalType::Int32 => ValueData::Int32(value as i32),
                pintaildb_common::types::PhysicalType::Int64 => ValueData::Int64(value as i64),
                _ => ValueData::Int128(value),
            };
            Value::new(ty.clone(), data)?
        }
        _ => {
            let (min, max) = physical(ty);
            let value = integer(min, max);
            let data = match ty.physical_type() {
                pintaildb_common::types::PhysicalType::Int8 => ValueData::Int8(value as i8),
                pintaildb_common::types::PhysicalType::Int16 => ValueData::Int16(value as i16),
                pintaildb_common::types::PhysicalType::Int32 => ValueData::Int32(value as i32),
                pintaildb_common::types::PhysicalType::Int64 => ValueData::Int64(value as i64),
                _ => ValueData::Int128(value),
            };
            Value::new(ty.clone(), data)?
        }
    })
}

#[allow(non_upper_case_globals)]
const Interval_MICROS_PER_DAY: i64 = pintaildb_common::types::Interval::MICROS_PER_DAY;

/// The state of `rows`, as a value of the layout `ty`.
pub fn from_rows(kind: Holistic, rows: &[Value], ty: &LogicalType) -> Result<Value> {
    write(&fold(kind, rows)?, ty)
}

/// The aggregates whose result is that of their rows folded into C++'s state, which takes the same room however many
/// rows there were.
pub(crate) fn folds(kind: Holistic) -> bool {
    use Holistic::*;
    matches!(
        kind,
        StddevSamp
            | StddevPop
            | VarSamp
            | VarPop
            | Sem
            | CovarPop
            | CovarSamp
            | Corr
            | Skewness
            | Kurtosis
            | KurtosisPop
            | Fsum
            | Favg
            | Product
            | RegrSlope
            | RegrIntercept
            | RegrR2
            | RegrSxx
            | RegrSyy
            | RegrSxy
            | RegrAvgX
            | RegrAvgY
            | RegrCount
            | ApproxCountDistinct
            | ApproxQuantile
            | AvgTimestamp
            | AvgTimeTz
            | AvgInterval
    )
}

/// How many rows a state that folds them gathers before it does, where there are `groups` of them: with many, the rows
/// would take more than what they fold to, unless that is a sketch or a digest.
pub(crate) fn fold_rows(kind: Holistic, groups: usize) -> usize {
    match kind {
        Holistic::ApproxCountDistinct | Holistic::ApproxQuantile => 256,
        _ if groups >= 1024 => 1,
        _ => 256,
    }
}

/// What the digest of an `approx_quantile` takes at most, its buffers grown to twice what they hold.
pub(crate) const DIGEST_BYTES: usize = 2 * 1200 * std::mem::size_of::<super::tdigest::Centroid>();

/// The values of an `approx_quantile` that a thread collects for a digest that takes them in order, all of them finite.
#[derive(Debug, Clone, Default)]
pub struct DigestInput {
    /// in order, in pieces of [`DigestInput::PIECE`] but for the last one, so that each can go once it was used
    pieces: Vec<Vec<f64>>,
    /// the fractions, once there was a row that is not NULL
    pub fractions: Option<Value>,
}

impl DigestInput {
    /// How many values a piece has.
    pub const PIECE: usize = 32 * super::tdigest::DIGEST_BLOCK;

    /// Adds values, all of them finite.
    pub fn extend_from_slice(&mut self, mut values: &[f64]) {
        while !values.is_empty() {
            let first = self.pieces.is_empty();
            if self.pieces.last().is_none_or(|piece| piece.len() == Self::PIECE) {
                // (a morsel may have only a few values)
                let room = if first {
                    values.len().min(Self::PIECE)
                } else {
                    Self::PIECE
                };
                self.pieces.push(Vec::with_capacity(room));
            }
            let Some(piece) = self.pieces.last_mut() else {
                return;
            };
            let (now, later) = values.split_at(values.len().min(Self::PIECE - piece.len()));
            if piece.capacity() < piece.len() + now.len() {
                let double = piece.len().max(now.len()).min(Self::PIECE - piece.len());
                piece.reserve_exact(double);
            }
            piece.extend_from_slice(now);
            values = later;
        }
    }

    /// How many values there are.
    pub fn count(&self) -> usize {
        self.pieces.iter().map(Vec::len).sum()
    }

    /// What the values take.
    pub fn bytes(&self) -> usize {
        self.pieces.iter().map(Vec::capacity).sum::<usize>() * size_of::<f64>()
    }

    /// Takes the values out.
    pub fn take_pieces(&mut self) -> Vec<Vec<f64>> {
        std::mem::take(&mut self.pieces)
    }
}

/// The digest of an `approx_quantile` that takes its values by whole blocks.
#[derive(Debug)]
pub struct OpenDigest(super::tdigest::TDigest);

impl Default for OpenDigest {
    fn default() -> Self {
        Self(super::tdigest::TDigest::new(DIGEST_COMPRESSION))
    }
}

impl OpenDigest {
    /// Adds a block of values that [`super::tdigest::sort_block`] sorted.
    pub fn fold_block(&mut self, block: &[f64]) {
        self.0.fold_block(block);
    }

    /// The state of the aggregate once `values`, fewer than a block, came too, `count` in all.
    pub fn close(mut self, values: &[f64], count: u64, fractions: Value) -> Folding {
        for &value in values {
            self.0.add_value(value);
        }
        Folding {
            kind: Holistic::ApproxQuantile,
            state: State::Digest(count, self.0, None),
            constants: Arc::new(vec![None, Some(fractions)]),
            rows: Vec::new(),
        }
    }
}

/// The state of an aggregate that [`folds`] once it had many rows: those before folded, and the last ones as they are.
/// Folded in their order, they give the state they give when folded all at once, to the last bit.
#[derive(Debug, Clone)]
pub struct Folding {
    kind: Holistic,
    state: State,
    /// what the arguments after the first are, which the rows carry (approx_quantile's fractions)
    constants: Arc<Vec<Option<Value>>>,
    rows: Vec<Value>,
}

impl Folding {
    pub fn new(kind: Holistic, rows: Vec<Value>) -> Result<Self> {
        let constants = match rows.first().map(Value::data) {
            Some(ValueData::Struct(values)) if kind == Holistic::ApproxQuantile => {
                values.iter().map(|v| Some(v.clone())).collect()
            }
            _ => Vec::new(),
        };
        Ok(Self {
            kind,
            state: fold(kind, &rows)?,
            constants: Arc::new(constants),
            rows: Vec::new(),
        })
    }

    /// The state of an `approx_quantile` before its first value, bound to `constants`, which takes values by
    /// [`Self::push_number`].
    pub fn digest(constants: Arc<Vec<Option<Value>>>) -> Self {
        Self {
            kind: Holistic::ApproxQuantile,
            state: empty(Holistic::ApproxQuantile),
            constants,
            rows: Vec::new(),
        }
    }

    /// `ApproxQuantileOperation::Operation`: adds a value that is finite as a double.
    pub fn push_number(&mut self, value: f64) {
        if let State::Digest(count, digest, _) = &mut self.state
            && value.is_finite()
        {
            digest.add_value(value);
            *count += 1;
        }
    }

    /// What the digest of an `approx_quantile` goes on from ([`OpenDigest::close`]): its processed values, those it has
    /// yet to process, how many there are of both, and the fractions.
    pub fn open_digest(self) -> Result<(OpenDigest, Vec<f64>, u64, Option<Value>)> {
        let State::Digest(count, mut digest, None) = self.state else {
            return Err(failure());
        };
        let values = digest.take_values().ok_or_else(failure)?;
        let fractions = self.constants.get(1).cloned().flatten();
        Ok((OpenDigest(digest), values, count, fractions))
    }

    /// The state of an `approx_count_distinct` before its first value, which takes values by [`Self::push_hashes`].
    /// `constants` are none, shared by all its states.
    pub fn sketch(constants: Arc<Vec<Option<Value>>>) -> Self {
        Self {
            kind: Holistic::ApproxCountDistinct,
            state: empty(Holistic::ApproxCountDistinct),
            constants,
            rows: Vec::new(),
        }
    }

    /// The state of an aggregate that [`takes_numbers`] or [`takes_pairs`] before its first row. `constants` are none,
    /// shared by all its states.
    pub fn numbers(kind: Holistic, constants: Arc<Vec<Option<Value>>>) -> Self {
        Self {
            kind,
            state: empty(kind),
            constants,
            rows: Vec::new(),
        }
    }

    /// Adds a row of one number to a state of [`Self::numbers`].
    #[inline]
    pub fn add_number(&mut self, input: f64) {
        add_number(&mut self.state, input);
    }

    /// Adds a row of two numbers to a state of [`Self::numbers`].
    #[inline]
    pub fn add_pair(&mut self, y: f64, x: f64) {
        add_pair(self.kind, &mut self.state, y, x);
    }

    /// The result of an aggregate of numbers whose rows are all in its state, if it is a DOUBLE or NULL.
    pub fn double_result(&self) -> Option<Option<f64>> {
        if !self.rows.is_empty() || !(takes_numbers(self.kind) || takes_pairs(self.kind)) {
            return None;
        }
        let result = finalize_state(self.kind, self.state.clone(), &LogicalType::DOUBLE, &self.constants).ok()?;
        match result.data() {
            ValueData::Double(value) => Some(Some(*value)),
            ValueData::Null => Some(None),
            _ => None,
        }
    }

    /// Combines an exported state into one of [`Self::numbers`]; a NULL is the empty state.
    pub fn add_state(&mut self, state: &Value) -> Result<()> {
        let source = read(self.kind, state)?;
        let target = std::mem::replace(&mut self.state, State::RegrCount(0));
        self.state = combine_states(self.kind, target, source, &[])?;
        Ok(())
    }

    /// [`Self::add_state`] of a sketch with these registers, which are valid.
    pub fn add_registers(&mut self, registers: &[u8; super::hyperloglog::M]) {
        if let State::Sketch(sketch) = &mut self.state {
            sketch.merge_registers(registers);
        }
    }

    /// The registers of an `approx_count_distinct`, if it is one with all its rows in the sketch.
    pub fn registers(&self) -> Option<[u8; super::hyperloglog::M]> {
        match &self.state {
            State::Sketch(sketch) if self.rows.is_empty() => Some(sketch.registers()),
            _ => None,
        }
    }

    /// `ApproxCountDistinctUpdateFunction`: adds the values with these hashes.
    #[inline]
    pub fn push_hashes(&mut self, hashes: impl IntoIterator<Item = u64>) {
        if let State::Sketch(sketch) = &mut self.state {
            sketch.insert_all(hashes);
        }
    }

    /// The result of an `approx_count_distinct`, if it is one with all its rows in the sketch.
    pub fn distinct_count(&self) -> Option<i64> {
        match &self.state {
            State::Sketch(sketch) if self.rows.is_empty() => Some(sketch.count()),
            _ => None,
        }
    }

    /// The state of a digest or sketch as bytes, for [`Self::from_sketch_bytes`]; `None` for the others.
    pub fn sketch_bytes(&self) -> Option<Vec<u8>> {
        match &self.state {
            _ if !self.rows.is_empty() => None,
            State::Digest(count, digest, None) => {
                let mut bytes = count.to_le_bytes().to_vec();
                bytes.extend(digest.write_bytes());
                Some(bytes)
            }
            State::Sketch(sketch) => Some(sketch.to_bytes()),
            _ => None,
        }
    }

    pub fn from_sketch_bytes(kind: Holistic, bytes: &[u8], constants: Arc<Vec<Option<Value>>>) -> Result<Self> {
        let state = match empty(kind) {
            State::Digest(..) => {
                let (count, digest) = bytes.split_first_chunk::<8>().ok_or_else(failure)?;
                let digest = super::tdigest::TDigest::from_bytes(DIGEST_COMPRESSION, digest).ok_or_else(failure)?;
                State::Digest(u64::from_le_bytes(*count), digest, None)
            }
            State::Sketch(_) => State::Sketch(super::hyperloglog::HyperLogLog::from_bytes(bytes).ok_or_else(failure)?),
            _ => return Err(failure()),
        };
        Ok(Self {
            kind,
            state,
            constants,
            rows: Vec::new(),
        })
    }

    /// What the arguments were bound to, which the first row gave.
    pub fn constants(&self) -> &Arc<Vec<Option<Value>>> {
        &self.constants
    }

    fn fold(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let state = std::mem::replace(&mut self.state, State::RegrCount(0));
        self.state = fold_more(self.kind, state, &self.rows)?;
        self.rows.clear();
        self.rows.shrink_to(256);
        Ok(())
    }

    /// Takes a row, and folds those it has once they are `fold_rows` ([`fold_rows`]).
    pub fn push(&mut self, row: Value, fold_rows: usize) -> Result<()> {
        if fold_rows == 1 && self.rows.is_empty() {
            let state = std::mem::replace(&mut self.state, State::RegrCount(0));
            self.state = fold_more(self.kind, state, std::slice::from_ref(&row))?;
            return Ok(());
        }
        self.rows.push(row);
        if self.rows.len() >= fold_rows {
            self.fold()?;
        }
        Ok(())
    }

    /// The state of these rows and then those of `other`.
    pub fn combine(&mut self, mut other: Self) -> Result<()> {
        self.fold()?;
        other.fold()?;
        let state = std::mem::replace(&mut self.state, State::RegrCount(0));
        self.state = combine_states(self.kind, state, other.state, &[])?;
        Ok(())
    }

    pub fn finish(&self, ty: &LogicalType) -> Result<Value> {
        if let Some(count) = self.distinct_count() {
            return Ok(Value::bigint(count));
        }
        if let (State::Digest(count, digest, None), []) = (&self.state, self.rows.as_slice()) {
            // as it would be read back from an exported state
            let mut digest = digest.clone();
            digest.compress();
            let (min, max) = (digest.min(), digest.max());
            let centroids = digest.processed().to_vec();
            let digest = super::tdigest::TDigest::from_parts(DIGEST_COMPRESSION, min, max, centroids);
            return finalize_state(self.kind, State::Digest(*count, digest, None), ty, &self.constants);
        }
        let layout = layout(self.kind, &[], ty).ok_or_else(failure)?;
        let state = write(&fold_more(self.kind, self.state.clone(), &self.rows)?, &layout)?;
        finalize(self.kind, &state, ty, &self.constants)
    }

    /// The state as an exported one, a value of `layout`, as [`from_rows`] gives it.
    pub fn export(&self, layout: &LogicalType) -> Result<Value> {
        write(&fold_more(self.kind, self.state.clone(), &self.rows)?, layout)
    }

    /// The state as a value, with what [`Self::from_value`] reads it back by.
    pub fn to_value(&self) -> Result<Value> {
        let layout = layout(self.kind, &[], &LogicalType::DOUBLE).ok_or_else(failure)?;
        let mut fields = vec![(
            "state".to_string(),
            write(&fold_more(self.kind, self.state.clone(), &self.rows)?, &layout)?,
        )];
        for (at, constant) in self.constants.iter().enumerate() {
            fields.push((format!("a{at}"), constant.clone().unwrap_or_else(Value::sql_null)));
        }
        Ok(Value::struct_value(fields))
    }

    /// The state as bytes, for [`Self::from_bytes`]; `None` for one that is not a fixed number of numbers.
    pub fn to_bytes(&self) -> Result<Option<Vec<u8>>> {
        let mut state = fold_more(self.kind, self.state.clone(), &self.rows)?;
        let mut bytes = Vec::new();
        let written = state.each_number(&mut |number| bytes.extend_from_slice(&number.to_le_bytes()));
        Ok(written.then_some(bytes))
    }

    pub fn from_bytes(kind: Holistic, bytes: &[u8]) -> Result<Self> {
        let mut state = empty(kind);
        let mut numbers = bytes.as_chunks::<8>().0.iter();
        let mut read = 0;
        let fixed = state.each_number(&mut |number| {
            *number = numbers.next().map_or(0, |bytes| u64::from_le_bytes(*bytes));
            read += 8;
        });
        if !fixed || read != bytes.len() {
            return Err(failure());
        }
        Ok(Self {
            kind,
            state,
            constants: Arc::default(),
            rows: Vec::new(),
        })
    }

    pub fn from_value(kind: Holistic, value: &Value) -> Result<Self> {
        let (state, constants) = fields(value)?.split_first().ok_or_else(failure)?;
        Ok(Self {
            kind,
            state: read(kind, state)?,
            constants: Arc::new(constants.iter().map(|constant| Some(constant.clone())).collect()),
            rows: Vec::new(),
        })
    }
}

/// `Combine`: the state of two states of the layout `ty`, `right` combined into `left`. `constants` are what the
/// arguments were bound to (string_agg's separator).
pub fn combine(
    kind: Holistic,
    left: &Value,
    right: &Value,
    ty: &LogicalType,
    constants: &[Option<Value>],
) -> Result<Value> {
    write(
        &combine_states(kind, read(kind, left)?, read(kind, right)?, constants)?,
        ty,
    )
}

/// The separator of `string_agg` in what its arguments were bound to.
pub(super) fn separator_of(constants: &[Option<Value>]) -> Result<String> {
    Ok(match constants.get(1) {
        Some(Some(separator)) => separator.try_to_string()?,
        Some(None) => String::new(),
        None => ",".to_string(),
    })
}

fn combine_states(kind: Holistic, mut target: State, source: State, constants: &[Option<Value>]) -> Result<State> {
    use Holistic::*;
    match (&mut target, source) {
        (State::Text(target), State::Text(source)) => {
            if let Some(source) = source {
                append(target, &source, &separator_of(constants)?);
            }
        }
        (State::Bits(target), State::Bits(source)) => {
            if let Some(source) = source {
                add_bits(kind, target, source)?;
            }
        }
        (State::TopK(target), State::TopK(source)) => match (target, source) {
            (_, None) => {}
            (Some(target), Some(source)) => target.combine(&source)?,
            (target, source) => *target = source,
        },
        (State::Bool(target), State::Bool(source)) => {
            if let Some(source) = source {
                let current = target.unwrap_or(kind == BoolAnd);
                *target = Some(if kind == BoolAnd {
                    current && source
                } else {
                    current || source
                });
            }
        }
        (State::Product(target), State::Product(source)) => {
            if let Some(source) = source {
                *target = Some(target.unwrap_or(1.0) * source);
            }
        }
        (State::Dev(target), State::Dev(source)) => target.combine(&source)?,
        (State::Covar(target), State::Covar(source)) => target.combine(&source)?,
        (State::Corr(covar, dev_x, dev_y), State::Corr(c, x, y)) => {
            covar.combine(&c)?;
            dev_x.combine(&x)?;
            dev_y.combine(&y)?;
        }
        (State::Moments(target, _), State::Moments(source, _)) => target.combine(&source)?,
        // `ArgMinMaxBase::Combine`
        (State::ArgExtreme(target), State::ArgExtreme(source)) => {
            if let Some((arg, by)) = source {
                let replace = match target {
                    None => true,
                    Some((_, current)) => current.is_null() || (!by.is_null() && better(kind, &by, current)?),
                };
                if replace {
                    *target = Some((arg, by));
                }
            }
        }
        (State::AvgDiscrete(count, sum), State::AvgDiscrete(c, v)) => {
            if kind == AvgTimestamp && c == INFINITE_COUNT {
                add_infinities(count, sum, v);
            } else if c != 0 && *count != INFINITE_COUNT {
                if *count == 0 {
                    *sum = 0;
                }
                *count = count
                    .checked_add(c)
                    .filter(|n| *n != INFINITE_COUNT)
                    .ok_or_else(overflow)?;
                *sum = sum.checked_add(v).ok_or_else(overflow)?;
            }
        }
        (State::AvgInterval(count, sum), State::AvgInterval(c, v)) => {
            *count += c;
            *sum = add_intervals(*sum, v)?;
        }
        (State::Buffer(target), State::Buffer(source)) => target.extend(source),
        (State::Sketch(target), State::Sketch(source)) => target.merge(&source),
        // `ApproxQuantileOperation::Combine`
        (State::Digest(count, digest, _), State::Digest(source_count, source, _)) => {
            if *count == 0 {
                // (as it is: merged, it would process values it still waits with)
                (*count, *digest) = (source_count, source);
            } else if source_count != 0 {
                *count = count.checked_add(source_count).ok_or_else(overflow)?;
                digest.merge(&source);
            }
        }
        (State::RegrCount(target), State::RegrCount(source)) => {
            *target = target.checked_add(source).ok_or_else(overflow)?;
        }
        (State::RegrAvg(sum, count), State::RegrAvg(s, c)) => {
            *sum += s;
            *count += c;
        }
        (State::RegrS(count, dev), State::RegrS(c, d)) => {
            *count = count.checked_add(c).ok_or_else(overflow)?;
            dev.combine(&d)?;
        }
        (State::RegrSxy(count, covar), State::RegrSxy(c, v)) => {
            covar.combine(&v)?;
            *count = count.checked_add(c).ok_or_else(overflow)?;
        }
        (State::RegrSlope(covar, var), State::RegrSlope(c, v)) => {
            covar.combine(&c)?;
            var.combine(&v)?;
        }
        (State::RegrIntercept(count, sum_x, sum_y, covar, var), State::RegrIntercept(n, sx, sy, c, v)) => {
            *count += n;
            *sum_x += sx;
            *sum_y += sy;
            covar.combine(&c)?;
            var.combine(&v)?;
        }
        (State::RegrR2(covar, dev_x, dev_y, var_x, var_y), State::RegrR2(c, dx, dy, vx, vy)) => {
            covar.combine(&c)?;
            dev_x.combine(&dx)?;
            dev_y.combine(&dy)?;
            var_x.combine(&vx)?;
            var_y.combine(&vy)?;
        }
        (State::Kahan(target), State::Kahan(source)) => {
            if let Some((value, err)) = source {
                let (summed, target_err) = target.get_or_insert((0.0, 0.0));
                kahan_add(value, summed, target_err);
                *target_err += err;
            }
        }
        (State::KahanAvg(count, summed, target_err), State::KahanAvg(c, value, err)) => {
            *count = count.checked_add(c).ok_or_else(overflow)?;
            kahan_add(value, summed, target_err);
            *target_err += err;
        }
        _ => return Err(failure()),
    }
    Ok(target)
}

/// `Finalize`: the result of the aggregate from a state of its layout; `constants` are what its arguments were bound
/// to (a quantile's fraction).
pub fn finalize(kind: Holistic, value: &Value, result: &LogicalType, constants: &[Option<Value>]) -> Result<Value> {
    finalize_state(kind, read(kind, value)?, result, constants)
}

fn finalize_state(kind: Holistic, state: State, result: &LogicalType, constants: &[Option<Value>]) -> Result<Value> {
    use Holistic::*;
    let null = || Value::null(result.clone());
    Ok(match state {
        State::Sketch(sketch) => Value::bigint(sketch.count()),
        // `ApproxQuantileScalarOperation::Finalize` and `ApproxQuantileListOperation::Finalize`
        State::Digest(0, ..) => null(),
        State::Digest(_, mut digest, fractions) => {
            let fractions = constants.get(1).cloned().flatten().or(fractions).ok_or_else(failure)?;
            digest.compress();
            // the fractions are FLOATs, as the bind data keeps them
            let mut at = |q: &Value, ty: &LogicalType| -> Result<Value> {
                let q = super::holistic::number_of(q).ok_or_else(failure)? as f32;
                decode_quantile_output(digest.quantile(f64::from(q)), ty)
            };
            match (result.id(), fractions.data()) {
                (LogicalTypeId::List, ValueData::List(items)) => {
                    let element = result.child_type().cloned().unwrap_or(LogicalType::DOUBLE);
                    let values = items.iter().map(|q| at(q, &element)).collect::<Result<Vec<_>>>()?;
                    Value::new(result.clone(), ValueData::List(values))?
                }
                _ => at(&fractions, result)?,
            }
        }
        State::Buffer(values) => {
            // the rows the quantile would have seen: the values, with the fraction it was bound to
            let rows: Vec<Value> = match constants.get(1).cloned().flatten() {
                Some(fraction) => values
                    .into_iter()
                    .map(|v| Value::struct_value(vec![("a0".into(), v), ("a1".into(), fraction.clone())]))
                    .collect(),
                None => values,
            };
            super::holistic::finish(kind, &rows, result)?
        }
        State::Bool(v) => v.map_or_else(null, Value::boolean),
        State::Bits(v) => match v {
            Some(bits) => bits.value(result)?,
            None => null(),
        },
        State::TopK(top) => match top.and_then(|top| top.top()) {
            Some(values) => Value::new(result.clone(), ValueData::List(values))?,
            None => null(),
        },
        State::Text(v) => v.map_or_else(null, Value::varchar),
        State::Product(v) => v.map_or_else(null, Value::double),
        State::Dev(dev) => dev.result(kind).map_or_else(null, Value::double),
        State::Covar(covar) => match kind {
            CovarPop if covar.count > 0 => Value::double(covar.co_moment / covar.count as f64),
            CovarSamp if covar.count > 1 => Value::double(covar.co_moment / (covar.count - 1) as f64),
            _ => null(),
        },
        State::Corr(covar, dev_x, dev_y) => corr_finalize(&covar, &dev_x, &dev_y).map_or_else(null, Value::double),
        State::ArgExtreme(state) => match state {
            Some((arg, _)) if !arg.is_null() => {
                if arg.logical_type() == result {
                    arg
                } else {
                    crate::execution::parquet::cast_value(&arg, result)?
                }
            }
            _ => null(),
        },
        State::AvgDiscrete(0, _) => null(),
        State::AvgDiscrete(INFINITE_COUNT, flags) if kind == AvgTimestamp => match flags {
            POSITIVE_INFINITY => Value::new(result.clone(), ValueData::Int64(i64::MAX))?,
            NEGATIVE_INFINITY => Value::new(result.clone(), ValueData::Int64(-i64::MAX))?,
            _ => null(),
        },
        State::AvgDiscrete(count, sum) => {
            // `DiscreteAverageOperation::Finalize`: rounded
            let count = i128::from(count);
            let (quotient, remainder) = (sum / count, sum % count);
            let average = quotient + i128::from(remainder > count / 2);
            let average = i64::try_from(average).map_err(|_| overflow())?;
            if kind == AvgTimeTz {
                use pintaildb_common::types::{Time, TimeTz};
                Value::time_tz(TimeTz::new(Time(average), 0))
            } else {
                Value::new(result.clone(), ValueData::Int64(average))?
            }
        }
        State::AvgInterval(0, _) => null(),
        State::AvgInterval(count, sum) => Value::interval(average_interval(sum, count)),
        State::RegrCount(count) => {
            // `RegrCountFunction::Finalize`: into the UINTEGER the aggregate gives
            let count = u32::try_from(count).map_err(|_| {
                Error::new(
                    ErrorKind::OutOfRange,
                    format!("regr_count result {count} does not fit in the result type"),
                )
            })?;
            Value::new(result.clone(), ValueData::UInt32(count))?
        }
        State::RegrAvg(_, 0) => null(),
        State::RegrAvg(sum, count) => Value::double(sum / count as f64),
        State::RegrS(_, dev) if dev.count == 0 => null(),
        State::RegrS(count, dev) => {
            u32::try_from(count).map_err(|_| {
                Error::new(
                    ErrorKind::OutOfRange,
                    format!("regr_count result {count} does not fit in the result type"),
                )
            })?;
            Value::double(count as f64 * dev.variance())
        }
        State::RegrSxy(_, covar) if covar.count == 0 => null(),
        State::RegrSxy(count, covar) => Value::double(count as f64 * (covar.co_moment / covar.count as f64)),
        State::RegrSlope(covar, var) => slope_finalize(&covar, &var).map_or_else(null, Value::double),
        State::RegrIntercept(0, ..) => null(),
        State::RegrIntercept(count, sum_x, sum_y, covar, var) => match slope_finalize(&covar, &var) {
            None => null(),
            Some(slope) if slope.is_nan() => null(),
            Some(slope) => Value::double(sum_y / count as f64 - slope * (sum_x / count as f64)),
        },
        State::RegrR2(covar, dev_x, dev_y, var_x, var_y) => {
            if var_x.variance() == 0.0 {
                null()
            } else if var_y.variance() == 0.0 {
                Value::double(1.0)
            } else {
                corr_finalize(&covar, &dev_x, &dev_y).map_or_else(null, |r| Value::double(r.powi(2)))
            }
        }
        State::Moments(m, false) => {
            // `SkewnessOperation::Finalize`
            if m.n <= 2 || m.m2 <= 0.0 {
                return Ok(null());
            }
            let n = m.n as f64;
            let g1 = n.sqrt() * (m.m3 / m.m2) / m.m2.sqrt();
            let target = (n * (n - 1.0)).sqrt() / (n - 2.0) * g1;
            if !target.is_finite() {
                return Err(Error::new(ErrorKind::OutOfRange, "SKEW is out of range!"));
            }
            Value::double(target)
        }
        State::Moments(m, true) => {
            // `KurtosisOperation::Finalize`
            let bias_corrected = kind == Kurtosis;
            if m.n <= 1 || (bias_corrected && m.n <= 3) || m.m2 <= 0.0 {
                return Ok(null());
            }
            let n = m.n as f64;
            let ratio = n * (m.m4 / m.m2) / m.m2;
            let target = if bias_corrected {
                (n - 1.0) * ((n + 1.0) * ratio - 3.0 * (n - 1.0)) / ((n - 2.0) * (n - 3.0))
            } else {
                ratio - 3.0
            };
            if !target.is_finite() {
                return Err(Error::new(ErrorKind::OutOfRange, "Kurtosis is out of range!"));
            }
            Value::double(target)
        }
        State::Kahan(v) => v.map_or_else(null, |(summed, err)| Value::double(kahan_finalize(summed, err))),
        State::KahanAvg(0, ..) => null(),
        State::KahanAvg(count, summed, err) => Value::double(kahan_finalize(summed, err) / count as f64),
    })
}
