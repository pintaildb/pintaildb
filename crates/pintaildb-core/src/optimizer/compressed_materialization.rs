// Ported from cpp-baseline/src/optimizer/compressed_materialization.cpp,
// cpp-baseline/src/optimizer/compressed_materialization/compress_order.cpp,
// cpp-baseline/src/optimizer/compressed_materialization/compress_aggregate.cpp and
// cpp-baseline/src/function/scalar/compressed_materialization/compress_integral.cpp @ rust-port-baseline
//
//! `CompressedMaterialization` (`COMPRESSED_MATERIALIZATION`): an operator that materializes its
//! input (an ORDER BY, the groups of an aggregate) does so on narrower values where the statistics
//! say they fit. A projection below it compresses, one above it restores: an INTEGER of 300..309 is
//! `__internal_compress_integral_utinyint(i, 300)` below and
//! `__internal_decompress_integral_integer(c, 300)` above; one of 1..100 is `CAST(i AS TINYINT)`.
//!
//! C++ runs this inside statistics propagation, operator by operator from the leaves up. Here it
//! runs after it, on the statistics it found, at the same point of the optimizer, and rebinds what
//! is above each operator it compressed as `RebindAncestors` does.
//!
//! A VARCHAR shorter than an integral type is that integer, its bytes from the most significant one
//! down and its length in the least significant one: `__internal_compress_string_uinteger(s)`,
//! and `__internal_decompress_string(c)` above.
//!
//! A GEOMETRY of POINT-XY values only is their two coordinates as a `UHUGEINT`.
//!
//! Ported: integral, VARCHAR and POINT-XY GEOMETRY columns of ORDER BY, DISTINCT, the groups of an
//! aggregate and the build side and keys of a comparison join. Not yet: VARIANT columns, whose
//! shredded statistics pintail does not read from a database file.

use super::common_subplan::{max_table_index, visit_bindings};
use super::statistics::StatisticsMap;
use crate::catalog::ColumnStatistics;
use crate::planner::expression::{BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{GroupRanges, LogicalOperator, LogicalOperatorKind as K, PerfectHashGroup};
use pintaildb_common::Result;
use pintaildb_common::executor;
use pintaildb_common::types::{LogicalType, LogicalTypeId, NativeType, StringT};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{DataChunk, Vector};
use std::collections::{HashMap, HashSet};

/// `CompressedMaterialization::Compress` over the plan.
pub fn compress(plan: &mut LogicalOperator, statistics: &mut StatisticsMap, perfect_ht_threshold: u64) {
    let mut next = max_table_index(plan) + 1;
    let mut pass = Pass {
        statistics,
        next: &mut next,
        ranges: HashMap::new(),
        narrowed_above: Vec::new(),
        perfect_ht_threshold,
    };
    pass.visit(plan);
    drop_round_trips(plan, statistics, &mut next);
}

/// Where a projection that compresses sits on the one that restored the same column of the same compressed values (an
/// aggregate above an aggregate, or a sort above one), passes the compressed column through both instead. C++ restores
/// the column and compresses it again (TPC-H Q16: `p_brand` of every distinct group, for the aggregate above).
fn drop_round_trips(plan: &mut LogicalOperator, statistics: &mut StatisticsMap, next: &mut usize) {
    for child in &mut plan.children {
        drop_round_trips(child, statistics, next);
    }
    let K::Projection { expressions: above, .. } = &mut plan.kind else {
        return;
    };
    let [below] = plan.children.as_mut_slice() else {
        return;
    };
    let K::Projection {
        table_index,
        expressions: restored,
    } = &mut below.kind
    else {
        return;
    };
    let before = *table_index;
    // the columns of `below` that the projection above reads, how often
    let mut reads = vec![0usize; restored.len()];
    for expr in above.iter_mut() {
        expr.walk_mut(&mut |e| {
            if let BoundExprKind::ColumnRef { binding, depth: 0 } = &e.kind
                && binding.table_index == before
            {
                reads[binding.column_index] += 1;
            }
        });
    }
    let mut passed = vec![false; restored.len()];
    for expr in above.iter_mut() {
        let Some(BoundExprKind::ColumnRef { binding, depth: 0 }) = compression_input(expr).map(|input| &input.kind)
        else {
            continue;
        };
        let binding = *binding;
        // a column read elsewhere too is needed as it was
        if binding.table_index != before || reads[binding.column_index] != 1 {
            continue;
        }
        let Some(compressed) = round_trip(expr, &restored[binding.column_index]) else {
            continue;
        };
        *expr = BoundExpr::column_ref(binding, compressed.return_type.clone(), "");
        restored[binding.column_index] = compressed;
        passed[binding.column_index] = true;
    }
    if !passed.contains(&true) {
        return;
    }
    // a new table index: the statistics of columns above can still be those of a column restored here, by its binding,
    // which are not those of the compressed values it has now
    *table_index = *next;
    *next += 1;
    let after = *table_index;
    for (column, _) in passed.iter().enumerate().filter(|&(_, passed)| !passed) {
        statistics.copy(ColumnBinding::new(before, column), ColumnBinding::new(after, column));
    }
    for expr in above.iter_mut() {
        expr.walk_mut(&mut |e| {
            if let BoundExprKind::ColumnRef { binding, depth: 0 } = &mut e.kind
                && binding.table_index == before
            {
                binding.table_index = after;
            }
        });
    }
}

/// What `expr` compresses, when it is an expression [`integral_compress`] or [`string_compress`] makes.
fn compression_input(expr: &BoundExpr) -> Option<&BoundExpr> {
    match &expr.kind {
        BoundExprKind::Cast { child, .. } if expr.is_compressed_cast() => Some(child),
        BoundExprKind::Function { function, children, .. }
            if function.name.starts_with("__internal_compress_string_")
                || function.name.starts_with("__internal_compress_integral_") =>
        {
            children.first()
        }
        _ => None,
    }
}

/// The compressed values `restored` restores, when `compress` compresses its column to just those again.
fn round_trip(compress: &BoundExpr, restored: &BoundExpr) -> Option<BoundExpr> {
    let same_offset = |a: &BoundExpr, b: &BoundExpr| match (&a.kind, &b.kind) {
        (BoundExprKind::Constant(a), BoundExprKind::Constant(b)) => !a.is_null() && a == b,
        _ => false,
    };
    let compressed = match (&compress.kind, &restored.kind) {
        (BoundExprKind::Cast { .. }, BoundExprKind::Cast { child, .. }) if restored.is_compressed_cast() => child,
        (
            BoundExprKind::Function { children: to, .. },
            BoundExprKind::Function {
                function,
                children: from,
                ..
            },
        ) => match (to.as_slice(), from.as_slice()) {
            ([_], [compressed]) if function.name == "__internal_decompress_string" => compressed,
            ([_, to], [compressed, from])
                if function.name.starts_with("__internal_decompress_integral_") && same_offset(to, from) =>
            {
                compressed
            }
            _ => return None,
        },
        _ => return None,
    };
    (compressed.return_type == compress.return_type).then(|| compressed.clone())
}

struct Pass<'a> {
    statistics: &'a mut StatisticsMap,
    next: &'a mut usize,
    /// the range of each compressed column a compressing projection outputs, where it is known
    ranges: HashMap<ColumnBinding, (i128, i128)>,
    /// the columns that the operators above the one being compressed narrowed
    narrowed_above: Vec<ColumnBinding>,
    /// `perfect_ht_threshold`
    perfect_ht_threshold: u64,
}

