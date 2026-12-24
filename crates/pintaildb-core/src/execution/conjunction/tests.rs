//! ORs and ANDs of random parts, against each part evaluated on a copy of the rows that the parts before it left.

use super::super::expression_executor::execute;
use super::super::in_list::equals_with_lookup;
use super::*;
use crate::planner::expression::BoundOperator;
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;

/// A small generator with a fixed start, so that a failure repeats.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

const NUMBERS: usize = 7;
/// The columns: numbers, of which the last is one value for all rows, then texts, most of them numbers.
fn types() -> [LogicalType; NUMBERS + 1] {
    [
        LogicalType::INTEGER,
        LogicalType::INTEGER,
        LogicalType::BIGINT,
        LogicalType::DOUBLE,
        LogicalType::SMALLINT,
        LogicalType::HUGEINT,
        LogicalType::INTEGER,
        LogicalType::VARCHAR,
    ]
}

/// A value of the type of `column`, one of few so that comparisons often hold.
fn value(random: &mut Random, column: usize, nulls: usize) -> Value {
    let ty = types()[column].clone();
    if nulls > 0 && random.one_in(nulls) {
        return Value::null(ty);
    }
    let n = random.below(12) as i32 - 3;
    match column {
        2 => Value::bigint(i64::from(n) * 5_000_000_000),
        3 => Value::double([f64::from(n), f64::NAN, -0.0, 0.0][random.below(8).saturating_sub(4)]),
        4 => Value::smallint(n as i16),
        5 => Value::hugeint(i128::from(n) << 70),
        NUMBERS => Value::varchar(n.to_string()),
        _ => Value::integer(n),
    }
}

fn chunk(random: &mut Random, rows: usize) -> DataChunk {
    let mut columns: Vec<Vector> = (0..=NUMBERS)
        .map(|column| {
            if column == NUMBERS - 1 {
                return Vector::constant(&value(random, column, 3));
            }
            // the second column has no NULLs, nor have the others in some chunks
            let nulls = if column == 1 { 0 } else { [0, 2, 9][random.below(3)] };
            let mut vector = Vector::new(types()[column].clone(), rows.max(1));
            for row in 0..rows {
                vector.set_value(row, &value(random, column, nulls)).unwrap();
            }
            vector
        })
        .collect();
    // few texts are no number
    if rows > 0 && random.one_in(2) {
        let row = random.below(rows);
        columns[NUMBERS].set_value(row, &Value::varchar("none")).unwrap();
    }
    // a column read with its dictionary
    if rows > 0 {
        let entries = 1 + random.below(rows);
        let rows_of_entries = (0..rows).map(|_| random.below(entries) as u32).collect();
        columns[4].slice(&SelectionVector::from_vec(rows_of_entries), rows);
    }
    let mut chunk = DataChunk::from_columns(columns, rows);
    // the rows that a filter before this one kept
    if random.one_in(3) {
        let kept: Vec<u32> = (0..rows as u32).filter(|_| !random.one_in(3)).collect();
        let count = kept.len();
        chunk.slice(&SelectionVector::from_vec(kept), count);
    }
    chunk
}

fn boolean(kind: BoundExprKind) -> BoundExpr {
    BoundExpr::new(kind, LogicalType::BOOLEAN)
}

fn compare(op: ComparisonOp, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    boolean(BoundExprKind::Comparison {
        op,
        left: Box::new(left),
        right: Box::new(right),
    })
}

/// A comparison, or one of the other tests of one or two columns.
fn leaf(random: &mut Random) -> BoundExpr {
    use ComparisonOp::*;
    const OPS: [ComparisonOp; 8] = [
        Equal,
        NotEqual,
        LessThan,
        GreaterThan,
        LessThanOrEqual,
        GreaterThanOrEqual,
        DistinctFrom,
        NotDistinctFrom,
    ];
    let reference = |column: usize| BoundExpr::new(BoundExprKind::Reference(column), types()[column].clone());
    let column = random.below(NUMBERS + 1);
    let op = OPS[random.below(OPS.len())];
    let mut constant = |column| BoundExpr::constant(value(random, column, 15));
    let (low, high) = (constant(column), constant(column));
    match random.below(12) {
        // many equalities, which become lookups
        0..=4 => compare(Equal, reference(column), low),
        5 => compare(op, reference(column), low),
        6 => compare(op, low, reference(column)),
        7 => boolean(BoundExprKind::Between {
            input: Box::new(reference(column)),
            lower: Box::new(low),
            upper: Box::new(high),
            lower_inclusive: random.one_in(2),
            upper_inclusive: random.one_in(2),
        }),
        8 => compare(op, reference(random.below(2)), reference([0, 1, 6][random.below(3)])),
        9 => boolean(BoundExprKind::Operator {
            op: BoundOperator::IsNull,
            children: vec![reference(column)],
        }),
        // fails for a text that is no number
        _ => {
            let number = BoundExprKind::Cast {
                child: Box::new(reference(NUMBERS)),
                try_cast: random.one_in(3),
                location: Default::default(),
            };
            let op = if random.one_in(2) { Equal } else { op };
            let constant = BoundExpr::constant(value(random, 0, 15));
            compare(op, BoundExpr::new(number, LogicalType::INTEGER), constant)
        }
    }
}

