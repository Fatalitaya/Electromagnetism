//! Bounded, one-off LU experiment. Keep the sparse f64 input intact for
//! residuals and for fallback. No f32 factor can enter a shared factor cache.
use super::Matrix;
use crate::solver::{cooperative::checkpoint, experiment as stats, progress};
use std::sync::atomic::Ordering::Relaxed;

struct Lu {
    a: Vec<f32>,
    order: Vec<usize>,
    scales: Vec<f64>,
}

impl Lu {
    async fn factor(matrix: &Matrix) -> Option<Self> {
        let n = matrix.rows.len();
        let mut a = vec![0.0f32; n * n];
        let mut order: Vec<_> = (0..n).collect();
        let mut scales = Vec::with_capacity(n);
        let mut norm = 0.0f64;
        for row in 0..n {
            let entries = matrix.coefficients(row);
            let scale = entries.iter().fold(0.0f64, |v, &(_, x)| v.max(x.abs()));
            if !scale.is_normal() {
                return None;
            }
            scales.push(scale);
            let mut sum = 0.0;
            for &(j, value) in entries {
                let scaled = value / scale;
                a[row * n + j] = scaled as f32;
                if !a[row * n + j].is_normal() {
                    return None;
                }
                sum += scaled.abs();
            }
            norm = norm.max(sum);
        }
        for k in 0..n {
            checkpoint().await;
            let pivot =
                (k..n).max_by(|&i, &j| a[i * n + k].abs().total_cmp(&a[j * n + k].abs()))?;
            let d = a[pivot * n + k];
            if !d.is_finite() || d.abs() <= 32.0 * f32::EPSILON {
                return None;
            }
            if pivot != k {
                for j in 0..n {
                    a.swap(pivot * n + j, k * n + j);
                }
                order.swap(pivot, k);
            }
            for i in k + 1..n {
                if a[i * n + k] == 0.0 {
                    continue;
                }
                let multiplier = a[i * n + k] / d;
                a[i * n + k] = multiplier;
                for j in k + 1..n {
                    a[i * n + j] -= multiplier * a[k * n + j];
                }
            }
        }
        // Bound the inverse norm of the computed equilibrated factors by
        // propagating |rhs| <= 1 through both triangular solves.
        let mut bound = vec![1.0; n];
        for i in 0..n {
            for j in 0..i {
                bound[i] += f64::from(a[i * n + j]).abs() * bound[j];
            }
        }
        for i in (0..n).rev() {
            for j in i + 1..n {
                bound[i] += f64::from(a[i * n + j]).abs() * bound[j];
            }
            bound[i] /= f64::from(a[i * n + i]).abs();
            if !bound[i].is_finite() || norm * bound[i] * f64::from(f32::EPSILON) >= 0.1 {
                return None;
            }
        }
        Some(Self { a, order, scales })
    }

    fn apply(&self, rhs: &[f64], delta: &mut [f32]) -> bool {
        let n = rhs.len();
        for (i, &row) in self.order.iter().enumerate() {
            let mut v = (rhs[row] / self.scales[row]) as f32;
            for j in 0..i {
                v -= self.a[i * n + j] * delta[j];
            }
            delta[i] = v;
        }
        for i in (0..n).rev() {
            let mut v = delta[i];
            for j in i + 1..n {
                v -= self.a[i * n + j] * delta[j];
            }
            delta[i] = v / self.a[i * n + i];
            if !delta[i].is_finite() {
                return false;
            }
        }
        true
    }
}

pub(super) async fn solve(
    matrix: &Matrix,
    rhs: &[f64],
    blocks: &[Vec<usize>],
    reduced: bool,
) -> Option<Vec<f64>> {
    let n = rhs.len();
    let timer = progress::timer();
    let start = stats::options().diagnostics.then(std::time::Instant::now);
    let factors = Lu::factor(matrix).await;
    if let Some(start) = start {
        stats::FACTOR_NS.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
    }
    let Some(lu) = factors else {
        stats::count(&stats::CONDITION);
        return None;
    };
    progress::factored(timer, n, reduced);
    let timer = progress::timer();
    let mut x = vec![0.0f64; n];
    let mut delta = vec![0.0f32; n];
    let mut residual = rhs.to_vec();
    let mut norms = vec![0.0f64; n];
    let mut last = f64::INFINITY;
    for correction in 0..=4 {
        checkpoint().await;
        if correction > 0 {
            stats::count(&stats::CORRECTIONS);
        }
        if !lu.apply(&residual, &mut delta) {
            break;
        }
        for i in 0..n {
            x[i] += f64::from(delta[i]);
        }
        for block in blocks {
            let norm = block.iter().fold(0.0f64, |v, &i| v.max(x[i].abs()));
            for &i in block {
                norms[i] = norm;
            }
        }
        if matrix.check_solution(&x, &norms, rhs).await.is_ok() {
            stats::count(&stats::MIXED);
            progress::substituted(timer, false);
            return Some(x);
        }
        let mut error = 0.0f64;
        for i in 0..n {
            residual[i] = rhs[i] - matrix.row_product(i, &x);
            error = error.max(residual[i].abs() / lu.scales[i]);
        }
        if !error.is_finite() || error >= last {
            break;
        }
        last = error;
    }
    stats::count(&stats::STALLED);
    None
}