/// How a column was compressed (`CompressedMaterializationType`).
#[derive(Clone)]
enum Compression {
    /// a value-preserving cast to a narrower integral type
    Cast,
    /// `__internal_compress_integral_*` of the offset from `min`
    Offset(Value),
    /// `__internal_compress_string_*`
    String,
    /// `__internal_compress_geometry_point`
    GeometryPoint,
    /// a cast of a fully shredded VARIANT to the type it is shredded on, compressed further or not
    Variant(LogicalType, Option<Box<Compression>>),
}

/// `CompressExpression`.
struct Compressed {
    expression: BoundExpr,
    how: Compression,
    /// the smallest and largest value of the compressed column, where its statistics tell (the `stats` of C++'s
    /// `CompressExpression`), for the perfect hash aggregate of its groups
    range: Option<(i128, i128)>,
}

fn replace(kind: &mut K, map: &HashMap<ColumnBinding, (ColumnBinding, LogicalType)>, set_type: bool) {
    // the bindings, and with them the types where the compressed operator reads them
    let walk = |expr: &mut BoundExpr| {
        expr.walk_mut(&mut |e| {
            if let BoundExprKind::ColumnRef { binding, depth: 0 } = &mut e.kind
                && let Some((to, ty)) = map.get(binding)
            {
                *binding = *to;
                if set_type {
                    e.return_type = ty.clone();
                }
            }
        });
    };
    let mut probe = LogicalOperator::new(std::mem::replace(kind, K::CrossProduct), Vec::new());
    for expr in probe.expressions_mut() {
        walk(expr);
    }
    // a join's keys are not among its expressions: they compare the compressed columns, of their types, which the
    // join filters on its probe side are made for
    if let K::Join { conditions, .. } = &mut probe.kind {
        for condition in conditions {
            walk(&mut condition.left);
            walk(&mut condition.right);
        }
    }
    *kind = probe.kind;
    visit_bindings(kind, &mut |binding, depth| {
        if depth == 0
            && let Some((to, _)) = map.get(binding)
        {
            *binding = *to;
        }
    });
}

fn collect(expr: &BoundExpr, out: &mut HashSet<ColumnBinding>) {
    expr.clone().walk_mut(&mut |e| {
        if let BoundExprKind::ColumnRef { binding, depth: 0 } = &e.kind {
            out.insert(*binding);
        }
    });
}