fn expression(random: &mut Random, depth: usize) -> BoundExpr {
    if depth == 0 || random.one_in(3) {
        return leaf(random);
    }
    if random.one_in(8) {
        return boolean(BoundExprKind::Operator {
            op: BoundOperator::Not,
            children: vec![expression(random, depth - 1)],
        });
    }
    let and = random.one_in(2);
    let children = (0..2 + random.below(4))
        .map(|_| expression(random, depth - 1))
        .collect();
    boolean(BoundExprKind::Conjunction { and, children })
}

/// The rows where `expr` is true, each part of it on a copy of the rows that the parts before it left open.
fn reference(expr: &BoundExpr, input: &DataChunk) -> Result<Vec<u32>> {
    let all: Vec<u32> = (0..input.len() as u32).collect();
    if let BoundExprKind::Conjunction { and, children } = &expr.kind
        && part_by_part(*and, children)
    {
        let mut open = all.clone();
        for child in children {
            if open.is_empty() {
                break;
            }
            let kept = reference(child, &slice_rows(input, &open))?;
            let kept: Vec<u32> = kept.into_iter().map(|at| open[at as usize]).collect();
            if *and {
                open = kept;
            } else {
                open.retain(|row| !kept.contains(row));
            }
        }
        return Ok(if *and {
            open
        } else {
            all.into_iter().filter(|row| !open.contains(row)).collect()
        });
    }
    let values = execute(expr, input)?;
    Ok(all
        .into_iter()
        .filter(|&row| values.get_value(row as usize) == Value::boolean(true))
        .collect())
}

fn selected(expr: &BoundExpr, input: &DataChunk) -> Result<Vec<u32>> {
    let (rows, count) = select(expr, input)?;
    Ok((0..count).map(|at| rows.get(at) as u32).collect())
}

fn has_lookup(expr: &BoundExpr) -> bool {
    matches!(expr.kind, BoundExprKind::InList { .. }) || expr.children().into_iter().any(has_lookup)
}

#[test]
fn random_expressions() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut some, mut none, mut every, mut failed, mut lookups) = (0, 0, 0, 0, 0);
    let sizes = [0, 1, 3, 63, 64, 65, 130, 700];
    for round in 0..4000 {
        let rows = match round % 400 {
            0 => STANDARD_VECTOR_SIZE,
            1 => STANDARD_VECTOR_SIZE * 2 + 5,
            _ => sizes[random.below(sizes.len())],
        };
        let input = chunk(&mut random, rows);
        let plain = expression(&mut random, 3);
        let with_lookups = equals_with_lookup(plain.clone());
        lookups += usize::from(has_lookup(&with_lookups));
        let expected = reference(&plain, &input);
        for expr in [&plain, &with_lookups] {
            match (&expected, selected(expr, &input)) {
                (Ok(expected), Ok(rows)) => assert_eq!(*expected, rows, "round {round}: {expr}"),
                (Err(expected), Err(error)) => {
                    assert_eq!(expected.to_string(), error.to_string(), "round {round}: {expr}")
                }
                (expected, rows) => panic!("round {round}: {expr}: {expected:?}, not {rows:?}"),
            }
        }
        match &expected {
            Err(_) => failed += 1,
            Ok(rows) if rows.is_empty() => none += 1,
            Ok(rows) if rows.len() == input.len() => every += 1,
            Ok(_) => some += 1,
        }
        // as values: the same with lookups and without, and true for the rows selected
        if let (Ok(values), Ok(looked_up)) = (execute(&plain, &input), execute(&with_lookups, &input)) {
            for row in 0..input.len() {
                assert_eq!(
                    values.get_value(row),
                    looked_up.get_value(row),
                    "round {round}, row {row}: {plain}"
                );
            }
            let rows: Vec<u32> = (0..input.len() as u32)
                .filter(|&row| values.get_value(row as usize) == Value::boolean(true))
                .collect();
            assert_eq!(expected.unwrap(), rows, "round {round}: {plain}");
        }
    }
    // each kind of result is among them
    for (kind, times) in [
        ("some rows", some),
        ("no rows", none),
        ("every row", every),
        ("an error", failed),
        ("a lookup", lookups),
    ] {
        assert!(times > 100, "{kind}: {times} times");
    }
}

