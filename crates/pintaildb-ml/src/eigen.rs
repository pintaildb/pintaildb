//! The eigenvalues and eigenvectors of a symmetric matrix: Householder's reduction to three diagonals, then the QL method
//! with implicit shifts (`tred2` and `tql2` of EISPACK, in the form of the public domain library JAMA). One thread and plain
//! arithmetic, so that every machine gives the same digits.

use pintaildb_common::{Error, ErrorKind, Result};

/// How often the QL method may repeat for one eigenvalue; it takes about 2.
const MOST_STEPS: usize = 100;

/// The eigenvalues of a matrix, and at the place of each the eigenvector, of length 1.
pub struct Eigen {
    pub values: Vec<f64>,
    /// one after another, `values.len()` numbers each
    pub vectors: Vec<f64>,
}

impl Eigen {
    pub fn vector(&self, i: usize) -> &[f64] {
        let size = self.values.len();
        &self.vectors[i * size..][..size]
    }
}

/// Of `matrix`, `size` rows of `size` finite numbers of 1 or less, which is symmetric. In no order.
pub fn eigen(matrix: Vec<f64>, size: usize) -> Result<Eigen> {
    let mut vectors = matrix;
    let (mut values, mut beside) = reduce(&mut vectors, size);
    turn(&mut vectors, &mut values, &mut beside)?;
    Ok(Eigen { values, vectors })
}

/// Turns the matrix into one of three diagonals: the main one and that beside it, from its second place. `v` becomes the
/// turn, column by column.
fn reduce(v: &mut [f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    // the number in row `row` of column `column`: the loops go along columns
    let at = |row: usize, column: usize| column * n + row;
    let mut d: Vec<f64> = (0..n).map(|j| v[at(n - 1, j)]).collect();
    let mut e = vec![0.0; n];
    for i in (1..n).rev() {
        let mut h = 0.0;
        let scale: f64 = d[..i].iter().map(|value| value.abs()).sum();
        if scale == 0.0 {
            e[i] = d[i - 1];
            for j in 0..i {
                d[j] = v[at(i - 1, j)];
                v[at(i, j)] = 0.0;
                v[at(j, i)] = 0.0;
            }
        } else {
            for value in &mut d[..i] {
                *value /= scale;
                h += *value * *value;
            }
            let f = d[i - 1];
            let g = if f > 0.0 { -h.sqrt() } else { h.sqrt() };
            e[i] = scale * g;
            h -= f * g;
            d[i - 1] = f - g;
            e[..i].fill(0.0);
            for j in 0..i {
                let f = d[j];
                v[at(j, i)] = f;
                let mut g = e[j] + v[at(j, j)] * f;
                let column = &v[at(j + 1, j)..at(i, j)];
                for ((value, d), e) in column.iter().zip(&d[j + 1..i]).zip(&mut e[j + 1..i]) {
                    g += value * d;
                    *e += value * f;
                }
                e[j] = g;
            }
            let mut f = 0.0;
            for (e, d) in e[..i].iter_mut().zip(&d[..i]) {
                *e /= h;
                f += *e * d;
            }
            let half = f / (h + h);
            for (e, d) in e[..i].iter_mut().zip(&d[..i]) {
                *e -= half * d;
            }
            for j in 0..i {
                let (f, g) = (d[j], e[j]);
                let column = &mut v[at(j, j)..at(i, j)];
                for ((value, d), e) in column.iter_mut().zip(&d[j..i]).zip(&e[j..i]) {
                    *value -= f * e + g * d;
                }
                d[j] = v[at(i - 1, j)];
                v[at(i, j)] = 0.0;
            }
        }
        d[i] = h;
    }
    // the turns, one after another
    for i in 0..n - 1 {
        v[at(n - 1, i)] = v[at(i, i)];
        v[at(i, i)] = 1.0;
        let h = d[i + 1];
        let (before, next) = v.split_at_mut(at(0, i + 1));
        let next = &mut next[..=i];
        if h != 0.0 {
            for (d, value) in d.iter_mut().zip(&*next) {
                *d = value / h;
            }
            for j in 0..=i {
                let column = &mut before[at(0, j)..=at(i, j)];
                let g: f64 = next.iter().zip(&*column).map(|(a, b)| a * b).sum();
                for (value, d) in column.iter_mut().zip(&d) {
                    *value -= g * d;
                }
            }
        }
        next.fill(0.0);
    }
    for (j, d) in d.iter_mut().enumerate() {
        *d = std::mem::replace(&mut v[at(n - 1, j)], 0.0);
    }
    v[at(n - 1, n - 1)] = 1.0;
    e[0] = 0.0;
    (d, e)
}

/// Turns `v` on until the numbers `e` beside the diagonal `d` are gone: `d` has the eigenvalues then.
fn turn(v: &mut [f64], d: &mut [f64], e: &mut [f64]) -> Result<()> {
    let n = d.len();
    e.rotate_left(1);
    e[n - 1] = 0.0;
    let (mut shifted, mut largest) = (0.0, 0.0f64);
    for l in 0..n {
        largest = largest.max(d[l].abs() + e[l].abs());
        let none = f64::EPSILON * largest;
        let m = (l..n).find(|&m| e[m].abs() <= none).unwrap_or(n - 1);
        let mut steps = 0;
        while m > l && e[l].abs() > none {
            steps += 1;
            if steps > MOST_STEPS {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "the eigenvalues of the covariances of the inputs were not found",
                ));
            }
            let g = d[l];
            let p = (d[l + 1] - g) / (2.0 * e[l]);
            let r = if p < 0.0 { -length(p, 1.0) } else { length(p, 1.0) };
            d[l] = e[l] / (p + r);
            d[l + 1] = e[l] * (p + r);
            let next = d[l + 1];
            let h = g - d[l];
            d[l + 2..].iter_mut().for_each(|value| *value -= h);
            shifted += h;

            let mut p = d[m];
            let (mut c, mut c2, mut c3) = (1.0, 1.0, 1.0);
            let (mut s, mut s2) = (0.0, 0.0);
            let beside = e[l + 1];
            for i in (l..m).rev() {
                (c3, c2, s2) = (c2, c, s);
                let (g, h) = (c * e[i], c * p);
                let r = length(p, e[i]);
                e[i + 1] = s * r;
                (s, c) = (e[i] / r, p / r);
                p = c * d[i] - s * g;
                d[i + 1] = h + s * (c * g + s * d[i]);
                let (first, second) = v[i * n..][..2 * n].split_at_mut(n);
                for (a, b) in first.iter_mut().zip(second) {
                    (*a, *b) = (c * *a - s * *b, s * *a + c * *b);
                }
            }
            let p = -s * s2 * c3 * beside * e[l] / next;
            e[l] = s * p;
            d[l] = c * p;
        }
        d[l] += shifted;
        e[l] = 0.0;
    }
    Ok(())
}

