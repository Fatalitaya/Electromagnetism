//! Statically condense series nodes while keeping observations, probes and checkpoints in full MNA
//! coordinates.
use super::{ColumnRows, FactorCache, Matrix, Row, Symbolic, MAX_ENTRIES, spend};
use crate::solver::{SolveError, cooperative::checkpoint, progress::FactorUpdate};

struct Pivot {
    row: usize,
    column: usize,
    diagonal: f64,
    tail: Row,
    updates: Vec<(usize, f64)>,
}

pub(crate) struct Reduced {
    matrix: Matrix,
    kept: Vec<usize>,
    full_solve_countdown: std::sync::atomic::AtomicU8,
    boundary_factors: std::sync::Mutex<Vec<(std::sync::Arc<Matrix>,std::sync::Arc<FactorCache>)>>,
    inverse: Vec<usize>,
    blocks: Vec<Vec<usize>>,
    work: usize,
    pivots: Vec<Pivot>,
}

impl Reduced {
    pub(super) async fn compile(original: &Matrix, symbolic: &Symbolic) -> Result<Option<Self>, SolveError> {
        Self::compile_inner(original, symbolic, None, &[]).await
    }

    pub(super) async fn compile_stage(original: &Matrix, symbolic: &Symbolic, changing: &[usize])
        -> Result<Option<Self>, SolveError> {
        if !symbolic.dynamic_cut.is_empty() {
            if let Some(plan) = Self::compile_inner(original, symbolic, Some(changing), &symbolic.dynamic_cut).await? {
                return Ok(Some(plan));
            }
        }
        Self::compile_inner(original, symbolic, Some(changing), &[]).await
    }

    async fn compile_inner(original: &Matrix, symbolic: &Symbolic, changing: Option<&[usize]>, dynamic_cut: &[usize])
        -> Result<Option<Self>, SolveError> {
        if changing.is_none() && symbolic.pivots.is_empty() && symbolic.contacts.is_empty() { return Ok(None); }
        let n = original.rows.len();
        let mut matrix = original.clone();
        let mut columns = ColumnRows::new(n);
        let mut affected = Vec::new();
        for (row, entries) in matrix.rows.iter().enumerate() {
            for &col in entries.keys() { columns.insert(col, row); }
        }
        let mut removed = vec![false; n];
        let mut pivots = Vec::new();
        let mut work = symbolic.work;
        let mut retained_entries = 0usize;
        let pairs = symbolic.pivots.iter().copied()
            .chain(symbolic.contacts.iter().map(|&current| (current, current)));
        let diagonals = symbolic.order.iter().copied().map(|i| (i, i));
        // Eliminate both stages' current equations before the interior KCL
        // rows. Retained port equations then include cross-stage derivatives.
        let dynamic = dynamic_cut.iter().map(|&row| (row, row));
        for (index, (node, current)) in dynamic.chain(pairs).chain(diagonals.filter(|_| changing.is_some())).enumerate() {
            let dynamic_pivot = index < dynamic_cut.len();
            if removed[node] || removed[current] || changing.is_some_and(|rows|
                rows.binary_search(&node).is_ok() || rows.binary_search(&current).is_ok()) {
                if dynamic_pivot { return Ok(None); }
                continue;
            }
            checkpoint().await;
            // Verify that KCL determines current and the constitutive row determines voltage.
            // Storage initialization may change these constraints.
            let kcl = &matrix.rows[node];
            let diagonal_pivot = node == current;
            if diagonal_pivot {
                if kcl.get(&current).is_none() {
                    if dynamic_pivot { return Ok(None); }
                    continue;
                }
            } else if kcl.get(&current).is_none_or(|v| v.abs() != 1.0)
                || kcl.get(&node).is_some()
                || matrix.rows[current].get(&node).is_none_or(|v| v.abs() != 1.0)
            { continue; }
            let count = if diagonal_pivot { 1 } else { 2 };
            for (row, column) in [(node, current), (current, node)].into_iter().take(count) {
                let mut tail = std::mem::take(&mut matrix.rows[row]);
                matrix.entries -= tail.0.len();
                for &col in tail.keys() { columns.remove(col, row); }
                let diagonal = tail.remove(&column).expect("series pivot checked");
                let mut updates = Vec::new();
                columns.rows_from(column, 0, &mut affected);
                columns.clear(column);
                for &target in &affected {
                    checkpoint().await;
                    let factor = matrix.rows[target].remove(&column).expect("indexed coefficient") / diagonal;
                    matrix.entries -= 1;
                    if spend(&mut work, tail.0.len() + 1).is_err() { return Ok(None); }
                    for (&col, &value) in tail.iter() {
                        let previous = matrix.entries;
                        if matrix.add_solver(target, col, -factor * value).is_err() { return Ok(None); }
                        if matrix.entries > previous { columns.insert(col, target); }
                        if matrix.entries < previous { columns.remove(col, target); }
                    }
                    if changing.is_some() && matrix.entries > original.entries { return Ok(None); }
                    updates.push((target, factor));
                }
                retained_entries += tail.0.len() + updates.len();
                if retained_entries > MAX_ENTRIES { return Ok(None); }
                pivots.push(Pivot { row, column, diagonal, tail, updates });
            }
            removed[node] = true;
            removed[current] = true;
        }
        if pivots.is_empty() { return Ok(None); }
        let kept: Vec<_> = symbolic.order.iter().copied().filter(|&i| !removed[i]).collect();
        let mut inverse = vec![usize::MAX; n];
        let mut reduced = Matrix::new(kept.len())?;
        for (i, &row) in kept.iter().enumerate() { inverse[row] = i; }
        for (i, &row) in kept.iter().enumerate() {
            checkpoint().await;
            for (&col, &value) in matrix.rows[row].iter() {
                reduced.add_solver(i, inverse[col], value)?;
            }
        }
        // Eliminating many singleton equations increases the mean row length even
        // when both the factor dimension and its stored coefficients shrink sharply.
        let much_smaller = kept.len() <= n / 2 && reduced.entries <= original.entries / 2;
        if changing.is_some() && !much_smaller
            && reduced.entries.saturating_mul(n) > original.entries.saturating_mul(kept.len()) {
            return Ok(None);
        }
        let blocks = symbolic.blocks.iter().filter_map(|block| {
            let indices: Vec<_> = block.iter().map(|&i| inverse[symbolic.order[i]])
                .filter(|&i| i != usize::MAX).collect();
            (!indices.is_empty()).then_some(indices)
        }).collect();
        Ok(Some(Self { matrix: reduced, kept, inverse, full_solve_countdown: Default::default(), boundary_factors:Default::default(), blocks, work, pivots }))
    }