impl Pass<'_> {
    fn take(&mut self) -> usize {
        let index = *self.next;
        *self.next += 1;
        index
    }

    /// The operators from the leaves up; gives the bindings that changed, which the operators
    /// above read from now on.
    fn visit(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        let mut changed = HashMap::new();
        let above = self.narrowed_above.len();
        self.narrow_below(&op.kind);
        for child in &mut op.children {
            changed.extend(self.visit(child));
        }
        self.narrowed_above.truncate(above);
        if !changed.is_empty() {
            let typed = changed.iter().map(|(k, v)| (*k, (*v, LogicalType::SQLNULL))).collect();
            replace(&mut op.kind, &typed, false);
        }
        let new = match op.kind {
            K::Order { .. } => self.compress_order(op),
            K::Aggregate { .. } => self.compress_aggregate(op),
            K::Distinct { .. } => self.compress_distinct(op),
            // a MARK join's right side keeps its bindings while it changes type
            K::Join { .. } => self.compress_comparison_join(op),
            _ => HashMap::new(),
        };
        // a binding a lower operator moved and this one moved again is read above under this one's: without that,
        // an operator above a chain of compressed joins reads a binding that is gone
        for to in changed.values_mut() {
            if let Some(again) = new.get(to) {
                *to = *again;
            }
        }
        changed.extend(new);
        changed
    }

    /// Notes the columns whose statistics `kind` narrows: what is below it still sees the values it leaves out. C++
    /// compresses while the statistics go up the plan, so that they are never narrower than that.
    fn narrow_below(&mut self, kind: &K) {
        let mut columns = HashSet::new();
        match kind {
            K::Filter { expressions } => expressions.iter().for_each(|e| collect(e, &mut columns)),
            K::Join {
                conditions, predicate, ..
            } => {
                for condition in conditions {
                    collect(&condition.left, &mut columns);
                    collect(&condition.right, &mut columns);
                }
                // the filter a join puts below it for the range of a key holds from there on
                columns.retain(|c| self.statistics.is_unfiltered(*c));
                if let Some(predicate) = predicate {
                    collect(predicate, &mut columns);
                }
            }
            _ => return,
        }
        for column in columns {
            self.narrowed_above.push(self.statistics.base_of(column));
        }
    }

    /// What is known of the values of `binding` at the operator being compressed.
    fn known(&mut self, binding: ColumnBinding) -> ColumnStatistics {
        if self.statistics.is_unfiltered(binding) || self.narrowed_above.contains(&self.statistics.base_of(binding)) {
            return self.statistics.before_narrowing(binding);
        }
        self.statistics.get(binding)
    }

    /// `CompressOrder`: every column passes through the sort, so every one it does not order by an
    /// expression can be compressed.
    fn compress_order(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        let K::Order { orders } = &op.kind else { unreachable!() };
        let mut referenced = HashSet::new();
        for order in orders {
            if !matches!(order.expr.kind, BoundExprKind::ColumnRef { depth: 0, .. }) {
                collect(&order.expr, &mut referenced);
            }
        }
        let child = &op.children[0];
        let can: Vec<bool> = child
            .column_bindings()
            .iter()
            .map(|b| !referenced.contains(b))
            .collect();
        self.create_projections(op, &[can], &HashMap::new())
    }

    /// `CompressAggregate`: the columns that are only groups.
    fn compress_aggregate(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        let K::Aggregate {
            groups,
            aggregates,
            grouping_sets,
            grouping_functions,
            ..
        } = &op.kind
        else {
            unreachable!()
        };
        if groups.is_empty() || grouping_sets.len() > 1 || !grouping_functions.is_empty() {
            return HashMap::new();
        }
        let mut group_bindings = HashSet::new();
        let mut referenced = HashSet::new();
        for group in groups {
            match group.kind {
                BoundExprKind::ColumnRef { binding, depth: 0 } => {
                    // a duplicate group is not compressed
                    if !group_bindings.insert(binding) {
                        return HashMap::new();
                    }
                }
                _ => collect(group, &mut referenced),
            }
        }
        // what the aggregates read stays
        for aggregate in aggregates {
            for child in aggregate
                .children
                .iter()
                .chain(&aggregate.filter)
                .chain(&aggregate.distinct_key)
            {
                collect(child, &mut referenced);
            }
            for (order, _) in &aggregate.order_by {
                if !matches!(order.kind, BoundExprKind::ColumnRef { depth: 0, .. }) {
                    collect(order, &mut referenced);
                }
            }
        }
        // the columns the aggregate does not read cannot be read above it
        let can: Vec<bool> = op.children[0]
            .column_bindings()
            .iter()
            .map(|b| group_bindings.contains(b) && !referenced.contains(b))
            .collect();
        // a VARIANT the binder wrapped in `variant_comparator` is compressed where it is grouped by
        // (`GetVariantWrapperStats`), and the comparator restored above
        let mut in_place: Vec<(usize, Compression, BoundExpr)> = Vec::new();
        if let K::Aggregate { groups, .. } = &mut op.kind {
            for (g, group) in groups.iter_mut().enumerate() {
                let Some(binding) = variant_wrapper_column(group) else {
                    continue;
                };
                let stats = self.known(binding);
                let BoundExprKind::Function { children, .. } = &group.kind else {
                    unreachable!("a wrapper")
                };
                if let Some(compressed) = variant_compress(children[0].clone(), &stats) {
                    let wrapper = std::mem::replace(group, compressed.expression);
                    in_place.push((g, compressed.how, wrapper));
                }
            }
        }
        let mut changed = self.create_projections(op, &[can], &HashMap::new());
        if !changed.is_empty() {
            self.update_perfect_hash(op);
        }
        if in_place.is_empty() {
            return changed;
        }
        let restore_wrapped = |input: BoundExpr, how: &Compression, wrapper: &BoundExpr| {
            let mut wrapper = wrapper.clone();
            if let BoundExprKind::Function { children, .. } = &mut wrapper.kind {
                children[0] = restore(input, how, &children[0].return_type.clone());
            }
            wrapper
        };
        if changed.is_empty() {
            // nothing else was compressed: a projection above restores the groups
            let outputs = op.column_bindings();
            let types = op.types();
            let index = self.take();
            let expressions = outputs
                .iter()
                .zip(&types)
                .enumerate()
                .map(|(at, (binding, ty))| {
                    let input = BoundExpr::column_ref(*binding, ty.clone(), "");
                    match in_place.iter().find(|(g, ..)| *g == at) {
                        Some((_, how, wrapper)) => restore_wrapped(input, how, wrapper),
                        None => input,
                    }
                })
                .collect();
            let aggregate = std::mem::replace(op, LogicalOperator::new(K::CrossProduct, Vec::new()));
            *op = LogicalOperator::new(
                K::Projection {
                    table_index: index,
                    expressions,
                },
                vec![aggregate],
            );
            for (at, before) in outputs.iter().enumerate() {
                let after = ColumnBinding::new(index, at);
                self.statistics.copy(*before, after);
                changed.insert(*before, after);
            }
            return changed;
        }
        // the restoring projection the other groups have restores these too
        if let K::Projection { expressions, .. } = &mut op.kind {
            for (g, how, wrapper) in &in_place {
                let input = expressions[*g].clone();
                expressions[*g] = restore_wrapped(input, how, wrapper);
            }
        }
        changed
    }

    /// `UpdateAggregateStats`, and with it `CanUsePerfectHashAggregate`: compressed groups have the ranges of
    /// their compressed values, which can be small enough for a perfect hash table where the columns they
    /// compress (strings, wide integers) were not. `op` is the aggregate, or the restoring projection above it.
    fn update_perfect_hash(&mut self, op: &mut LogicalOperator) {
        let aggregate = match op.kind {
            K::Aggregate { .. } => op,
            K::Projection { .. } => &mut op.children[0],
            _ => return,
        };
        let K::Aggregate {
            groups,
            aggregates,
            perfect_hash,
            ..
        } = &mut aggregate.kind
        else {
            return;
        };
        // groups the statistics found a range for have their compressed one now: the ranges are what the aggregate
        // sees, and the operator stays perfect hash when the compressed groups have none
        if groups.is_empty() || aggregates.iter().any(|a| a.distinct) {
            return;
        }
        // the range of a hash aggregate's group is of the values it had before: it has its new one's, or none
        let most_rows = perfect_hash.as_ref().and_then(|ranges| ranges.most_rows);
        perfect_hash.take_if(|ranges| !ranges.perfect);
        let mut ranges = Vec::with_capacity(groups.len());
        for group in groups.iter() {
            let Some(range) = self.perfect_hash_group(group) else {
                return;
            };
            ranges.push(range);
        }
        if let Some(ranges) = GroupRanges::new(ranges, self.perfect_ht_threshold, most_rows)
            && (ranges.perfect || perfect_hash.is_none())
        {
            *perfect_hash = Some(ranges);
        }
    }

    /// The range of a group in a perfect hash table (`RequiredBitsForValue` of its range, plus one for NULL and
    /// one to count from one), as the statistics propagation works them out.
    fn perfect_hash_group(&mut self, group: &BoundExpr) -> Option<PerfectHashGroup> {
        use pintaildb_common::types::PhysicalType::*;
        let BoundExprKind::ColumnRef { binding, depth: 0 } = group.kind else {
            return None;
        };
        let ty = &group.return_type;
        let physical = ty.physical_type();
        if !matches!(
            physical,
            Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64
        ) {
            return None;
        }
        let known = self.ranges.get(&binding).copied().or_else(|| {
            let stats = self.known(binding);
            stats.min.as_ref()?.as_i128().zip(stats.max.as_ref()?.as_i128())
        });
        let (min, max) = match known {
            Some(range) => range,
            None if matches!(physical, Int8 | Int16 | UInt8 | UInt16) => bounds(ty)?,
            None => return None,
        };
        if max < min {
            return None;
        }
        let range = u64::try_from(max.checked_sub(min)?).ok()?;
        if range >= i32::MAX as u64 {
            return None;
        }
        Some(PerfectHashGroup {
            min,
            bits: 64 - (range + 2).leading_zeros(),
        })
    }

    /// `CreateProjections`: a compressing projection below each child of `op` that has a column to
    /// compress, and a restoring one above it. `can[c][i]`: column `i` of child `c` may be
    /// compressed; `overrides` are the statistics to compress a column by in place of its own.
    fn create_projections(
        &mut self,
        op: &mut LogicalOperator,
        can: &[Vec<bool>],
        overrides: &HashMap<ColumnBinding, ColumnStatistics>,
    ) -> HashMap<ColumnBinding, ColumnBinding> {
        // per child: its compressing projection's index, and how each column is compressed
        #[allow(
            clippy::type_complexity,
            reason = "per child: its table index, compressions and types"
        )]
        let mut children: Vec<Option<(usize, Vec<Option<Compression>>, Vec<LogicalType>)>> = Vec::new();
        let outputs_before = op.column_bindings();
        let mut below: HashMap<ColumnBinding, (ColumnBinding, LogicalType)> = HashMap::new();
        for (c, child_can) in can.iter().enumerate() {
            let child = &op.children[c];
            let (bindings, types) = (child.column_bindings(), child.types());
            let mut how = Vec::new();
            let mut expressions = Vec::new();
            let mut ranges = Vec::new();
            for (i, (&binding, ty)) in bindings.iter().zip(&types).enumerate() {
                let input = BoundExpr::column_ref(binding, ty.clone(), "");
                let stats =
                    child_can[i].then(|| overrides.get(&binding).cloned().unwrap_or_else(|| self.known(binding)));
                let compress = |s: &ColumnStatistics| {
                    integral_compress(input.clone(), s)
                        .or_else(|| string_compress(input.clone(), s))
                        .or_else(|| geometry_compress(input.clone(), s))
                        .or_else(|| variant_compress(input.clone(), s))
                };
                match stats.as_ref().and_then(compress) {
                    Some(compressed) => {
                        how.push(Some(compressed.how));
                        expressions.push(compressed.expression);
                        ranges.push(compressed.range);
                    }
                    None => {
                        how.push(None);
                        expressions.push(input);
                        ranges.push(None);
                    }
                }
            }
            if how.iter().all(Option::is_none) {
                children.push(None);
                continue;
            }
            let index = self.take();
            for (i, range) in ranges.into_iter().enumerate() {
                if let Some(range) = range {
                    self.ranges.insert(ColumnBinding::new(index, i), range);
                }
            }
            for (i, (b, e)) in bindings.iter().zip(&expressions).enumerate() {
                below.insert(*b, (ColumnBinding::new(index, i), e.return_type.clone()));
            }
            let input = std::mem::replace(&mut op.children[c], LogicalOperator::new(K::CrossProduct, Vec::new()));
            op.children[c] = LogicalOperator::new(
                K::Projection {
                    table_index: index,
                    expressions,
                },
                vec![input],
            );
            children.push(Some((index, how, types)));
        }
        if children.iter().all(Option::is_none) {
            return HashMap::new();
        }
        // the operator reads the compressed columns, with their types
        replace(&mut op.kind, &below, true);
        // which of its outputs are compressed columns: those of an ORDER BY, a DISTINCT and a join
        // are their inputs', an aggregate's groups the columns they read
        let outputs = op.column_bindings();
        let output_types = op.types();
        let mut restore_of: HashMap<ColumnBinding, (Compression, LogicalType)> = HashMap::new();
        let compressed_column = |binding: ColumnBinding| {
            children
                .iter()
                .flatten()
                .find(|(index, ..)| *index == binding.table_index)
                .and_then(|(_, how, types)| {
                    how[binding.column_index]
                        .clone()
                        .map(|h| (h, types[binding.column_index].clone()))
                })
        };
        match &op.kind {
            K::Aggregate {
                group_index, groups, ..
            } => {
                for (g, group) in groups.iter().enumerate() {
                    if let BoundExprKind::ColumnRef { binding, depth: 0 } = group.kind
                        && let Some(restore) = compressed_column(binding)
                    {
                        restore_of.insert(ColumnBinding::new(*group_index, g), restore);
                    }
                }
            }
            _ => {
                for binding in &outputs {
                    if let Some(restore) = compressed_column(*binding) {
                        restore_of.insert(*binding, restore);
                    }
                }
            }
        }
        // above: the operator's columns as they were
        let decompress_index = self.take();
        let restored: Vec<BoundExpr> = outputs
            .iter()
            .zip(&output_types)
            .map(|(binding, ty)| {
                let input = BoundExpr::column_ref(*binding, ty.clone(), "");
                match restore_of.get(binding) {
                    Some((how, original)) => restore(input, how, original),
                    None => input,
                }
            })
            .collect();
        let materializing = std::mem::replace(op, LogicalOperator::new(K::CrossProduct, Vec::new()));
        *op = LogicalOperator::new(
            K::Projection {
                table_index: decompress_index,
                expressions: restored,
            },
            vec![materializing],
        );
        // what is above reads the restored columns, which have the statistics the columns had
        let mut changed = HashMap::new();
        for (i, before) in outputs_before.iter().enumerate() {
            let after = ColumnBinding::new(decompress_index, i);
            self.statistics.copy(*before, after);
            changed.insert(*before, after);
        }
        changed
    }

    /// `CompressDistinct`: every column passes through, so every one it does not deduplicate on
    /// by an expression can be compressed.
    fn compress_distinct(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        let K::Distinct { targets, orders, .. } = &op.kind else {
            unreachable!()
        };
        let mut referenced = HashSet::new();
        for target in targets.iter().chain(orders.iter().map(|o| &o.expr)) {
            if !matches!(target.kind, BoundExprKind::ColumnRef { depth: 0, .. }) {
                collect(target, &mut referenced);
            }
        }
        let can = vec![
            op.children[0]
                .column_bindings()
                .iter()
                .map(|b| !referenced.contains(b))
                .collect(),
        ];
        self.create_projections(op, &can, &HashMap::new())
    }

    /// `CompressComparisonJoin`: the columns of the build side that only pass through, and the keys
    /// of a join on one pair of columns, both compressed by their merged statistics so that they
    /// still compare. The probe side streams, so its other columns stay.
    fn compress_comparison_join(&mut self, op: &mut LogicalOperator) -> HashMap<ColumnBinding, ColumnBinding> {
        // `TryCompressVariantComparisonJoinKey`: a join of two VARIANTs fully shredded on integral types
        // compares them as integers of a type both fit in
        let has_variant = op
            .children
            .iter()
            .any(|c| c.types().iter().any(|t| t.id() == LogicalTypeId::Variant));
        let mut lowered = HashSet::new();
        if let K::Join { conditions, .. } = &mut op.kind
            && conditions.len() == 1
            && matches!(
                conditions[0].comparison,
                pintaildb_parser::ast::ComparisonOp::Equal | pintaildb_parser::ast::ComparisonOp::NotDistinctFrom
            )
        {
            let condition = &mut conditions[0];
            let key = |expr: &BoundExpr, pass: &mut Self| {
                let binding = variant_wrapper_column(expr)?;
                let (shredded, _) = super::variant_statistics::compress_info(&pass.known(binding))?;
                shredded.is_integral().then_some((binding, shredded))
            };
            if let (Some((l, left)), Some((r, right))) = (key(&condition.left, self), key(&condition.right, self))
                && let Some(target) = crate::function::combine_types::try_max_logical_type(&left, &right)
                && target.is_integral()
            {
                let cast = |expr: &BoundExpr, shredded: &LogicalType| {
                    let BoundExprKind::Function { children, .. } = &expr.kind else {
                        unreachable!("a wrapper")
                    };
                    let cast = children[0].clone().cast_to(shredded, false);
                    if *shredded == target {
                        cast
                    } else {
                        cast.cast_to(&target, false)
                    }
                };
                condition.left = cast(&condition.left, &left);
                condition.right = cast(&condition.right, &right);
                lowered.insert(l);
                lowered.insert(r);
            }
        }
        let K::Join {
            conditions, predicate, ..
        } = &op.kind
        else {
            unreachable!()
        };
        // release builds only compress large build sides that the join does not multiply much, unless
        // VARIANTs are joined
        let build = super::join_order::estimated_cardinality(&op.children[1]);
        if !has_variant && build < JOIN_BUILD_CARDINALITY_THRESHOLD {
            return HashMap::new();
        }
        if !has_variant && op.children[1].types().len() < JOIN_BUILD_COLUMN_COUNT_THRESHOLD {
            let joined = super::join_order::estimated_cardinality(op);
            if joined as f64 / build as f64 > JOIN_CARDINALITY_RATIO_THRESHOLD {
                return HashMap::new();
            }
        }
        let mut referenced = lowered;
        if let Some(predicate) = predicate {
            collect(predicate, &mut referenced);
        }
        let mut probe_keys = HashSet::new();
        let mut overrides = HashMap::new();
        for condition in conditions {
            if conditions.len() == 1
                && let (
                    BoundExprKind::ColumnRef { binding: l, depth: 0 },
                    BoundExprKind::ColumnRef { binding: r, depth: 0 },
                ) = (&condition.left.kind, &condition.right.kind)
                && !referenced.contains(l)
                && !referenced.contains(r)
            {
                // both by the same statistics, or the comparisons fail
                let (left, right) = (self.known(*l), self.known(*r));
                let merged = merge(&left, &right);
                let compresses = integral_compress(condition.left.clone(), &merged)
                    .or_else(|| string_compress(condition.left.clone(), &merged))
                    .is_some();
                if compresses && condition.left.return_type == condition.right.return_type {
                    overrides.insert(*l, merged.clone());
                    overrides.insert(*r, merged);
                    probe_keys.insert(*l);
                    continue;
                }
            }
            collect(&condition.left, &mut referenced);
            collect(&condition.right, &mut referenced);
        }
        let probe: Vec<bool> = op.children[0]
            .column_bindings()
            .iter()
            .map(|b| probe_keys.contains(b))
            .collect();
        let build: Vec<bool> = op.children[1]
            .column_bindings()
            .iter()
            .map(|b| !referenced.contains(b))
            .collect();
        self.create_projections(op, &[probe, build], &overrides)
    }
}

