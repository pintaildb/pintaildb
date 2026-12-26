//! The weights of a linear model from the sums of its rows.

use pintaildb_common::{Error, ErrorKind, Result};

use crate::moments::Moments;
use crate::wide::{Parts, Scaled, Wide};

/// A linear model: `intercept + weights · x`.
#[derive(Debug, Clone, PartialEq)]
pub struct LinearModel {
    pub intercept: f64,
    pub weights: Vec<f64>,
    pub rows: u64,
    /// how many inputs it uses: the others follow from those before them, and have the weight 0
    pub rank: usize,
    /// the part of the variance of y it explains; `None` where y has none
    pub r2: Option<f64>,
}

/// The model with the least `sum((y - intercept - weights · x)^2) + alpha * sum(weights^2)`; `None` without rows.
pub fn fit(moments: &Moments, alpha: f64) -> Result<Option<LinearModel>> {
    let Some(inputs) = moments.inputs().filter(|_| moments.rows() > 0) else {
        return Ok(None);
    };
    let rows = moments.rows();
    let sums = moments.sums()?;
    // everything is times `rows^2`, the penalty too: it is added to `rows * sum(...)`
    let penalty = Scaled::new(alpha * rows as f64, 0);
    let mut diagonal = Vec::with_capacity(inputs + 1);
    for j in 0..=inputs {
        let (centred, whole) = moments.centred(&sums, j, j)?;
        if j < inputs {
            check_digits(centred, whole, rows, j)?;
        }
        diagonal.push(centred);
    }
    // each column is divided by a power of two that takes its diagonal to about 1, which rounds nothing
    let penalized = |j: usize| add(diagonal[j], if j < inputs { penalty } else { Scaled::ZERO });
    let powers: Vec<i32> = (0..=inputs).map(|j| -(penalized(j).exponent.div_euclid(2))).collect();
    let scaled =
        |i: usize, j: usize| -> Result<f64> { Ok(moments.centred(&sums, i, j)?.0.times_power(powers[i] + powers[j])) };
    // the lower half, by row
    let mut matrix = Vec::with_capacity(inputs * (inputs + 1) / 2);
    for (j, &power) in powers.iter().enumerate().take(inputs) {
        for i in 0..j {
            matrix.push(scaled(i, j)?);
        }
        matrix.push(penalized(j).times_power(2 * power));
    }
    let target = (0..inputs).map(|i| scaled(i, inputs)).collect::<Result<Vec<f64>>>()?;
    // what rounding may leave
    let tolerance = inputs.max(10) as f64 * 2f64.powi(-50);
    let (solution, rank) = solve(&matrix, &target, tolerance);

    let total = diagonal[inputs].times_power(2 * powers[inputs]);
    let r2 = (total > 0.0).then(|| {
        // what it leaves is total - 2 * w · target + w · matrix · w, without the penalty
        let mut explained = 0.0;
        for j in 0..inputs {
            let row = &matrix[j * (j + 1) / 2..][..=j];
            let others: f64 = row[..j].iter().zip(&solution).map(|(a, w)| a * w).sum();
            let own = diagonal[j].times_power(2 * powers[j]) * solution[j];
            explained += solution[j] * (2.0 * target[j] - 2.0 * others - own);
        }
        (explained / total).min(1.0)
    });

    let weights: Vec<Scaled> = solution
        .iter()
        .zip(&powers)
        .map(|(&weight, &power)| Scaled::new(weight, power - powers[inputs]))
        .collect();
    // (sum(y) - weights · sum(x)) / rows, where large terms cancel out: rounded only at the end
    let mut intercept = Wide::new();
    intercept.add_sum(&sums[inputs], 1);
    for (&weight, sum) in weights.iter().zip(&sums) {
        intercept.add_product(&Parts::of_value(rounded(weight)), sum, -1);
    }
    let intercept = intercept.value();
    let intercept = Scaled::new(intercept.mantissa / rows as f64, intercept.exponent).value();
    let weights: Vec<f64> = weights.into_iter().map(Scaled::value).collect();
    if !intercept.is_finite() || weights.iter().any(|weight| !weight.is_finite()) {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            "The weights of a model are too large for a DOUBLE: scale its values first",
        ));
    }
    Ok(Some(LinearModel {
        intercept,
        weights,
        rows,
        rank,
        r2,
    }))
}

/// The number as the DOUBLE that the model gives for it, or as it is where that is too large.
fn rounded(value: Scaled) -> Scaled {
    let double = value.value();
    if double.is_finite() {
        Scaled::new(double, 0)
    } else {
        value
    }
}

fn add(a: Scaled, b: Scaled) -> Scaled {
    if a.mantissa == 0.0 {
        return b;
    }
    if b.mantissa == 0.0 {
        return a;
    }
    let exponent = a.exponent.max(b.exponent);
    let sum = a.times_power(-exponent) + b.times_power(-exponent);
    Scaled::new(sum, exponent)
}