    pub(super) async fn solve(&self, original: &Matrix, rhs: &[f64], cache: Option<&FactorCache>)
        -> Result<Option<Vec<f64>>, SolveError>
    {
        self.solve_with(&self.matrix, original, rhs, cache, false).await
    }

    // Unstable recovery often persists across adjacent solves at the same
    // step size. Probe the full system first for the next few right-hand sides.
    pub(crate) fn prefer_full_solve(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let remaining = self.full_solve_countdown.load(Relaxed);
        remaining > 0 && self.full_solve_countdown
            .compare_exchange(remaining, remaining - 1, Relaxed, Relaxed).is_ok()
    }

    pub(crate) async fn solve_stage(
        &self,
        fixed: &Matrix,
        jacobian: &Matrix,
        changing: &[usize],
        rhs: &[f64],
    ) -> Result<Option<Vec<f64>>, SolveError> {
        crate::solver::progress::matrix_size(fixed.rows.len(), jacobian.entries);
        let mut boundary = self.matrix.clone();
        for &row in changing {
            // Only entries with both indices on the boundary can depend on the iterate.
            for (&col, &v) in jacobian.rows[row].iter() {
                let delta = v - fixed.rows[row].get(&col).copied().unwrap_or(0.0);
                if delta != 0.0 {
                    boundary.add_solver(self.inverse[row], self.inverse[col], delta)?;
                }
            }
            for (&col, &v) in fixed.rows[row].iter() {
                if jacobian.rows[row].get(&col).is_none() {
                    boundary.add_solver(self.inverse[row], self.inverse[col], -v)?;
                }
            }
        }
        // On larger interfaces, the previous Newton factors can sometimes
        // resolve the new Jacobian by defect correction. The original rows
        // certify the result before we skip the new factorization.
        if boundary.rows.len() > 64 {
            let previous = self.boundary_factors.lock().unwrap().last()
                .filter(|(matrix, _)| matrix.as_ref() != &boundary).cloned();
            if let Some((matrix, factors)) = previous && let Some(lu) = factors.get() {
                if lu.contracts_update(&matrix, &boundary).await {
                    if let Some(x) = self.solve_with(&matrix, jacobian, rhs, Some(&factors), true).await? {
                        return Ok(Some(x));
                    }
                } else {
                    crate::solver::progress::factor_update(FactorUpdate::RejectedContraction);
                }
            }
        }
        let (boundary, factors) = {
            let mut cached = self.boundary_factors.lock().unwrap();
            // Different nonlinear states can revisit the same complete left matrix.
            // Bound retention on larger player networks to one factorization.
            let capacity = if boundary.rows.len() <= 64 { 4 } else { 1 };
            let entry = if let Some(pos) = cached.iter().rposition(|(m, _)| m.as_ref() == &boundary) {
                cached.remove(pos)
            } else {
                if cached.len() >= capacity { cached.remove(0); }
                (std::sync::Arc::new(boundary), std::sync::Arc::default())
            };
            cached.push(entry.clone());
            entry
        };
        let recovered = self.solve_with(&boundary, jacobian, rhs, Some(&factors), false).await?;
        if recovered.is_none() {
            self.full_solve_countdown.store(4, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(recovered)
    }

    async fn solve_with(&self, matrix: &Matrix, original: &Matrix, rhs: &[f64], cache: Option<&FactorCache>, preconditioned: bool)
        -> Result<Option<Vec<f64>>, SolveError> {
        if rhs.len() != original.rows.len() { return Err(crate::solver::permanent("Invalid series system dimension")); }
        let _timer = crate::solver::replay_profile::Timer::start(crate::solver::replay_profile::Section::ReducedRecovery);
        let record = |outcome| {
            if preconditioned { crate::solver::progress::factor_update(outcome); }
        };
        let Some(mut x) = self.substitute(matrix, rhs, cache).await? else {
            record(FactorUpdate::RejectedSubstitution);
            return Ok(None);
        };
        // Cancellation in the recovered branch currents can give a small KCL
        // equation a large componentwise relative error. Refine against the full
        // Jacobian using the existing factors, checking every original row again.
        for attempt in 0..=2 {
            let Some((row, error)) = Self::first_backward_error(original, rhs, &x).await else {
                record(FactorUpdate::Accepted);
                return Ok(Some(x));
            };
            if attempt == 2 || !error.is_finite() || !cache.is_some_and(|factors| factors.get().is_some()) {
                record(if error.is_finite() && attempt == 2 { FactorUpdate::RejectedLimit } else { FactorUpdate::RejectedResidual });
                if !preconditioned { crate::solver::replay_profile::failed_recovery_row(row, original, rhs); }
                break;
            }
            let mut defect = Vec::with_capacity(rhs.len());
            for (row, &value) in rhs.iter().enumerate() {
                if row % 64 == 0 { checkpoint().await; }
                // The small defect drives iterative refinement. Retain the
                // rounding error of each product and sum on this recovery path.
                defect.push(compensated_residual(value, &original.rows[row], &x));
            }
            if defect.iter().all(|r| r.is_finite())
                && let Some(correction) = self.substitute(matrix, &defect, cache).await?
            {
                for (value, change) in x.iter_mut().zip(correction) { *value += change; }
            } else {
                record(if defect.iter().all(|r| r.is_finite()) { FactorUpdate::RejectedSubstitution } else { FactorUpdate::RejectedResidual });
                if !preconditioned { crate::solver::replay_profile::failed_recovery_row(row, original, rhs); }
                break;
            }
        }
        if !preconditioned { crate::solver::progress::recovery_failed(); }
        Ok(None)
    }

    async fn substitute(&self, matrix: &Matrix, rhs: &[f64], cache: Option<&FactorCache>)
        -> Result<Option<Vec<f64>>, SolveError> {
        let mut b = rhs.to_vec();
        for pivot in &self.pivots {
            checkpoint().await;
            let source = b[pivot.row];
            for &(row, factor) in &pivot.updates { b[row] -= factor * source; }
        }
        crate::solver::progress::reduced_dimension(self.kept.len());
        let condensed_rhs: Vec<_> = self.kept.iter().map(|&i| b[i]).collect();
        crate::solver::progress::linear_solve();
        let solved = match matrix.solve_blocks(&condensed_rhs, MAX_ENTRIES, self.work, &self.blocks, cache, true).await {
            Ok(values) => values,
            Err(_) => return Ok(None),
        };
        let mut x = vec![0.0; b.len()];
        for (&i, value) in self.kept.iter().zip(solved) { x[i] = value; }
        for pivot in self.pivots.iter().rev() {
            checkpoint().await;
            // Tiny recovered currents can be the difference of large terms.
            // A one-entry tail needs only one rounded operation. For longer
            // tails, revisit the dot product when the subtraction cancels.
            let rhs = b[pivot.row];
            let numerator = match pivot.tail.0.as_slice() {
                [] => rhs,
                &[(column, value)] => (-value).mul_add(x[column], rhs),
                _ => {
                    let tail: f64 = pivot.tail.iter().map(|(&j, &v)| v * x[j]).sum();
                    let difference = rhs - tail;
                    if difference.abs() < 0.5 * rhs.abs() {
                        compensated_residual(rhs, &pivot.tail, &x)
                    } else {
                        difference
                    }
                }
            };
            x[pivot.column] = numerator / pivot.diagonal;
        }
        Ok(Some(x))
    }

    async fn first_backward_error(original: &Matrix, rhs: &[f64], x: &[f64]) -> Option<(usize, f64)> {
        let _timer = crate::solver::replay_profile::Timer::start(crate::solver::replay_profile::Section::BackwardError);
        for (row, &value) in rhs.iter().enumerate() {
            checkpoint().await;
            let (product, magnitude) = original.product_and_magnitude(row, x);
            let residual = (product - value).abs();
            let scale = (value.abs() + magnitude).max(f64::MIN_POSITIVE);
            if !scale.is_finite() || !residual.is_finite() { return Some((row, f64::INFINITY)); }
            if residual > 1e-10 * scale { return Some((row, residual / scale)); }
        }
        None
    }
}

fn compensated_residual(rhs: f64, row: &Row, x: &[f64]) -> f64 {
    let mut sum = rhs;
    let mut correction = 0.0;
    for (&column, &coefficient) in row.iter() {
        let value = x[column];
        let product = coefficient * value;
        let next = sum - product;
        let sum_error = if sum.abs() >= product.abs() {
            (sum - next) - product
        } else {
            (-product - next) + sum
        };
        correction += sum_error - coefficient.mul_add(value, -product);
        sum = next;
    }
    sum + correction
}