/// `JOIN_BUILD_CARDINALITY_THRESHOLD`, `JOIN_BUILD_COLUMN_COUNT_THRESHOLD` and
/// `JOIN_CARDINALITY_RATIO_THRESHOLD` (release builds).
const JOIN_BUILD_CARDINALITY_THRESHOLD: u64 = 1_048_576;
const JOIN_BUILD_COLUMN_COUNT_THRESHOLD: usize = 20;
const JOIN_CARDINALITY_RATIO_THRESHOLD: f64 = 8.0;

/// `BaseStatistics::Merge`: what holds of the values of both.
fn merge(a: &ColumnStatistics, b: &ColumnStatistics) -> ColumnStatistics {
    use crate::optimizer::statistics::compare_values;
    use pintaildb_parser::ast::ComparisonOp;
    let pick = |x: &Option<Value>, y: &Option<Value>, op: ComparisonOp, valid_x: bool, valid_y: bool| match (x, y) {
        // a side without values does not bound the other
        _ if !valid_x => y.clone(),
        _ if !valid_y => x.clone(),
        (Some(x), Some(y)) => Some(if compare_values(op, x, y) == Some(true) {
            x.clone()
        } else {
            y.clone()
        }),
        _ => None,
    };
    let mut merged = a.clone();
    merged.min = pick(
        &a.min,
        &b.min,
        ComparisonOp::LessThanOrEqual,
        a.can_be_valid,
        b.can_be_valid,
    );
    merged.max = pick(
        &a.max,
        &b.max,
        ComparisonOp::GreaterThanOrEqual,
        a.can_be_valid,
        b.can_be_valid,
    );
    merged.can_be_null = a.can_be_null || b.can_be_null;
    merged.can_be_valid = a.can_be_valid || b.can_be_valid;
    merged.strings = match (&a.strings, &b.strings) {
        (Some(x), Some(y)) => {
            let mut s = x.clone();
            s.max_length = x.max_length.zip(y.max_length).map(|(p, q)| p.max(q));
            s.bounds = None;
            Some(s)
        }
        _ => None,
    };
    merged
}

