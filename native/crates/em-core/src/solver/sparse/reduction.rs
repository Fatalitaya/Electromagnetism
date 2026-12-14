//! Statically condense series nodes while keeping observations, probes and checkpoints in full MNA
//! coordinates.
use super::{ColumnRows, FactorCache, MAX_ENTRIES, Matrix, Symbolic, spend};
use crate::solver::{SolveError, cooperative::checkpoint, progress::FactorUpdate};

// Keep the scratch matrix outside the factor cache. Taking ownership allows
// a nested solve on the same worker to assemble a different interface.
thread_local! {
    static BOUNDARY: std::cell::Cell<Matrix> = std::cell::Cell::default();
}

#[derive(Clone, Copy, PartialEq)]
enum FactorUse {
    Current,
    Previous,
    Predictor,
}

struct Pivot {
    column: usize,
    diagonal: f64,
    tail_start: usize,
    tail_end: usize,
}

/// Owned by the suspended stage future, never by shared factors.
#[derive(Default)]
pub(crate) struct RecoveryWorkspace {
    pub(crate) solution: Vec<f64>,
    defect: Vec<f64>,
    condensed: Vec<f64>,
}

pub(crate) struct Reduced {
    matrix: Matrix,
    kept: Vec<usize>,
    full_solve_countdown: std::sync::atomic::AtomicU8,
    boundary_factors: std::sync::Mutex<Vec<(std::sync::Arc<Matrix>, std::sync::Arc<FactorCache>)>>,
    inverse: Vec<usize>,
    blocks: Vec<Vec<usize>>,
    work: usize,
    pivots: Vec<Pivot>,
    rhs_rows: Vec<usize>,
    // Forward substitution streams the updates in elimination order.
    // Back substitution visits only the contiguous upper tails.
    updates: Vec<(usize, usize, f64)>,
    coefficients: Vec<(usize, f64)>,
}

impl Reduced {
    pub(super) async fn compile(
        original: &Matrix,
        symbolic: &Symbolic,
    ) -> Result<Option<Self>, SolveError> {
        Self::compile_inner(original, symbolic, None, &[]).await
    }

    pub(super) async fn compile_stage(
        original: &Matrix,
        symbolic: &Symbolic,
        changing: &[usize],
    ) -> Result<Option<Self>, SolveError> {
        if !symbolic.dynamic_cut.is_empty() {
            if let Some(plan) =
                Self::compile_inner(original, symbolic, Some(changing), &symbolic.dynamic_cut)
                    .await?
            {
                return Ok(Some(plan));
            }
        }
        Self::compile_inner(original, symbolic, Some(changing), &[]).await
    }

