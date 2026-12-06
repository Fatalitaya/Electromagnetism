//! Equilibrate small matrices by row, then perform LU elimination with partial pivoting.
use crate::model::element::rejected;
use em_protocol::contract::Diagnostic;

/// Eliminate on a copy of the finite row-major square matrix and diagnose singular or nearly
/// singular systems.
pub fn solve(matrix: &[f64], rhs: &[f64]) -> Result<Vec<f64>, Diagnostic> {
    eliminate(matrix, rhs, false)
}

pub(super) fn solve_ports(matrix: &[f64], rhs: &[f64]) -> Result<Vec<f64>, Diagnostic> {
    super::progress::linear_solve();
    super::progress::reduced_dimension(rhs.len());
    eliminate(matrix, rhs, true)
}

fn eliminate(matrix: &[f64], rhs: &[f64], profile_ports: bool) -> Result<Vec<f64>, Diagnostic> {
    let factor_start = profile_ports.then(super::progress::timer).flatten();
    let n = rhs.len();
    if n.checked_mul(n) != Some(matrix.len()) || matrix.iter().chain(rhs).any(|x| !x.is_finite()) {
        return Err(rejected(
            "Invalid dense system dimensions or non-finite coefficients",
        ));
    }
    let mut a = matrix.to_vec();
    let mut b = rhs.to_vec();
    for row in 0..n {
        let scale = a[row * n..(row + 1) * n]
            .iter()
            .fold(0.0_f64, |s, v| s.max(v.abs()));
        if scale == 0.0 {
            return Err(rejected("Singular system: empty equation"));
        }
        for value in &mut a[row * n..(row + 1) * n] {
            *value /= scale;
        }
        b[row] /= scale;
    }
    for col in 0..n {
        let pivot = (col..n)
            .max_by(|&i, &j| a[i * n + col].abs().total_cmp(&a[j * n + col].abs()))
            .unwrap();
        if a[pivot * n + col].abs() <= 64.0 * f64::EPSILON {
            return Err(rejected(
                "Singular or ill-conditioned system: dependent branch constraints",
            ));
        }
        if pivot != col {
            let (top, bottom) = a.split_at_mut(pivot * n);
            top[col * n..(col + 1) * n].swap_with_slice(&mut bottom[..n]);
            b.swap(col, pivot);
        }
        let (upper, lower) = a.split_at_mut((col + 1) * n);
        let pivot_row = &upper[col * n..];
        let pivot_rhs = b[col];
        for (row, rhs_row) in lower.chunks_exact_mut(n).zip(&mut b[col + 1..]) {
            let factor = row[col] / pivot_row[col];
            row[col] = factor;
            for (value, &coefficient) in row[col + 1..].iter_mut().zip(&pivot_row[col + 1..]) {
                *value -= factor * coefficient;
            }
            *rhs_row -= factor * pivot_rhs;
        }
    }
    super::progress::factored(factor_start, n, true);
    let solve_start = profile_ports.then(super::progress::timer).flatten();
    let mut x = vec![0.0; n];
    for row in (0..n).rev() {
        let tail: f64 = (row + 1..n).map(|j| a[row * n + j] * x[j]).sum();
        x[row] = (b[row] - tail) / a[row * n + row];
    }
    super::progress::substituted(solve_start, false);
    if x.iter().any(|v| !v.is_finite()) {
        return Err(rejected("Non-finite linear solution"));
    }
    for row in 0..n {
        let mut product = 0.0;
        let mut magnitude = 0.0;
        for (&coefficient, &value) in matrix[row * n..(row + 1) * n].iter().zip(&x) {
            let term = coefficient * value;
            product += term;
            magnitude += term.abs();
        }
        let scale = rhs[row].abs() + magnitude;
        let residual = (product - rhs[row]).abs();
        if !scale.is_finite()
            || !residual.is_finite()
            || residual > 1e-10 * scale.max(f64::MIN_POSITIVE)
        {
            return Err(rejected("Linear backward residual exceeded tolerance"));
        }
    }
    Ok(x)
}