/// `GetSameWidthIntegralType`.
fn same_width(size: usize, signed: bool) -> Option<LogicalType> {
    Some(match (size, signed) {
        (1, true) => LogicalType::TINYINT,
        (1, false) => LogicalType::UTINYINT,
        (2, true) => LogicalType::SMALLINT,
        (2, false) => LogicalType::USMALLINT,
        (4, true) => LogicalType::INTEGER,
        (4, false) => LogicalType::UINTEGER,
        (8, true) => LogicalType::BIGINT,
        (8, false) => LogicalType::UBIGINT,
        _ => return None,
    })
}

fn is_signed(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::TinyInt
            | LogicalTypeId::SmallInt
            | LogicalTypeId::Integer
            | LogicalTypeId::BigInt
            | LogicalTypeId::HugeInt
    )
}

/// The range of an integral type, as `i128` (`UHUGEINT` beyond it has none).
fn bounds(ty: &LogicalType) -> Option<(i128, i128)> {
    Some(match ty.id() {
        LogicalTypeId::TinyInt => (i8::MIN.into(), i8::MAX.into()),
        LogicalTypeId::SmallInt => (i16::MIN.into(), i16::MAX.into()),
        LogicalTypeId::Integer => (i32::MIN.into(), i32::MAX.into()),
        LogicalTypeId::BigInt => (i64::MIN.into(), i64::MAX.into()),
        LogicalTypeId::UTinyInt => (0, u8::MAX.into()),
        LogicalTypeId::USmallInt => (0, u16::MAX.into()),
        LogicalTypeId::UInteger => (0, u32::MAX.into()),
        LogicalTypeId::UBigInt => (0, u64::MAX.into()),
        _ => return None,
    })
}

/// A value of an integral type.
fn integral_value(ty: &LogicalType, v: i128) -> Value {
    match ty.id() {
        LogicalTypeId::TinyInt => Value::tinyint(v as i8),
        LogicalTypeId::SmallInt => Value::smallint(v as i16),
        LogicalTypeId::Integer => Value::integer(v as i32),
        LogicalTypeId::BigInt => Value::bigint(v as i64),
        LogicalTypeId::HugeInt => Value::hugeint(v),
        LogicalTypeId::UTinyInt => Value::utinyint(v as u8),
        LogicalTypeId::USmallInt => Value::usmallint(v as u16),
        LogicalTypeId::UInteger => Value::uinteger(v as u32),
        LogicalTypeId::UBigInt => Value::ubigint(v as u64),
        _ => Value::uhugeint(v as u128),
    }
}

/// `GetIntegralCompress`: the narrowest type the range of the values fits, as a cast where the
/// values themselves fit it (`GetIntegralCastType`), as their offset from the minimum otherwise.
fn integral_compress(input: BoundExpr, stats: &ColumnStatistics) -> Option<Compressed> {
    integral_compress_with(input, stats, false)
}