    async fn compile_inner(
        original: &Matrix,
        symbolic: &Symbolic,
        changing: Option<&[usize]>,
        dynamic_cut: &[usize],
    ) -> Result<Option<Self>, SolveError> {
        if changing.is_none() && symbolic.pivots.is_empty() && symbolic.contacts.is_empty() {
            return Ok(None);
        }
        let n = original.rows.len();
        let mut matrix = original.clone();
        let mut columns = ColumnRows::new(n);
        let mut affected = Vec::new();
        for (row, entries) in matrix.rows.iter().enumerate() {
            for &col in entries.keys() {
                columns.insert(col, row);
            }
        }
        let mut removed = vec![false; n];
        let mut pivots = Vec::new();
        let mut rhs_rows: Vec<_> = (0..n).collect();
        let mut work = symbolic.work;
        let mut coefficients = Vec::new();
        let mut updates = Vec::new();
        let pairs = symbolic
            .pivots
            .iter()
            .copied()
            .chain(symbolic.contacts.iter().map(|&current| (current, current)));
        let diagonals = symbolic.order.iter().copied().map(|i| (i, i));
        // Eliminate both stages' current equations before the interior KCL
        // rows. Retained port equations then include cross-stage derivatives.
        let dynamic = dynamic_cut.iter().map(|&row| (row, row));
        for (index, (node, current)) in dynamic
            .chain(pairs)
            .chain(diagonals.filter(|_| changing.is_some()))
            .enumerate()
        {
            let dynamic_pivot = index < dynamic_cut.len();
            if removed[node]
                || removed[current]
                || changing.is_some_and(|rows| {
                    rows.binary_search(&node).is_ok() || rows.binary_search(&current).is_ok()
                })
            {
                if dynamic_pivot {
                    return Ok(None);
                }
                continue;
            }
            checkpoint().await;
            // Verify that KCL determines current and the constitutive row determines voltage.
            // Storage initialization may change these constraints.
            let kcl = &matrix.rows[node];
            let diagonal_pivot = node == current;
            if diagonal_pivot {
                if kcl.get(&current).is_none() {
                    if dynamic_pivot {
                        return Ok(None);
                    }
                    continue;
                }
            } else if kcl.get(&current).is_none_or(|v| v.abs() != 1.0)
                || kcl.get(&node).is_some()
                || matrix.rows[current]
                    .get(&node)
                    .is_none_or(|v| v.abs() != 1.0)
            {
                continue;
            }
            let count = if diagonal_pivot { 1 } else { 2 };
            for (row, column) in [(node, current), (current, node)].into_iter().take(count) {
                let mut tail = std::mem::take(&mut matrix.rows[row]);
                matrix.entries -= tail.0.len();
                for &col in tail.keys() {
                    columns.remove(col, row);
                }
                let diagonal = tail.remove(&column).expect("series pivot checked");
                let tail_start = coefficients.len();
                coefficients.extend_from_slice(&tail.0);
                let tail_end = coefficients.len();
                columns.rows_from(column, 0, &mut affected);
                columns.clear(column);
                for &target in &affected {
                    checkpoint().await;
                    let factor = matrix.rows[target]
                        .remove(&column)
                        .expect("indexed coefficient")
                        / diagonal;
                    matrix.entries -= 1;
                    if spend(&mut work, tail.0.len() + 1).is_err() {
                        return Ok(None);
                    }
                    for (&col, &value) in tail.iter() {
                        let previous = matrix.entries;
                        if matrix.add_solver(target, col, -factor * value).is_err() {
                            return Ok(None);
                        }
                        if matrix.entries > previous {
                            columns.insert(col, target);
                        }
                        if matrix.entries < previous {
                            columns.remove(col, target);
                        }
                    }
                    if changing.is_some() && matrix.entries > original.entries {
                        return Ok(None);
                    }
                    updates.push((target, row, factor));
                }
                if coefficients.len() + updates.len() > MAX_ENTRIES {
                    return Ok(None);
                }
                rhs_rows[column] = row;
                pivots.push(Pivot {
                    column,
                    diagonal,
                    tail_start,
                    tail_end,
                });
            }
            removed[node] = true;
            removed[current] = true;
        }
        if pivots.is_empty() {
            return Ok(None);
        }
        let kept: Vec<_> = symbolic
            .order
            .iter()
            .copied()
            .filter(|&i| !removed[i])
            .collect();
        let mut inverse = vec![usize::MAX; n];
        let mut reduced = Matrix::new(kept.len())?;
        for (i, &row) in kept.iter().enumerate() {
            inverse[row] = i;
        }
        for (i, &row) in kept.iter().enumerate() {
            checkpoint().await;
            for (&col, &value) in matrix.rows[row].iter() {
                reduced.add_solver(i, inverse[col], value)?;
            }
        }
        // Eliminating many singleton equations increases the mean row length even
        // when both the factor dimension and its stored coefficients shrink sharply.
        // Repeated stage solves amortize condensation. A port system with
        // at most one third of the unknowns can be denser while still
        // requiring fewer entries than the original equations.
        let much_smaller = (kept.len() <= n / 2 && reduced.entries <= original.entries / 2)
            || (kept.len() <= n / 3 && reduced.entries <= original.entries);
        if changing.is_some()
            && !much_smaller
            && reduced.entries.saturating_mul(n) > original.entries.saturating_mul(kept.len())
        {
            return Ok(None);
        }
        let blocks = symbolic
            .blocks
            .iter()
            .filter_map(|block| {
                let indices: Vec<_> = block
                    .iter()
                    .map(|&i| inverse[symbolic.order[i]])
                    .filter(|&i| i != usize::MAX)
                    .collect();
                (!indices.is_empty()).then_some(indices)
            })
            .collect();
        // Each pivot is diagonal or one of a disjoint pair (i,j), (j,i).
        // The row-to-column permutation is therefore its own inverse. Align
        // forward elimination with solution slots so back substitution can
        // overwrite each eliminated RHS after its last use.
        for (row, pivot, _) in &mut updates {
            *row = rhs_rows[*row];
            *pivot = rhs_rows[*pivot];
        }
        Ok(Some(Self {
            rhs_rows,
            matrix: reduced,
            kept,
            inverse,
            full_solve_countdown: Default::default(),
            boundary_factors: Default::default(),
            blocks,
            work,
            pivots,
            coefficients,
            updates,
        }))
    }