/// An error where the values of input `j` are so large compared with how much they vary that the sums may not have the
/// digits of that. The sums of a column alone do: values of about the same size leave nothing out. Its products with a
/// column of values of all sizes leave out up to 2^-64 of the largest from each row.
pub fn check_digits(centred: Scaled, whole: Scaled, rows: u64, j: usize) -> Result<()> {
    const MOST: f64 = 44.0;
    if centred.mantissa == 0.0 {
        return Ok(());
    }
    let size = (whole.mantissa / centred.mantissa).log2() + f64::from(whole.exponent - centred.exponent);
    if (size + (rows as f64).log2()) / 2.0 <= MOST {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::OutOfRange,
        format!(
            "Input {} of a model has values that are too large compared with how much they differ: subtract their minimum \
             first",
            j + 1
        ),
    ))
}

/// Solves `matrix * w = target` for a symmetric matrix, its lower half by row, whose diagonal is about 1, by its Cholesky
/// factorization. A column that follows from those before it, so that less than `tolerance` of it is left, gets the weight 0.
/// The weights, and how many columns there are without those.
pub fn solve(matrix: &[f64], target: &[f64], tolerance: f64) -> (Vec<f64>, usize) {
    let columns = target.len();
    let row = |j: usize| j * (j + 1) / 2;
    let mut factor = matrix.to_vec();
    let mut used = vec![true; columns];
    for j in 0..columns {
        let (above, current) = factor.split_at_mut(row(j));
        let current = &mut current[..=j];
        for i in 0..j {
            if !used[i] {
                current[i] = 0.0;
                continue;
            }
            let pivot = &above[row(i)..][..=i];
            current[i] = (current[i] - dot(&current[..i], &pivot[..i])) / pivot[i];
        }
        let left = current[j] - dot(&current[..j], &current[..j]);
        used[j] = left > tolerance * matrix[row(j) + j];
        current[j] = if used[j] { left.sqrt() } else { 1.0 };
    }
    let mut solution = target.to_vec();
    for j in 0..columns {
        let current = &factor[row(j)..][..=j];
        solution[j] = match used[j] {
            true => (solution[j] - dot(&current[..j], &solution[..j])) / current[j],
            false => 0.0,
        };
    }
    for j in (0..columns).rev() {
        if !used[j] {
            continue;
        }
        let current = &factor[row(j)..][..=j];
        solution[j] /= current[j];
        let weight = solution[j];
        for (value, factor) in solution[..j].iter_mut().zip(current) {
            *value -= weight * factor;
        }
    }
    (solution, used.iter().filter(|&&used| used).count())
}