/// [`integral_compress`], with `offset_only` always of the offset (`CreateIntegralFunctionCompress`).
fn integral_compress_with(input: BoundExpr, stats: &ColumnStatistics, offset_only: bool) -> Option<Compressed> {
    let ty = input.return_type.clone();
    if !ty.is_integral() {
        return None;
    }
    let size = ty.physical_type().size();
    if size == 1 {
        return None;
    }
    // `GetIntegralOffsetCompressInfo`
    let all_null = !stats.can_be_valid;
    let (min, max) = if all_null {
        (0, 0)
    } else {
        (stats.min.as_ref()?.as_i128()?, stats.max.as_ref()?.as_i128()?)
    };
    let range = u64::try_from(max.checked_sub(min)?).ok()?;
    let offset_size = match range {
        r if r <= u8::MAX.into() => 1,
        r if r <= u16::MAX.into() => 2,
        r if r <= u32::MAX.into() => 4,
        _ => 8,
    };
    if offset_size >= size {
        return None;
    }
    let fits = |target: &LogicalType| all_null || bounds(target).is_some_and(|(lo, hi)| lo <= min && max <= hi);
    let preferred = same_width(offset_size, is_signed(&ty))?;
    let alternate = same_width(offset_size, !is_signed(&ty))?;
    for target in [preferred, alternate] {
        if !offset_only && fits(&target) {
            return Some(Compressed {
                expression: input.cast_to(&target, false).mark_compressed_cast(),
                how: Compression::Cast,
                range: (!all_null).then_some((min, max)),
            });
        }
    }
    let target = same_width(offset_size, false)?;
    let min = if all_null {
        Value::null(ty.clone())
    } else {
        integral_value(&ty, min)
    };
    let callback = compress_callback(&ty, &target)?;
    let name = format!("__internal_compress_integral_{}", type_name(&target));
    let expression =
        crate::function::nested::bound_function(&name, vec![input, BoundExpr::constant(min.clone())], target, callback);
    Some(Compressed {
        expression,
        how: Compression::Offset(min),
        range: (!all_null).then_some((0, i128::from(range))),
    })
}

/// `TryGetVariantWrapperColumnRef`: the VARIANT column of `variant_comparator(v)` or `variant_normalize(v)`.
fn variant_wrapper_column(expr: &BoundExpr) -> Option<ColumnBinding> {
    let BoundExprKind::Function { function, children, .. } = &expr.kind else {
        return None;
    };
    if !matches!(function.name.as_str(), "variant_comparator" | "variant_normalize") || children.len() != 1 {
        return None;
    }
    match &children[0].kind {
        BoundExprKind::ColumnRef { binding, depth: 0 } if children[0].return_type.id() == LogicalTypeId::Variant => {
            Some(*binding)
        }
        _ => None,
    }
}

/// `GetVariantCompress`: a VARIANT fully shredded on a primitive type as a value of that type, which is
/// compressed further where its statistics allow.
fn variant_compress(input: BoundExpr, stats: &ColumnStatistics) -> Option<Compressed> {
    if input.return_type.id() != LogicalTypeId::Variant {
        return None;
    }
    let (shredded, typed) = super::variant_statistics::compress_info(stats)?;
    let cast = input.cast_to(&shredded, false);
    let further = if shredded.is_integral() {
        integral_compress_with(cast.clone(), &typed, true)
    } else {
        string_compress(cast.clone(), &typed)
    };
    Some(match further {
        Some(compressed) => Compressed {
            expression: compressed.expression,
            how: Compression::Variant(shredded, Some(Box::new(compressed.how))),
            range: compressed.range,
        },
        None => Compressed {
            expression: cast,
            how: Compression::Variant(shredded, None),
            range: None,
        },
    })
}

/// `GetStringCompress`: the smallest integral type longer than the longest string
/// (`GetStringCompressInfo`); with strings of at most one byte below 255, a `UTINYINT` of the length
/// plus that byte (`CreateStringCompressStats`, `MiniStringCompress`).
fn string_compress(input: BoundExpr, stats: &ColumnStatistics) -> Option<Compressed> {
    if input.return_type.id() != LogicalTypeId::Varchar || input.return_type.collation().is_some() {
        return None;
    }
    let mut target = if !stats.can_be_valid {
        LogicalType::UTINYINT
    } else {
        let max_length = stats.strings.as_ref()?.max_length?;
        [
            LogicalType::UTINYINT,
            LogicalType::USMALLINT,
            LogicalType::UINTEGER,
            LogicalType::UBIGINT,
            LogicalType::UHUGEINT,
        ]
        .into_iter()
        .find(|t| (max_length as usize) < t.physical_type().size())?
    };
    if target.id() == LogicalTypeId::USmallInt
        && let Some((_, max)) = stats.strings.as_ref().and_then(|s| s.bounds.as_ref())
    {
        let max_byte = max.first().copied().unwrap_or(0);
        if max_byte < u8::MAX {
            target = LogicalType::UTINYINT;
        }
    }
    let callback: Callback = match target.id() {
        LogicalTypeId::UTinyInt => compress_mini_string,
        LogicalTypeId::USmallInt => compress_string::<u16>,
        LogicalTypeId::UInteger => compress_string::<u32>,
        LogicalTypeId::UBigInt => compress_string::<u64>,
        _ => compress_string::<u128>,
    };
    // `CreateStringCompressStats`: a string of at most one byte is its length plus that byte, so the values lie
    // between the first byte of the smallest string and one more than that of the largest
    let range = (target.id() == LogicalTypeId::UTinyInt && stats.can_be_valid)
        .then(|| stats.strings.as_ref()?.bounds.as_ref())
        .flatten()
        .map(|(min, max)| {
            (
                i128::from(min.first().copied().unwrap_or(0)),
                i128::from(max.first().copied().unwrap_or(0)) + 1,
            )
        });
    let name = format!("__internal_compress_string_{}", type_name(&target));
    Some(Compressed {
        expression: crate::function::nested::bound_function(&name, vec![input], target, callback),
        how: Compression::String,
        range,
    })
}

/// An unsigned integer a string compresses into.
trait Packed: NativeType {
    const SIZE: usize;
    fn from_u128(v: u128) -> Self;
    fn to_u128(self) -> u128;
}

macro_rules! packed {
    ($($t:ty),*) => {$(
        impl Packed for $t {
            const SIZE: usize = size_of::<$t>();
            fn from_u128(v: u128) -> Self {
                v as $t
            }
            fn to_u128(self) -> u128 {
                self as u128
            }
        }
    )*};
}
packed!(u8, u16, u32, u64, u128);

/// `StringCompress`: the bytes from the most significant byte down, the length in the lowest.
fn compress_string<R: Packed>(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (input, count) = (args.column(0), args.len());
    // strings of the rows of a join's build side: each of those is compressed once, however many rows have it
    if let Some((sel, child, cache)) = input.dictionary_hashes()
        && (cache.get().is_some() || cache.worth_filling(count))
    {
        let ty = result.logical_type().clone();
        let derived = cache.derived(std::any::type_name::<R>().as_bytes(), || {
            let mut values = Vector::new(ty, cache.rows().max(1));
            compress_strings::<R>(child, &mut values, cache.rows());
            Ok(values)
        })?;
        if let Some((values, cache)) = derived {
            *result = values;
            result.slice(sel, count);
            result.set_dictionary_hashes(cache);
            return Ok(());
        }
    }
    compress_strings::<R>(input, result, count);
    Ok(())
}

fn compress_strings<R: Packed>(input: &Vector, result: &mut Vector, count: usize) {
    executor::unary_short_str::<R>(
        input,
        result,
        count,
        |low, high, length| {
            // an inlined string's bytes as they are, zero past its length, so that the byte the length goes in is
            // zero too: two copies of fixed size rather than one of the string's
            let mut packed = [0u8; 16];
            packed[..8].copy_from_slice(&low.to_le_bytes());
            packed[8..12].copy_from_slice(&high.to_le_bytes());
            if length > R::SIZE - 1 {
                return pack_string(&packed[..length]);
            }
            packed[R::SIZE - 1] = length as u8;
            R::from_u128(u128::from_be_bytes(packed) >> (8 * (16 - R::SIZE)))
        },
        pack_string::<R>,
    );
}