    pub(super) async fn solve(
        &self,
        original: &Matrix,
        rhs: &[f64],
        cache: Option<&FactorCache>,
    ) -> Result<Option<Vec<f64>>, SolveError> {
        self.solve_with(
            &self.matrix,
            original,
            rhs,
            cache,
            FactorUse::Current,
            &mut RecoveryWorkspace::default(),
            None,
        )
        .await
    }

    // Unstable recovery often persists across adjacent solves at the same
    // step size. Probe the full system first for the next few right-hand sides.
    pub(crate) fn prefer_full_solve(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let remaining = self.full_solve_countdown.load(Relaxed);
        remaining > 0
            && self
                .full_solve_countdown
                .compare_exchange(remaining, remaining - 1, Relaxed, Relaxed)
                .is_ok()
    }

    pub(crate) async fn solve_stage(
        &self,
        fixed: &Matrix,
        jacobian: &Matrix,
        changing: &[usize],
        rhs: &[f64],
        floors: Option<&[f64]>,
        predicting: bool,
        buffers: &mut RecoveryWorkspace,
    ) -> Result<Option<Vec<f64>>, SolveError> {
        crate::solver::progress::matrix_size(fixed.rows.len(), jacobian.entries);
        let mut boundary = BOUNDARY.take();
        boundary.clone_from(&self.matrix);
        for &row in changing {
            // Only entries with both indices on the boundary can depend on the iterate.
            for (col, delta) in jacobian.rows[row].differences(&fixed.rows[row]) {
                boundary.add_solver(self.inverse[row], self.inverse[col], delta)?;
            }
        }
        // On larger interfaces, the previous Newton factors can sometimes
        // resolve the new Jacobian by defect correction. The original rows
        // certify the result before we skip the new factorization.
        if boundary.rows.len() > 64 {
            let previous = self
                .boundary_factors
                .lock()
                .unwrap()
                .last()
                .filter(|(matrix, _)| matrix.as_ref() != &boundary)
                .cloned();
            if let Some((matrix, factors)) = previous
                && let Some(lu) = factors.get()
            {
                if lu.contracts_update(&matrix, &boundary).await {
                    let mode = if predicting && floors.is_some() {
                        FactorUse::Predictor
                    } else {
                        FactorUse::Previous
                    };
                    if let Some(x) = self
                        .solve_with(
                            &matrix,
                            jacobian,
                            rhs,
                            Some(&factors),
                            mode,
                            buffers,
                            floors,
                        )
                        .await?
                    {
                        BOUNDARY.set(boundary);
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
            let entry = if let Some(pos) = cached.iter().rposition(|(m, _)| m.as_ref() == &boundary)
            {
                BOUNDARY.set(boundary);
                cached.remove(pos)
            } else {
                if cached.len() >= capacity {
                    let (old, factors) = cached.remove(0);
                    // Only recycle storage when no concurrent solve owns these factors.
                    if super::indexed::supported(boundary.rows.len(), MAX_ENTRIES)
                        && let Ok(cache) = std::sync::Arc::try_unwrap(factors)
                        && let Some(expired) = cache.into_inner()
                    {
                        super::UPPER_ROWS.set(expired.upper);
                    }
                    if let Ok(reusable) = std::sync::Arc::try_unwrap(old) {
                        BOUNDARY.set(reusable);
                    }
                }
                (std::sync::Arc::new(boundary), std::sync::Arc::default())
            };
            cached.push(entry.clone());
            entry
        };
        let recovered = self
            .solve_with(
                &boundary,
                jacobian,
                rhs,
                Some(&factors),
                FactorUse::Current,
                buffers,
                floors,
            )
            .await?;
        if recovered.is_none() {
            self.full_solve_countdown
                .store(4, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(recovered)
    }

    async fn solve_with(
        &self,
        matrix: &Matrix,
        original: &Matrix,
        rhs: &[f64],
        cache: Option<&FactorCache>,
        mode: FactorUse,
        buffers: &mut RecoveryWorkspace,
        floors: Option<&[f64]>,
    ) -> Result<Option<Vec<f64>>, SolveError> {
        if rhs.len() != original.rows.len() {
            return Err(crate::solver::permanent("Invalid series system dimension"));
        }
        let _timer = crate::solver::replay_profile::Timer::start(
            crate::solver::replay_profile::Section::ReducedRecovery,
        );
        let preconditioned = mode != FactorUse::Current;
        let record = |outcome| {
            if preconditioned {
                crate::solver::progress::factor_update(outcome);
            }
        };
        let RecoveryWorkspace {
            solution: x,
            condensed,
            defect,
        } = buffers;
        x.clear();
        x.extend(self.rhs_rows.iter().map(|&row| rhs[row]));
        if !self.substitute(matrix, x, condensed, cache, false).await? {
            record(FactorUpdate::RejectedSubstitution);
            return Ok(None);
        };
        // Cancellation in the recovered branch currents can give a small KCL
        // equation a large componentwise relative error. Refine against the full
        // Jacobian using the existing factors, checking every original row again.
        for attempt in 0..=2 {
            let Some((row, error)) =
                Self::first_backward_error(original, rhs, x, floors, mode == FactorUse::Predictor)
                    .await
            else {
                record(FactorUpdate::Accepted);
                return Ok(Some(std::mem::take(x)));
            };
            if attempt == 2
                || !error.is_finite()
                || !cache.is_some_and(|factors| factors.get().is_some())
            {
                record(if error.is_finite() && attempt == 2 {
                    FactorUpdate::RejectedLimit
                } else {
                    FactorUpdate::RejectedResidual
                });
                if !preconditioned {
                    crate::solver::replay_profile::failed_recovery_row(row, original, rhs);
                }
                break;
            }
            // Changed coefficients are confined to retained rows. First
            // correct their defect through the cached boundary factors. A
            // failed interior check or a second refinement uses all rows.
            let boundary_only = preconditioned && attempt == 0 && self.inverse[row] != usize::MAX;
            defect.resize(rhs.len(), 0.0);
            if boundary_only {
                defect.fill(0.0);
            }
            let count = if boundary_only {
                self.kept.len()
            } else {
                rhs.len()
            };
            for index in 0..count {
                if index % 64 == 0 {
                    checkpoint().await;
                }
                let row = if boundary_only {
                    self.kept[index]
                } else {
                    index
                };
                defect[self.rhs_rows[row]] =
                    compensated_residual(rhs[row], &original.rows[row].0, x);
            }
            let finite = defect.iter().all(|r| r.is_finite());
            if finite
                && self
                    .substitute(matrix, defect, condensed, cache, boundary_only)
                    .await?
            {
                for (value, change) in x.iter_mut().zip(defect.iter()) {
                    *value += change;
                }
            } else {
                record(if finite {
                    FactorUpdate::RejectedSubstitution
                } else {
                    FactorUpdate::RejectedResidual
                });
                if !preconditioned {
                    crate::solver::replay_profile::failed_recovery_row(row, original, rhs);
                }
                break;
            }
        }
        if !preconditioned {
            crate::solver::progress::recovery_failed();
        }
        Ok(None)
    }

    async fn substitute(
        &self,
        matrix: &Matrix,
        b: &mut [f64],
        condensed_rhs: &mut Vec<f64>,
        cache: Option<&FactorCache>,
        boundary_only: bool,
    ) -> Result<bool, SolveError> {
        // Eliminated rows have a zero RHS for a boundary correction.
        if !boundary_only {
            for chunk in self.updates.chunks(128) {
                checkpoint().await;
                for &(row, pivot, factor) in chunk {
                    b[row] -= factor * b[pivot];
                }
            }
        }
        crate::solver::progress::reduced_dimension(self.kept.len());
        condensed_rhs.clear();
        condensed_rhs.extend(self.kept.iter().map(|&i| b[i]));
        crate::solver::progress::linear_solve();
        let solved = match matrix
            .solve_blocks(
                condensed_rhs,
                MAX_ENTRIES,
                self.work,
                &self.blocks,
                cache,
                true,
            )
            .await
        {
            Ok(values) => values,
            Err(_) => return Ok(false),
        };
        let x = b;
        for (&i, value) in self.kept.iter().zip(solved) {
            x[i] = value;
        }
        for (index, pivot) in self.pivots.iter().rev().enumerate() {
            let tail = &self.coefficients[pivot.tail_start..pivot.tail_end];
            if index % 32 == 0 || tail.len() > 128 {
                checkpoint().await;
            }
            // Tiny recovered currents can be the difference of large terms.
            // A one-entry tail needs only one rounded operation. For longer
            // tails, revisit the dot product when the subtraction cancels.
            let rhs = x[pivot.column];
            let numerator = match tail {
                [] => rhs,
                &[(column, value)] if value.abs() == 1.0 => rhs - value * x[column],
                &[(column, value)] => (-value).mul_add(x[column], rhs),
                _ => {
                    let product: f64 = tail.iter().map(|&(j, v)| v * x[j]).sum();
                    let difference = rhs - product;
                    if difference.abs() < 0.5 * rhs.abs() {
                        compensated_residual(rhs, tail, x)
                    } else {
                        difference
                    }
                }
            };
            x[pivot.column] = numerator / pivot.diagonal;
        }
        Ok(true)
    }

    async fn first_backward_error(
        original: &Matrix,
        rhs: &[f64],
        x: &[f64],
        floors: Option<&[f64]>,
        predicting: bool,
    ) -> Option<(usize, f64)> {
        let _timer = crate::solver::replay_profile::Timer::start(
            crate::solver::replay_profile::Section::BackwardError,
        );
        for (row, (&value, equation)) in rhs.iter().zip(&original.rows).enumerate() {
            if row % 32 == 0 || equation.0.len() > 128 {
                checkpoint().await;
            }
            let mut product = 0.;
            let mut magnitude = 0.;
            for &(column, coefficient) in &equation.0 {
                let term = coefficient * x[column];
                product += term;
                magnitude += term.abs();
            }
            let residual = (product - value).abs();
            let scale = (value.abs() + magnitude).max(f64::MIN_POSITIVE);
            if !scale.is_finite() || !residual.is_finite() {
                return Some((row, f64::INFINITY));
            }
            if residual > 1e-10 * scale {
                // Until Newton balances, allow a reused factor to leave at
                // most 1% of this equation's absolute residual tolerance.
                // The next iterate recomputes the residual. The correction
                // that certifies convergence always uses the strict bound.
                if predicting
                    && let Some(floors) = floors
                    && floors[row].is_finite()
                    && residual <= 0.01 * floors[row]
                {
                    continue;
                }
                // A homogeneous equation can have unit relative error for
                // an arbitrarily small correction. Bound its absolute defect
                // in that equation's units, only for approximate stages.
                // Full and reference solves retain the relative check.
                if let Some(floors) = floors
                    && floors[row].is_finite()
                    && scale <= floors[row]
                    && residual <= f64::EPSILON.sqrt() * floors[row]
                {
                    continue;
                }
                return Some((row, residual / scale));
            }
        }
        None
    }
}

fn compensated_residual(rhs: f64, row: &[(usize, f64)], x: &[f64]) -> f64 {
    let mut sum = rhs;
    let mut correction = 0.0;
    for &(column, coefficient) in row {
        let value = x[column];
        let product = coefficient * value;
        let next = sum - product;
        let sum_error = if sum.abs() >= product.abs() {
            (sum - next) - product
        } else {
            (-product - next) + sum
        };
        correction += if coefficient.abs() == 1.0 {
            sum_error
        } else {
            sum_error - coefficient.mul_add(value, -product)
        };
        sum = next;
    }
    sum + correction
}