/// An OR on the few rows that the part of an AND before it left: fewer than the marks of the chunk have words, and more.
#[test]
fn few_rows_for_an_or() {
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    let (mut some, mut failed) = (0, 0);
    for round in 0..300 {
        let input = chunk(&mut random, STANDARD_VECTOR_SIZE);
        let mut row = Vector::new(LogicalType::INTEGER, input.len());
        for at in 0..input.len() {
            row.set_value(at, &Value::integer(at as i32)).unwrap();
        }
        let mut columns = input.columns().to_vec();
        columns.push(row);
        let input = DataChunk::from_columns(columns, input.len());
        // often from the row whose text is no number, on which a cast fails
        let no_number = Value::varchar("none");
        let first = match (0..input.len()).find(|&row| input.column(NUMBERS).get_value(row) == no_number) {
            Some(row) if random.one_in(2) => row,
            _ => random.below(input.len()),
        } as i32;
        let bound = |n| Box::new(BoundExpr::constant(Value::integer(n)));
        let few = boolean(BoundExprKind::Between {
            input: Box::new(BoundExpr::new(
                BoundExprKind::Reference(NUMBERS + 1),
                LogicalType::INTEGER,
            )),
            lower: bound(first),
            upper: bound(first + [0, 1, 5, 30, 40][random.below(5)]),
            lower_inclusive: true,
            upper_inclusive: true,
        });
        let children = (0..2 + random.below(3)).map(|_| expression(&mut random, 1)).collect();
        let any = boolean(BoundExprKind::Conjunction { and: false, children });
        let plain = boolean(BoundExprKind::Conjunction {
            and: true,
            children: vec![few, any],
        });
        let expected = reference(&plain, &input);
        for expr in [&plain, &equals_with_lookup(plain.clone())] {
            match (&expected, selected(expr, &input)) {
                (Ok(expected), Ok(rows)) => assert_eq!(*expected, rows, "round {round}: {expr}"),
                (Err(expected), Err(error)) => {
                    assert_eq!(expected.to_string(), error.to_string(), "round {round}: {expr}")
                }
                (expected, rows) => panic!("round {round}: {expr}: {expected:?}, not {rows:?}"),
            }
        }
        match expected {
            Ok(rows) => some += usize::from(!rows.is_empty()),
            Err(_) => failed += 1,
        }
    }
    assert!(some > 50 && failed > 0, "{some} with rows, {failed} failed");
}

/// `text` as a number, which fails for one that is none.
fn number() -> BoundExpr {
    let text = BoundExpr::new(BoundExprKind::Reference(1), LogicalType::VARCHAR);
    let cast = BoundExprKind::Cast {
        child: Box::new(text),
        try_cast: false,
        location: Default::default(),
    };
    BoundExpr::new(cast, LogicalType::INTEGER)
}

/// Rows `(1, 'none')` and `(2, '2')`.
fn guarded() -> DataChunk {
    let mut x = Vector::new(LogicalType::INTEGER, 2);
    let mut text = Vector::new(LogicalType::VARCHAR, 2);
    for (row, (n, t)) in [(1, "none"), (2, "2")].into_iter().enumerate() {
        x.set_value(row, &Value::integer(n)).unwrap();
        text.set_value(row, &Value::varchar(t)).unwrap();
    }
    DataChunk::from_columns(vec![x, text], 2)
}

#[test]
fn a_part_that_fails_keeps_its_place() {
    use ComparisonOp::{Equal, GreaterThan};
    let input = guarded();
    let constant = |n| BoundExpr::constant(Value::integer(n));
    let x = |n| {
        compare(
            Equal,
            BoundExpr::new(BoundExprKind::Reference(0), LogicalType::INTEGER),
            constant(n),
        )
    };
    let cast = || compare(GreaterThan, number(), constant(1));
    let or = |children| equals_with_lookup(boolean(BoundExprKind::Conjunction { and: false, children }));
    // the guard takes the row that the cast fails on
    assert_eq!(selected(&or(vec![x(1), x(7), cast()]), &input).unwrap(), [0, 1]);
    // after the cast it guards nothing, although `x = 7` is before it
    assert!(selected(&or(vec![x(7), cast(), x(1)]), &input).is_err());
    // of equalities too, and those of the cast are one lookup behind the guard
    let equal = |n| compare(Equal, number(), constant(n));
    let guarded = or(vec![x(1), equal(2), x(7), equal(5)]);
    assert!(has_lookup(&guarded));
    assert_eq!(selected(&guarded, &input).unwrap(), [0, 1]);
    assert!(selected(&or(vec![equal(2), x(1), equal(5)]), &input).is_err());
}