/// `sqrt(a^2 + b^2)`, also where the squares are too small or large for a DOUBLE. (`hypot` differs between machines.)
fn length(a: f64, b: f64) -> f64 {
    let (small, large) = (a.abs().min(b.abs()), a.abs().max(b.abs()));
    if large == 0.0 {
        return 0.0;
    }
    let part = small / large;
    large * (1.0 + part * part).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that the vectors are at right angles and of length 1, and that they give the matrix again.
    fn check(matrix: &[f64], n: usize) -> Eigen {
        let given = eigen(matrix.to_vec(), n).unwrap();
        let tolerance = 1e-14 * n.max(10) as f64;
        for i in 0..n {
            for j in 0..n {
                let product: f64 = given.vector(i).iter().zip(given.vector(j)).map(|(a, b)| a * b).sum();
                let expected = if i == j { 1.0 } else { 0.0 };
                assert!(
                    (product - expected).abs() < tolerance,
                    "{n}: vectors {i} and {j}: {product}"
                );
                let again: f64 = (0..n)
                    .map(|k| given.values[k] * given.vector(k)[i] * given.vector(k)[j])
                    .sum();
                assert!(
                    (again - matrix[i * n + j]).abs() < tolerance,
                    "{n}: {again}, not {}",
                    matrix[i * n + j]
                );
            }
        }
        given
    }

    #[test]
    fn vectors_and_values_give_the_matrix_again() {
        let mut state = 7u64;
        for n in [1, 2, 3, 5, 20, 60] {
            // of 1 or less, some of them 0
            let mut matrix = vec![0.0; n * n];
            for i in 0..n {
                for j in 0..=i {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let value = (state >> 40) as f64 / (1u64 << 23) as f64 - 1.0;
                    let value = if state >> 32 & 7 == 0 { 0.0 } else { value };
                    (matrix[i * n + j], matrix[j * n + i]) = (value, value);
                }
            }
            check(&matrix, n);
        }
    }

    #[test]
    fn matrices_that_are_special() {
        for n in [1, 2, 6] {
            assert!(check(&vec![0.0; n * n], n).values.iter().all(|value| *value == 0.0));
            // all 1: one eigenvalue is n, the others are 0
            let mut values = check(&vec![1.0; n * n], n).values;
            values.sort_by(f64::total_cmp);
            assert!((values[n - 1] - n as f64).abs() < 1e-14);
            assert!(values[..n - 1].iter().all(|value| value.abs() < 1e-14));
        }
        // sizes that differ a lot, the smallest first and last
        for sizes in [[1e-250, 1e-9, 1.0], [1.0, 1e-9, 1e-250]] {
            let mut matrix = vec![0.0; 9];
            for i in 0..3 {
                for j in 0..3 {
                    let factor: f64 = if i == j { 1.0 } else { 0.5 };
                    matrix[i * 3 + j] = factor * f64::sqrt(sizes[i]) * f64::sqrt(sizes[j]);
                }
            }
            check(&matrix, 3);
        }
    }

    /// Not a check: prints how long it takes. For `cargo test --release -p pintaildb-ml -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn time_by_size() {
        for n in [100usize, 300, 1000] {
            let matrix = (0..n * n)
                .map(|at| {
                    let (i, j) = (at / n, at % n);
                    (i.min(j) * 7919 % 1009) as f64 / 1009.0 / (1 + i.abs_diff(j)) as f64
                })
                .collect();
            let start = std::time::Instant::now();
            let values = eigen(matrix, n).unwrap().values;
            println!("{n} inputs: {:?} ({})", start.elapsed(), values[0]);
        }
    }
}
