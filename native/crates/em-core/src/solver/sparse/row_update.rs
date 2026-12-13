//! Reuse a pivoted two-stage matrix while only a few radio port laws change.
//! For J = A + U D, U selects equations and D contains their row changes.
//! Solve (I + D A^-1 U) c = D A^-1 b, then x = A^-1 b - A^-1 U c.
use super::{FactorCache, Matrix, Symbolic};
use crate::solver::linear;
use std::sync::{Arc, Mutex, OnceLock};

// A carrier period spans several dyadic steps around a switching edge.
// Keep only a bounded number of responses for the same immutable device plan.
pub(crate) const CAPACITY: usize = 16;

#[derive(Default)]
pub(crate) struct Cache(Mutex<Vec<Arc<Response>>>);

struct Response {
    fixed: Arc<Matrix>,
    original: Matrix,
    permuted: Matrix,
    factors: FactorCache,
    columns: Vec<OnceLock<Vec<f64>>>,
    // The port product reads all unit responses at one coordinate at a time.
    by_coordinate: OnceLock<Vec<f64>>,
}

impl Cache {
    pub(crate) async fn solve(
        &self,
        fixed: &Arc<Matrix>,
        rows: &[usize],
        matrix: &Matrix,
        rhs: &[f64],
        symbolic: &Symbolic,
        predict: bool,
    ) -> Option<Vec<f64>> {
        let cached = self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|v| Arc::ptr_eq(&v.fixed, fixed))
            .cloned();
        if let Some(hit) = cached.as_ref() {
            if let Some(x) = Self::update(hit, rows, matrix, rhs, symbolic, predict).await {
                return Some(x);
            }
        }
        // A projected RHS is only valid with a reusable response. Let the
        // caller restore the full residual before refactoring on a miss.
        if predict {
            return None;
        }
        // A strongly changing mixer can make the correction ill-conditioned
        // even when the physical matrix is regular. Rebase on that matrix
        // only after the full pivoted solve succeeds.
        let permuted = matrix.permute(symbolic).await.ok()?;
        let factors = FactorCache::default();
        let x = permuted
            .solve_permuted(rhs, symbolic, Some(&factors))
            .await
            .ok()?;
        let response = Arc::new(Response {
            fixed: fixed.clone(),
            original: matrix.clone(),
            permuted,
            factors,
            columns: (0..rows.len()).map(|_| OnceLock::new()).collect(),
            by_coordinate: OnceLock::new(),
        });
        let mut entries = self.0.lock().unwrap();
        if let Some(entry) = entries.iter_mut().find(|e| Arc::ptr_eq(&e.fixed, fixed)) {
            if cached.as_ref().is_some_and(|hit| Arc::ptr_eq(hit, entry)) {
                *entry = response;
            }
        } else {
            if entries.len() >= CAPACITY {
                entries.remove(0);
            }
            entries.push(response);
        }
        Some(x)
    }

    async fn update(
        response: &Response,
        rows: &[usize],
        matrix: &Matrix,
        rhs: &[f64],
        symbolic: &Symbolic,
        predict: bool,
    ) -> Option<Vec<f64>> {
        // Unchanged rows need a column only when they carry a projected
        // forcing term. A full solve already includes them in A^-1 b.
        let active: smallvec::SmallVec<[usize; 24]> = rows
            .iter()
            .enumerate()
            .filter_map(|(i, &r)| {
                (response.original.rows[r] != matrix.rows[r] || (predict && rhs[r] != 0.0))
                    .then_some(i)
            })
            .collect();
        let k = active.len();
        if k == 0 {
            if matrix != &response.original {
                return None;
            }
            return response
                .permuted
                .solve_permuted(rhs, symbolic, Some(&response.factors))
                .await
                .ok();
        }
        // A^-1 b is only an intermediate vector. Fuse permutation and row
        // scaling, and check the residual once, on the corrected solution.
        let mut x = vec![0.0; rhs.len()];
        if !predict {
            let factors = response.factors.get()?;
            crate::solver::progress::linear_solve();
            let timing = crate::solver::progress::timer();
            let mut y: smallvec::SmallVec<[f64; 256]> = symbolic
                .order
                .iter()
                .zip(&factors.elimination.scales)
                .map(|(&row, scale)| scale.divide(rhs[row]))
                .collect();
            factors.elimination.apply(&mut y).await;
            factors
                .upper
                .solve_upper(&mut y, &symbolic.blocks)
                .await
                .ok()?;

            for (i, &row) in symbolic.order.iter().enumerate() {
                x[row] = y[i];
            }
            crate::solver::progress::substituted(timing, true);
        }
        // Build unit responses only for rows that have actually changed.
        // Publish each complete, verified column without holding a lock
        // across the cooperative solve. Concurrent trajectories can race.
        let mut columns = smallvec::SmallVec::<[&[f64]; 24]>::new();
        let mut unit = Vec::new();
        for &index in &active {
            let slot = &response.columns[index];
            if slot.get().is_none() {
                unit.resize(rhs.len(), 0.0);
                let row = rows[index];
                unit[row] = 1.0;
                let column = response
                    .permuted
                    .solve_permuted(&unit, symbolic, Some(&response.factors))
                    .await
                    .ok()?;
                unit[row] = 0.0;
                let _ = slot.set(column);
            }
            columns.push(slot.get()?);
        }
        let packed = if k == rows.len() {
            Some(response.by_coordinate.get_or_init(|| {
                let mut data = vec![0.0; rhs.len() * k];
                for (j, col) in columns.iter().enumerate() {
                    for (r, &v) in col.iter().enumerate() {
                        data[r * k + j] = v;
                    }
                }
                data
            }))
        } else {
            None
        };
        let mut small = smallvec::SmallVec::<[f64; 512]>::from_elem(0.0, k * k);
        let mut projected = smallvec::SmallVec::<[f64; 24]>::new();
        for (i, &source) in active.iter().enumerate() {
            let r = rows[source];
            let old = &response.original.rows[r];
            let new = &matrix.rows[r];
            let target = &mut small[i * k..(i + 1) * k];
            let mut forcing = 0.0;
            let mut accumulate = |j: usize, d: f64| {
                if d == 0.0 {
                    return;
                }
                if !predict {
                    forcing += d * x[j];
                }
                if let Some(data) = packed {
                    for (out, &v) in target.iter_mut().zip(&data[j * k..(j + 1) * k]) {
                        *out += d * v;
                    }
                } else {
                    for (out, col) in target.iter_mut().zip(&columns) {
                        *out += d * col[j];
                    }
                }
            };
            // Merge the two sorted sparse rows, including entries that
            // disappear when a device derivative goes through zero.
            let mut prior = old.0.as_slice();
            for &(j, v) in &new.0 {
                while let Some(&(c, w)) = prior.first()
                    && c < j
                {
                    accumulate(c, -w);
                    prior = &prior[1..];
                }
                if let Some(&(c, w)) = prior.first()
                    && c == j
                {
                    accumulate(j, v - w);
                    prior = &prior[1..];
                } else {
                    accumulate(j, v);
                }
            }
            for &(c, w) in prior {
                accumulate(c, -w);
            }
            // After an undamped Newton update all affine rows hold up to
            // roundoff. For a predictor b = U q, so the entire increment
            // is Z (I + D Z)^-1 q with Z = A^-1 U. Negate q because the
            // common reconstruction below subtracts the port correction.
            projected.push(if predict { -rhs[r] } else { forcing });
            small[i * k + i] += 1.0;
        }
        let correction = linear::solve_ports(&small, &projected).ok()?;
        for (column, c) in columns.into_iter().zip(correction) {
            if c != 0.0 {
                for (xi, &v) in x.iter_mut().zip(column) {
                    *xi -= c * v;
                }
            }
        }
        if predict {
            // This step cannot accept a stage. The caller must reassemble
            // the physical residual and solve the full correction first.
            return x.iter().all(|v| v.is_finite()).then_some(x);
        }
        // Never accept on the small equations alone. Check the same original
        // rows with the same block norms as a fresh pivoted factorization.
        let mut norms = vec![0.0; x.len()];
        for block in &symbolic.blocks {
            let norm = block
                .iter()
                .fold(0.0_f64, |v, &i| v.max(x[symbolic.order[i]].abs()));
            for &i in block {
                norms[symbolic.order[i]] = norm;
            }
        }
        matrix.check_solution(&x, &norms, rhs).await.ok()?;
        Some(x)
    }
}