/// `StringCompress` of one string: its bytes, the length in the last of the type's bytes, read big-endian (`BSwap`).
fn pack_string<R: Packed>(bytes: &[u8]) -> R {
    let mut packed = [0u8; 16];
    let length = bytes.len().min(R::SIZE - 1);
    packed[..length].copy_from_slice(&bytes[..length]);
    packed[R::SIZE - 1] = bytes.len() as u8;
    R::from_u128(u128::from_be_bytes(packed) >> (8 * (16 - R::SIZE)))
}

/// `MiniStringCompress`: the length plus the byte of a string of at most one.
fn compress_mini_string(args: &DataChunk, result: &mut Vector) -> Result<()> {
    // the length and the first byte, which the string's header has: its prefix is zero past the length
    // a string column read with its dictionary is compressed once per entry
    executor::unary_pure::<StringT, u8>(args.column(0), result, args.len(), |string| {
        (string.len() as u8).wrapping_add(string.prefix()[0])
    });
    Ok(())
}

/// `StringDecompress`.
fn decompress_string<C: Packed>(args: &DataChunk, result: &mut Vector) -> Result<()> {
    // at most 15 bytes, written where they go
    executor::unary_to_short_str::<C, 16>(args.column(0), result, args.len(), |packed, out| {
        let value = packed.to_u128();
        if C::SIZE == 1 {
            // `MiniStringDecompress`
            if value == 0 {
                return 0;
            }
            out[0] = (value - 1) as u8;
            return 1;
        }
        // the bytes from the highest down: the big-endian bytes of the value, from its first one on
        let length = ((value & 0xff) as usize).min(C::SIZE - 1);
        let bytes = value.to_be_bytes();
        out[..length].copy_from_slice(&bytes[16 - C::SIZE..][..length]);
        length
    });
    Ok(())
}

/// `GetGeometryCompress`: only POINT-XY geometries (`GeometryIsAllPointXY`), whose WKB is the
/// 5-byte header and two doubles.
fn geometry_compress(input: BoundExpr, stats: &ColumnStatistics) -> Option<Compressed> {
    if input.return_type.id() != LogicalTypeId::Geometry {
        return None;
    }
    // `HasOnly(POINT, XY)`: the POINT bit of the XY vertices, and nothing else
    let geometry = stats.geometry.as_ref()?;
    const POINT: u8 = 1 << 1;
    if geometry.types[0] & !1 != POINT || geometry.types[1..].iter().any(|t| t & !1 != 0) {
        return None;
    }
    Some(Compressed {
        expression: crate::function::nested::bound_function(
            "__internal_compress_geometry_point",
            vec![input],
            LogicalType::UHUGEINT,
            compress_geometry_point,
        ),
        how: Compression::GeometryPoint,
        range: None,
    })
}

/// The size of a POINT-XY in WKB: byte order, type, X and Y.
const POINT_XY_BLOB_SIZE: usize = 21;

/// `GeometryPointCompress`: the 16 coordinate bytes reversed, so that comparing the integers
/// compares the bytes.
fn compress_geometry_point(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let mut bad = false;
    executor::unary_str::<u128>(args.column(0), result, args.len(), |wkb| {
        if wkb.len() != POINT_XY_BLOB_SIZE || wkb[0] != 1 || wkb[1..5] != [1, 0, 0, 0] {
            bad = true;
            return 0;
        }
        let mut value: u128 = 0;
        for &byte in &wkb[5..] {
            value = (value << 8) | u128::from(byte);
        }
        value
    });
    if bad {
        return Err(pintaildb_common::Error::new(
            pintaildb_common::ErrorKind::InvalidInput,
            "Expected only 2D POINT geometries based on the column statistics, but encountered a different geometry \
             - the statistics might be corrupt",
        ));
    }
    Ok(())
}

/// `GeometryPointDecompress`: the WKB header and the coordinate bytes back.
fn decompress_geometry_point(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_to_str::<u128>(args.column(0), result, args.len(), |value, out| {
        out.extend_from_slice(&[1, 1, 0, 0, 0]);
        out.extend_from_slice(&value.to_be_bytes());
    });
    Ok(())
}

/// `CreateRestoreExpression`.
fn restore(input: BoundExpr, how: &Compression, original: &LogicalType) -> BoundExpr {
    match how {
        // `GetVariantDecompress`: to the shredded type, then the VARIANT
        Compression::Variant(shredded, further) => {
            let input = match further {
                Some(how) => restore(input, how, shredded),
                None => input,
            };
            input.cast_to(original, false)
        }
        Compression::GeometryPoint => crate::function::nested::bound_function(
            "__internal_decompress_geometry_point",
            vec![input],
            original.clone(),
            decompress_geometry_point,
        ),
        Compression::String => {
            let callback: Callback = match input.return_type.id() {
                LogicalTypeId::UTinyInt => decompress_string::<u8>,
                LogicalTypeId::USmallInt => decompress_string::<u16>,
                LogicalTypeId::UInteger => decompress_string::<u32>,
                LogicalTypeId::UBigInt => decompress_string::<u64>,
                _ => decompress_string::<u128>,
            };
            crate::function::nested::bound_function(
                "__internal_decompress_string",
                vec![input],
                original.clone(),
                callback,
            )
        }
        Compression::Cast => input.cast_to(original, false).mark_compressed_cast(),
        Compression::Offset(min) => {
            let callback = decompress_callback(&input.return_type, original).expect("a compressed type");
            let name = format!("__internal_decompress_integral_{}", type_name(original));
            crate::function::nested::bound_function(
                &name,
                vec![input, BoundExpr::constant(min.clone())],
                original.clone(),
                callback,
            )
        }
    }
}

/// `StringUtil::Lower(LogicalTypeIdToString(...))`.
fn type_name(ty: &LogicalType) -> &'static str {
    match ty.id() {
        LogicalTypeId::SmallInt => "smallint",
        LogicalTypeId::Integer => "integer",
        LogicalTypeId::BigInt => "bigint",
        LogicalTypeId::HugeInt => "hugeint",
        LogicalTypeId::UTinyInt => "utinyint",
        LogicalTypeId::USmallInt => "usmallint",
        LogicalTypeId::UInteger => "uinteger",
        LogicalTypeId::UBigInt => "ubigint",
        LogicalTypeId::UHugeInt => "uhugeint",
        _ => "tinyint",
    }
}

/// An integer that the offsets compute in.
trait Integral: NativeType {
    fn to_i128(self) -> i128;
    fn from_i128(v: i128) -> Self;
}

macro_rules! integral {
    ($($t:ty),*) => {$(
        impl Integral for $t {
            fn to_i128(self) -> i128 {
                self as i128
            }
            fn from_i128(v: i128) -> Self {
                v as $t
            }
        }
    )*};
}
integral!(i16, i32, i64, i128, u8, u16, u32, u64, u128);

