//! Equilibrate small matrices by row, then perform LU elimination with partial pivoting.
use crate::model::element::rejected;
use em_protocol::contract::Diagnostic;

/// Eliminate on a copy of the finite row-major square matrix and diagnose singular or nearly
/// singular systems.
pub fn solve(matrix: &[f64], rhs: &[f64]) -> Result<Vec<f64>, Diagnostic> {
    eliminate(matrix, rhs, SolveKind::Full)
}

#[derive(Clone, Copy, PartialEq)]
enum SolveKind {
    Full,
    Port,
}
/// The converter constructs a fresh Jacobian at each iteration. Eliminate
/// directly on those scratch rows, retaining the pivoted and equilibrated
/// solve with backward-error checks for the final undamped correction.
pub(super) fn carrier_step<const N: usize>(
    matrix: &mut [f64],
    rhs: &mut [f64],
    balanced: bool,
) -> Result<(), Diagnostic> {
    let n = rhs.len();
    super::progress::linear_solve();
    super::progress::reduced_dimension(n);
    if balanced {
        let mut x = [0.; N];
        eliminate_into(matrix, rhs, &mut x[..n], SolveKind::Port)?;
        rhs.copy_from_slice(&x[..n]);
    } else {
        let mut rows = [(0, 0.); N];
        factor(matrix, &mut rows[..n], rhs, true)?;
        back_substitute(matrix, rhs, true);
        if rhs.iter().any(|v| !v.is_finite()) {
            return Err(rejected("Non-finite converter correction"));
        }
    }
    Ok(())
}

pub(super) fn solve_ports(matrix: &[f64], rhs: &[f64]) -> Result<Vec<f64>, Diagnostic> {
    super::progress::linear_solve();
    super::progress::reduced_dimension(rhs.len());
    eliminate(matrix, rhs, SolveKind::Port)
}

fn eliminate(matrix: &[f64], rhs: &[f64], kind: SolveKind) -> Result<Vec<f64>, Diagnostic> {
    let mut x = vec![0.0; rhs.len()];
    eliminate_into(matrix, rhs, &mut x, kind)?;
    Ok(x)
}

pub(super) fn solve_bridge(matrix: &[f64; 256], rhs: &[f64; 16]) -> Result<[f64; 16], Diagnostic> {
    super::progress::linear_solve();
    super::progress::reduced_dimension(rhs.len());
    let mut x = [0.0; 16];
    eliminate_into(matrix, rhs, &mut x, SolveKind::Port)?;
    Ok(x)
}

fn eliminate_into(
    matrix: &[f64],
    rhs: &[f64],
    x: &mut [f64],
    kind: SolveKind,
) -> Result<(), Diagnostic> {
    let port_system = kind != SolveKind::Full;
    let n = rhs.len();
    let mut lu = smallvec::SmallVec::<[f64; 256]>::from_slice(matrix);
    let mut rows: smallvec::SmallVec<[(usize, f64); 16]> = smallvec::smallvec![(0usize, 0.0); n];
    let mut b = smallvec::SmallVec::<[f64; 24]>::from_slice(rhs);
    factor(&mut lu, &mut rows, &mut b, port_system)?;
    substitute(matrix, rhs, x, &lu, &rows, &mut b, port_system)
}

/// The reconstructed stage and its roundoff corrections share the last
/// Newton Jacobian. Keep both the original equations and their pivoted LU.
pub(super) struct PortSystem {
    matrix: Vec<f64>,
    lu: Vec<f64>,
    rows: Vec<(usize, f64)>,
}

pub(super) type PortValues = smallvec::SmallVec<[f64; 24]>;

impl PortSystem {
    pub(super) fn new(n: usize) -> Self {
        Self {
            matrix: vec![0.0; n * n],
            lu: vec![0.0; n * n],
            rows: vec![(0, 0.0); n],
        }
    }

    pub(super) fn refactor(
        &mut self,
        rhs: &mut [f64],
        assemble: impl FnOnce(&mut [f64], &mut [f64]),
    ) -> Result<PortValues, Diagnostic> {
        self.matrix.fill(0.0);
        assemble(&mut self.matrix, rhs);
        self.lu.copy_from_slice(&self.matrix);
        let mut b = smallvec::SmallVec::<[f64; 24]>::from_slice(rhs);
        factor(&mut self.lu, &mut self.rows, &mut b, true)?;
        self.finish(rhs, &mut b)
    }

