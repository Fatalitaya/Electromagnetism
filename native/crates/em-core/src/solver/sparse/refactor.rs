//! Optional small-system comparison for native replay. Reuse the pivot
//! permutation and, in local mode, the unchanged prefix of LU columns.
use super::{Matrix, Symbolic};
use crate::solver::progress;
use std::sync::OnceLock;

pub(super) struct Factors {
    columns: Vec<f64>,
    lu: Vec<f64>,
    permutation: Vec<usize>,
}

pub(super) fn solve(matrix: &Matrix, rhs: &[f64], symbolic: &Symbolic) -> Option<Vec<f64>> {
    static LOCAL: OnceLock<Option<bool>> = OnceLock::new();
    let local = (*LOCAL.get_or_init(|| match std::env::var("EM_NEWTON_FACTORS").as_deref() {
        Ok("fixed") => Some(false),
        Ok("local") => Some(true),
        _ => None,
    }))?;
    let n = rhs.len();
    if n != matrix.rows.len() || !(1..=64).contains(&n) {
        return None;
    }
    let start = progress::timer();
    let mut columns = vec![0.0; n * n];
    let mut b = Vec::with_capacity(n);
    for (i, row) in matrix.rows.iter().enumerate() {
        let scale = row.values().fold(0.0_f64, |a, v| a.max(v.abs()));
        if scale == 0.0 {
            return None;
        }
        b.push(rhs[i] / scale);
        for (&j, &value) in row.iter() {
            columns[j * n + i] = value / scale;
        }
    }
    let cached = symbolic.newton_factors.lock().unwrap().take();
    let reuse_pivots = cached.is_some();
    let mut factors = cached.unwrap_or_else(|| Factors {
        columns: Vec::new(),
        lu: vec![0.0; n * n],
        permutation: (0..n).collect(),
    });
    let first = if reuse_pivots {
        let change = columns
            .chunks_exact(n)
            .zip(factors.columns.chunks_exact(n))
            .position(|(a, b)| a != b);
        change.map_or(n, |col| if local { col } else { 0 })
    } else {
        0
    };
    let lu = &mut factors.lu;
    let perm = &mut factors.permutation;
    for j in first..n {
        for i in 0..n {
            let mut value = columns[j * n + perm[i]];
            for k in 0..j.min(i) {
                value -= lu[k * n + i] * lu[j * n + k];
            }
            lu[j * n + i] = value;
        }
        let pivot = (j..n).max_by(|&a, &b| lu[j * n + a].abs().total_cmp(&lu[j * n + b].abs()))?;
        if reuse_pivots {
            // Fall back to the full pivoted solver on loss of pivot quality.
            if lu[j * n + j].abs() < 0.1 * lu[j * n + pivot].abs() {
                return None;
            }
        } else if j != pivot {
            perm.swap(j, pivot);
            for k in 0..=j {
                lu.swap(k * n + j, k * n + pivot);
            }
        }
        let diagonal = lu[j * n + j];
        if !diagonal.is_finite() || diagonal.abs() <= 64.0 * f64::EPSILON {
            return None;
        }
        for i in j + 1..n {
            lu[j * n + i] /= diagonal;
        }
    }
    if first < n {
        progress::factored(start, n, false);
    }
    let start = progress::timer();
    let mut x: Vec<_> = perm.iter().map(|&i| b[i]).collect();
    for i in 0..n {
        for j in 0..i {
            x[i] -= lu[j * n + i] * x[j];
        }
    }
    for i in (0..n).rev() {
        for j in i + 1..n {
            x[i] -= lu[j * n + i] * x[j];
        }
        x[i] /= lu[i * n + i];
    }
    for (i, &value) in rhs.iter().enumerate() {
        let scale = value.abs() + matrix.row_magnitude(i, &x);
        let defect = (matrix.row_product(i, &x) - value).abs();
        if !defect.is_finite() || !scale.is_finite() || defect > 1e-12 * scale {
            return None;
        }
    }
    factors.columns = columns;
    *symbolic.newton_factors.lock().unwrap() = Some(factors);
    progress::linear_solve();
    progress::substituted(start, first == n);
    Some(x)
}