/// `IntegralCompressFunction`: `input - min`.
fn compress_values<I: Integral, R: Integral>(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary::<I, I, R>(args.column(0), args.column(1), result, args.len(), |x, min| {
        R::from_i128(x.to_i128().wrapping_sub(min.to_i128()))
    });
    Ok(())
}

/// `IntegralDecompressFunction`: `min + input`.
fn decompress_values<C: Integral, R: Integral>(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::binary::<C, R, R>(args.column(0), args.column(1), result, args.len(), |x, min| {
        R::from_i128(min.to_i128().wrapping_add(x.to_i128()))
    });
    Ok(())
}

type Callback = crate::function::ScalarCallback;

/// The callback of a function this pass makes, by its name and types (`planner::fragment::register_functions`): a plan
/// fragment names these functions, which are not in the registry of built-in functions.
pub(crate) fn internal_function(name: &str, arguments: &[LogicalType], return_type: &LogicalType) -> Option<Callback> {
    let argument = arguments.first()?;
    if name.starts_with("__internal_compress_integral_") {
        return compress_callback(argument, return_type);
    }
    if name.starts_with("__internal_decompress_integral_") {
        return decompress_callback(argument, return_type);
    }
    if name.starts_with("__internal_compress_string_") {
        return Some(match return_type.id() {
            LogicalTypeId::UTinyInt => compress_mini_string,
            LogicalTypeId::USmallInt => compress_string::<u16>,
            LogicalTypeId::UInteger => compress_string::<u32>,
            LogicalTypeId::UBigInt => compress_string::<u64>,
            _ => compress_string::<u128>,
        });
    }
    match name {
        "__internal_decompress_string" => Some(match argument.id() {
            LogicalTypeId::UTinyInt => decompress_string::<u8>,
            LogicalTypeId::USmallInt => decompress_string::<u16>,
            LogicalTypeId::UInteger => decompress_string::<u32>,
            LogicalTypeId::UBigInt => decompress_string::<u64>,
            _ => decompress_string::<u128>,
        }),
        "__internal_compress_geometry_point" => Some(compress_geometry_point),
        "__internal_decompress_geometry_point" => Some(decompress_geometry_point),
        _ => None,
    }
}

macro_rules! by_target {
    ($f:ident, $a:ty, $target:expr) => {
        match $target.id() {
            LogicalTypeId::UTinyInt => Some($f::<$a, u8> as Callback),
            LogicalTypeId::USmallInt => Some($f::<$a, u16> as Callback),
            LogicalTypeId::UInteger => Some($f::<$a, u32> as Callback),
            LogicalTypeId::UBigInt => Some($f::<$a, u64> as Callback),
            _ => None,
        }
    };
}

fn compress_callback(input: &LogicalType, target: &LogicalType) -> Option<Callback> {
    match input.id() {
        LogicalTypeId::SmallInt => by_target!(compress_values, i16, target),
        LogicalTypeId::Integer => by_target!(compress_values, i32, target),
        LogicalTypeId::BigInt => by_target!(compress_values, i64, target),
        LogicalTypeId::HugeInt => by_target!(compress_values, i128, target),
        LogicalTypeId::USmallInt => by_target!(compress_values, u16, target),
        LogicalTypeId::UInteger => by_target!(compress_values, u32, target),
        LogicalTypeId::UBigInt => by_target!(compress_values, u64, target),
        LogicalTypeId::UHugeInt => by_target!(compress_values, u128, target),
        _ => None,
    }
}

macro_rules! by_original {
    ($c:ty, $original:expr) => {
        match $original.id() {
            LogicalTypeId::SmallInt => Some(decompress_values::<$c, i16> as Callback),
            LogicalTypeId::Integer => Some(decompress_values::<$c, i32> as Callback),
            LogicalTypeId::BigInt => Some(decompress_values::<$c, i64> as Callback),
            LogicalTypeId::HugeInt => Some(decompress_values::<$c, i128> as Callback),
            LogicalTypeId::USmallInt => Some(decompress_values::<$c, u16> as Callback),
            LogicalTypeId::UInteger => Some(decompress_values::<$c, u32> as Callback),
            LogicalTypeId::UBigInt => Some(decompress_values::<$c, u64> as Callback),
            LogicalTypeId::UHugeInt => Some(decompress_values::<$c, u128> as Callback),
            _ => None,
        }
    };
}

fn decompress_callback(compressed: &LogicalType, original: &LogicalType) -> Option<Callback> {
    match compressed.id() {
        LogicalTypeId::UTinyInt => by_original!(u8, original),
        LogicalTypeId::USmallInt => by_original!(u16, original),
        LogicalTypeId::UInteger => by_original!(u32, original),
        LogicalTypeId::UBigInt => by_original!(u64, original),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::vector::SelectionVector;

    /// Strings of each length a type packs (up to one byte less than it), packed: the integers order as the strings
    /// do, and unpack to the strings again, of a dictionary and with a NULL too.
    fn packs_and_unpacks<R: Packed>(ty: LogicalType) {
        let mut strings: Vec<Vec<u8>> = vec![Vec::new()];
        for length in 1..R::SIZE {
            strings.push((0..length as u8).map(|i| b'a' + (i * 7) % 26).collect());
            strings.push(vec![0xff; length]);
            strings.push(vec![0; length]);
        }
        let count = strings.len() + 1;
        let mut input = Vector::new(LogicalType::VARCHAR, count);
        input.set_strs(strings.iter().map(Vec::as_slice));
        input.set_null(count - 1, true);
        // the rows backwards, through a selection
        input.slice(&SelectionVector::from_vec((0..count as u32).rev().collect()), count);
        let expected: Vec<Option<&[u8]>> = (0..count)
            .rev()
            .map(|row| strings.get(row).map(Vec::as_slice))
            .collect();
        let mut packed = Vector::new(ty, count);
        compress_string::<R>(&DataChunk::from_columns(vec![input], count), &mut packed).unwrap();
        // a dictionary when the input is one (the selection above), and flat values to read here
        let mut flat = packed.clone();
        flat.flatten(count);
        let values = flat.data::<R>();
        for (a, b) in (0..count).zip(1..count) {
            if let (Some(left), Some(right)) = (expected[a], expected[b]) {
                assert_eq!(
                    left.cmp(right),
                    values[a].to_u128().cmp(&values[b].to_u128()),
                    "{left:?} {right:?}"
                );
            }
        }
        let mut unpacked = Vector::new(LogicalType::VARCHAR, count);
        decompress_string::<R>(&DataChunk::from_columns(vec![packed], count), &mut unpacked).unwrap();
        let format = unpacked.to_unified(count);
        for (row, expected) in expected.iter().enumerate() {
            assert_eq!(format.is_valid(row).then(|| format.str_at(row)), *expected, "row {row}");
        }
    }

    #[test]
    fn strings_pack_and_unpack() {
        packs_and_unpacks::<u16>(LogicalType::USMALLINT);
        packs_and_unpacks::<u32>(LogicalType::UINTEGER);
        packs_and_unpacks::<u64>(LogicalType::UBIGINT);
        packs_and_unpacks::<u128>(LogicalType::UHUGEINT);
    }
}