/// The sum of the products, in lanes that compilers make into vectors: the same on every machine.
pub fn dot(a: &[f64], b: &[f64]) -> f64 {
    const LANES: usize = 8;
    let ((a_chunks, a_rest), (b_chunks, b_rest)) = (a.as_chunks::<LANES>(), b.as_chunks::<LANES>());
    let mut lanes = [0.0; LANES];
    for (a, b) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..LANES {
            lanes[lane] += a[lane] * b[lane];
        }
    }
    let rest: f64 = a_rest.iter().zip(b_rest).map(|(a, b)| a * b).sum();
    lanes.iter().sum::<f64>() + rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moments::Buffers;

    /// The model of `rows` rows whose inputs and y, by column, are `values`.
    fn model(columns: &[Vec<f64>], alpha: f64) -> Result<LinearModel> {
        let mut moments = Moments::default();
        moments.add(columns.len(), &columns.concat(), &mut Buffers::default())?;
        Ok(fit(&moments, alpha)?.unwrap())
    }

    fn near(a: f64, b: f64, tolerance: f64) {
        assert!((a - b).abs() <= tolerance * b.abs().max(1e-300), "{a} is not near {b}");
    }

    /// NIST's Longley data, chosen to be hard: the certified weights, to the 9 digits checked here.
    #[test]
    fn longley() {
        let gnp_deflator = [
            83.0, 88.5, 88.2, 89.5, 96.2, 98.1, 99.0, 100.0, 101.2, 104.6, 108.4, 110.8, 112.6, 114.2, 115.7, 116.9,
        ];
        let gnp = [
            234289.0, 259426.0, 258054.0, 284599.0, 328975.0, 346999.0, 365385.0, 363112.0, 397469.0, 419180.0,
            442769.0, 444546.0, 482704.0, 502601.0, 518173.0, 554894.0,
        ];
        let unemployed = [
            2356.0, 2325.0, 3682.0, 3351.0, 2099.0, 1932.0, 1870.0, 3578.0, 2904.0, 2822.0, 2936.0, 4681.0, 3813.0,
            3931.0, 4806.0, 4007.0,
        ];
        let armed = [
            1590.0, 1456.0, 1616.0, 1650.0, 3099.0, 3594.0, 3547.0, 3350.0, 3048.0, 2857.0, 2798.0, 2637.0, 2552.0,
            2514.0, 2572.0, 2827.0,
        ];
        let population = [
            107608.0, 108632.0, 109773.0, 110929.0, 112075.0, 113270.0, 115094.0, 116219.0, 117388.0, 118734.0,
            120445.0, 121950.0, 123366.0, 125368.0, 127852.0, 130081.0,
        ];
        let year: Vec<f64> = (1947..1963).map(f64::from).collect();
        let employed = [
            60323.0, 61122.0, 60171.0, 61187.0, 63221.0, 63639.0, 64989.0, 63761.0, 66019.0, 67857.0, 68169.0, 66513.0,
            68655.0, 69564.0, 69331.0, 70551.0,
        ];
        let columns = [
            gnp_deflator.to_vec(),
            gnp.to_vec(),
            unemployed.to_vec(),
            armed.to_vec(),
            population.to_vec(),
            year,
            employed.to_vec(),
        ];
        let model = model(&columns, 0.0).unwrap();
        near(model.intercept, -3482258.63459582, 1e-9);
        let certified = [
            15.0618722713733,
            -0.358191792925910e-1,
            -2.02022980381683,
            -1.03322686717359,
            -0.511041056535807e-1,
            1829.15146461355,
        ];
        for (weight, certified) in model.weights.iter().zip(certified) {
            near(*weight, certified, 1e-9);
        }
        near(model.r2.unwrap(), 0.995479004577296, 1e-9);
        assert_eq!((model.rank, model.rows), (6, 16));
    }

    #[test]
    fn timestamps_keep_their_digits() {
        let n = 20_000;
        let time: Vec<f64> = (0..n).map(|i| 1.7e9 + f64::from((i * 7919) % n) / 32768.0).collect();
        let other: Vec<f64> = (0..n).map(|i| f64::from(i % 17) - 8.0).collect();
        let y = time
            .iter()
            .zip(&other)
            .map(|(t, o)| 3.0 * (t - 1.7e9) + 0.5 * o + 1.0)
            .collect();
        let model = model(&[time, other, y], 0.0).unwrap();
        near(model.weights[0], 3.0, 1e-9);
        near(model.weights[1], 0.5, 1e-9);
    }

    #[test]
    fn inputs_that_follow_from_others_get_no_weight() {
        let x: Vec<f64> = (0..50).map(|i| f64::from(i * i % 23)).collect();
        let constant = vec![0.1; 50];
        let twice = x.iter().map(|x| 2.0 * x - 1.0).collect();
        let y = x.iter().map(|x| 5.0 - 0.25 * x).collect();
        let model = model(&[x, constant, twice, y], 0.0).unwrap();
        near(model.weights[0], -0.25, 1e-12);
        near(model.intercept, 5.0, 1e-12);
        assert_eq!(&model.weights[1..], &[0.0, 0.0]);
        assert_eq!(model.rank, 1);
        near(model.r2.unwrap(), 1.0, 1e-12);
    }

    /// Fewer rows than inputs: a model that goes through all of them.
    #[test]
    fn fewer_rows_than_inputs() {
        let (a, b, c) = (vec![1.0, 2.0, 4.0], vec![3.0, 1.0, 2.0], vec![0.0, 5.0, 1.0]);
        let y = [1.0, 0.0, 7.0];
        let model = model(&[a.clone(), b.clone(), c.clone(), y.to_vec()], 0.0).unwrap();
        assert_eq!((model.rank, model.weights[2]), (2, 0.0));
        for row in 0..3 {
            let given = model.intercept + model.weights[0] * a[row] + model.weights[1] * b[row];
            assert!((given - y[row]).abs() < 1e-12);
        }
    }

    /// One input: `weight = Sxy / (Sxx + alpha)`.
    #[test]
    fn ridge() {
        let (x, y) = (vec![1.0, 2.0, 3.0, 4.0], vec![2.0, 3.0, 5.0, 6.0]);
        let model = model(&[x, y], 2.0).unwrap();
        near(model.weights[0], 7.0 / (5.0 + 2.0), 1e-14);
        near(model.intercept, 4.0 - 2.5, 1e-14);
        // it leaves 10 - 2 * 7 + 5 = 1 of 10
        near(model.r2.unwrap(), 0.9, 1e-14);
    }

    #[test]
    fn few_rows_and_ends_of_the_range() {
        let one = model(&[vec![3.0], vec![7.0]], 0.0).unwrap();
        assert_eq!((one.intercept, one.weights[0], one.rank, one.r2), (7.0, 0.0, 0, None));
        let tiny = model(&[vec![1e-140, 2e-140, 4e-140], vec![1e130, 2e130, 4e130]], 0.0).unwrap();
        near(tiny.weights[0], 1e270, 1e-12);
        let large = model(&[vec![1e200, 2e200], vec![1.0, 2.0]], 0.0);
        assert!(large.unwrap_err().to_string().contains("too large"));
    }
}