    pub(super) fn solve(&self, rhs: &[f64]) -> Result<PortValues, Diagnostic> {
        if rhs.len() != self.rows.len() || rhs.iter().any(|v| !v.is_finite()) {
            return Err(rejected("Invalid port correction"));
        }
        let mut b = smallvec::SmallVec::<[f64; 24]>::new();
        for (i, &(row, scale)) in self.rows.iter().enumerate() {
            let mut value = rhs[row] / scale;
            for (j, &previous) in b.iter().enumerate() {
                value -= self.lu[i * rhs.len() + j] * previous;
            }
            b.push(value);
        }
        self.finish(rhs, &mut b)
    }

    fn finish(&self, rhs: &[f64], b: &mut [f64]) -> Result<PortValues, Diagnostic> {
        super::progress::linear_solve();
        super::progress::reduced_dimension(rhs.len());
        let mut x = PortValues::from_elem(0.0, rhs.len());
        substitute(&self.matrix, rhs, &mut x, &self.lu, &self.rows, b, true)?;
        Ok(x)
    }
}

fn factor(
    a: &mut [f64],
    rows: &mut [(usize, f64)],
    b: &mut [f64],
    port_system: bool,
) -> Result<(), Diagnostic> {
    let factor_start = port_system.then(super::progress::timer).flatten();
    let n = b.len();
    if rows.len() != n
        || n.checked_mul(n) != Some(a.len())
        || a.iter().chain(b.iter()).any(|x| !x.is_finite())
    {
        return Err(rejected(
            "Invalid dense system dimensions or non-finite coefficients",
        ));
    }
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
        rows[row] = (row, scale);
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
            rows.swap(col, pivot);
        }
        let (upper, lower) = a.split_at_mut((col + 1) * n);
        let pivot_row = &upper[col * n..];
        let pivot_rhs = b[col];
        for (row, rhs_row) in lower.chunks_exact_mut(n).zip(&mut b[col + 1..]) {
            if row[col] == 0.0 {
                continue;
            }
            let factor = row[col] / pivot_row[col];
            row[col] = factor;
            for (value, &coefficient) in row[col + 1..].iter_mut().zip(&pivot_row[col + 1..]) {
                *value -= factor * coefficient;
            }
            *rhs_row -= factor * pivot_rhs;
        }
    }
    super::progress::factored(factor_start, n, true);
    Ok(())
}

fn back_substitute(a: &[f64], x: &mut [f64], port_system: bool) {
    let n = x.len();
    let solve_start = port_system.then(super::progress::timer).flatten();
    for row in (0..n).rev() {
        let tail: f64 = (row + 1..n).map(|j| a[row * n + j] * x[j]).sum();
        x[row] = (x[row] - tail) / a[row * n + row];
    }
    super::progress::substituted(solve_start, false);
}

fn substitute(
    matrix: &[f64],
    rhs: &[f64],
    x: &mut [f64],
    a: &[f64],
    rows: &[(usize, f64)],
    b: &mut [f64],
    port_system: bool,
) -> Result<(), Diagnostic> {
    let n = rhs.len();
    x.copy_from_slice(b);
    back_substitute(a, x, port_system);
    // Large differences in port impedances can spoil the componentwise
    // backward error even when the pivoted system is well conditioned.
    // Reuse the equilibrated LU before falling back to the full network.
    for attempt in 0..=2 {
        if x.iter().any(|v| !v.is_finite()) {
            return Err(rejected("Non-finite linear solution"));
        }
        let mut balanced = true;
        for row in 0..n {
            let mut product = 0.0;
            let mut magnitude = 0.0;
            for (&coefficient, &value) in matrix[row * n..(row + 1) * n].iter().zip(x.iter()) {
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
                balanced = false;
                break;
            }
        }
        if balanced {
            return Ok(());
        }
        if !port_system || attempt == 2 {
            break;
        }
        let timing = super::progress::timer();
        // Prior multipliers were swapped with each complete pivot row,
        // so apply the final row permutation before forward substitution.
        for (i, &(row, scale)) in rows.iter().enumerate() {
            let mut defect = rhs[row];
            for (&coefficient, &value) in matrix[row * n..(row + 1) * n].iter().zip(x.iter()) {
                defect = (-coefficient).mul_add(value, defect);
            }
            let mut d = defect / scale;
            for j in 0..i {
                d -= a[i * n + j] * b[j];
            }
            b[i] = d;
        }
        for i in (0..n).rev() {
            let tail: f64 = (i + 1..n).map(|j| a[i * n + j] * b[j]).sum();
            b[i] = (b[i] - tail) / a[i * n + i];
            x[i] += b[i];
        }
        super::progress::substituted(timing, true);
    }
    Err(rejected("Linear backward residual exceeded tolerance"))
}
