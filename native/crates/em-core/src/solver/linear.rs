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

/// Window-local cache for fixed conduction segments. Exact coefficient
/// equality covers step size, topology, active rows and thermal feedback.
/// RHS and solution are always reconstructed from the current trial.
#[derive(Default)]
pub(super) struct SegmentFactors {
    coupled: SegmentCache,
    blocks: Vec<SegmentBlock>,
    pub(super) hits: usize,
    pub(super) split_solves: usize,
    dependencies: Vec<u64>,
    block: Vec<f64>,
}

impl SegmentFactors {
    pub(super) fn correct<const N: usize>(
        &mut self,
        matrix: &mut [f64],
        rhs: &mut [f64],
        balanced: bool,
        support: &[u64],
    ) -> Result<(), Diagnostic> {
        let n = rhs.len();
        if balanced || n < 3 || n > 63 {
            return carrier_step::<N>(matrix, rhs, balanced);
        }
        if n >= 8 {
            self.partition(support);
            if self.blocks.len() > 1 {
                // Keep the original RHS until every block has succeeded.
                // A poorly conditioned block can still use the coupled solve.
                let mut result = [0.; N];
                if self.forward::<N>(matrix, rhs, &mut result).is_ok() {
                    rhs.copy_from_slice(&result[..n]);
                    self.split_solves += 1;
                    return Ok(());
                }
                return carrier_step::<N>(matrix, rhs, true);
            }
        }
        self.coupled.segment::<N>(matrix, rhs, &mut self.hits)
    }

    // Row i consumes the port corrections in its nonzero columns. Include
    // every coupling, even a weak one. Retaining old edges can merge extra
    // groups but cannot drop new feedback when a diode switches.
    fn partition(&mut self, support: &[u64]) {
        let n = support.len();
        let mut changed = self.dependencies.len() != n;
        if changed {
            self.dependencies = (0..n).map(|i| 1u64 << i).collect();
        } else if self.blocks.len() == 1 {
            return;
        }
        for (&row, mask) in support.iter().zip(&mut self.dependencies) {
            changed |= row & !*mask != 0;
            *mask |= row;
        }
        if !changed {
            return;
        }
        let reach = &mut self.dependencies;
        for k in 0..n {
            let through = reach[k];
            for row in reach.iter_mut() {
                if *row & (1u64 << k) != 0 {
                    *row |= through;
                }
            }
        }
        self.blocks.clear();
        let mut pending = (1u64 << n) - 1;
        while pending != 0 {
            // A minimal reachable set is a sink SCC in the dependency graph.
            let group = reach
                .iter()
                .map(|row| *row & pending)
                .filter(|&mask| mask != 0)
                .min_by_key(|mask| mask.count_ones())
                .unwrap();
            self.blocks.push(SegmentBlock {
                mask: group,
                rows: (0..n).filter(|i| group & (1u64 << i) != 0).collect(),
                cache: SegmentCache::default(),
            });
            pending &= !group;
        }
    }

    fn forward<const N: usize>(
        &mut self,
        matrix: &[f64],
        rhs: &[f64],
        result: &mut [f64; N],
    ) -> Result<(), Diagnostic> {
        let n = rhs.len();
        let mut values = [0.; N];
        let mut done = 0u64;
        for group in &mut self.blocks {
            let rows = &group.rows;
            let size = rows.len();
            if size == 1 {
                let r = rows[0];
                let row = &matrix[r * n..(r + 1) * n];
                let mut value = rhs[r];
                let mut prior = done & self.dependencies[r];
                while prior != 0 {
                    let j = prior.trailing_zeros() as usize;
                    value -= row[j] * result[j];
                    prior &= prior - 1;
                }
                if row[r] == 0. || !row[r].is_finite() {
                    return Err(rejected("Invalid scalar port equation"));
                }
                result[r] = value / row[r];
                if !result[r].is_finite() {
                    return Err(rejected("Non-finite scalar port correction"));
                }
                done |= group.mask;
                continue;
            }
            let block = &mut self.block;
            block.resize(size * size, 0.);
            for (i, &r) in rows[..size].iter().enumerate() {
                let row = &matrix[r * n..(r + 1) * n];
                values[i] = rhs[r];
                let mut prior = done & self.dependencies[r];
                while prior != 0 {
                    let j = prior.trailing_zeros() as usize;
                    values[i] -= row[j] * result[j];
                    prior &= prior - 1;
                }
                let destination = &mut block[i * size..(i + 1) * size];
                if rows[size - 1] - rows[0] + 1 == size {
                    destination.copy_from_slice(&row[rows[0]..=rows[size - 1]]);
                } else {
                    for (v, &col) in destination.iter_mut().zip(&rows[..size]) {
                        *v = row[col];
                    }
                }
            }
            group
                .cache
                .segment::<N>(block, &mut values[..size], &mut self.hits)?;
            for (i, &r) in rows[..size].iter().enumerate() {
                result[r] = values[i];
            }
            done |= group.mask;
        }
        Ok(())
    }
}

struct SegmentBlock {
    mask: u64,
    rows: Box<[usize]>,
    cache: SegmentCache,
}

#[derive(Default)]
struct SegmentCache {
    entries: Vec<std::sync::Arc<PortSystem>>,
    replace: usize,
    misses: usize,
    hits: usize,
}

impl SegmentCache {
    fn segment<const N: usize>(
        &mut self,
        matrix: &mut [f64],
        rhs: &mut [f64],
        total_hits: &mut usize,
    ) -> Result<(), Diagnostic> {
        let n = rhs.len();
        if n >= 24 && self.misses > 16 && self.hits == 0 {
            super::progress::linear_solve();
            super::progress::reduced_dimension(n);
            transient_eliminate(matrix, rhs)?;
            back_substitute(matrix, rhs, true);
            if rhs.iter().any(|v| !v.is_finite()) {
                return Err(rejected("Non-finite block correction"));
            }
            return Ok(());
        }
        if n < 3 || self.misses > 16 && self.hits == 0 {
            return carrier_step::<N>(matrix, rhs, false);
        }
        use super::coefficients::{Cache, Key};
        static SHARED: Cache<PortSystem> = Cache::new();
        let index = self
            .entries
            .iter()
            .position(|e| e.matrix.as_slice() == &*matrix);
        let mut factored = false;
        let index = if let Some(index) = index {
            index
        } else {
            // Thermal or nonlinear Jacobians that change at every iteration
            // must not evict reusable switching combinations from the pool.
            self.misses += 1;
            if self.misses > 16 + 2 * self.hits {
                return carrier_step::<N>(matrix, rhs, false);
            }
            let key = Key::dense(matrix);
            let entry = if let Some(entry) = SHARED.get(&key) {
                entry
            } else {
                let mut entry = PortSystem::new(n);
                entry.matrix.copy_from_slice(matrix);
                entry.lu.copy_from_slice(matrix);
                factor(&mut entry.lu, &mut entry.rows, rhs, true)?;
                factored = true;
                SHARED.publish_sized(key, entry, 16 * n * (n + 1))
            };
            if self.entries.len() < 8 {
                self.entries.push(entry);
                self.entries.len() - 1
            } else {
                let slot = self.replace;
                self.replace = (slot + 1) % 8;
                self.entries[slot] = entry;
                slot
            }
        };
        let entry = &self.entries[index];
        if !factored {
            let mut b = [0.; N];
            for (i, &(row, scale)) in entry.rows.iter().enumerate() {
                let mut v = rhs[row] / scale;
                for (j, &prior) in b[..i].iter().enumerate() {
                    v -= entry.lu[i * n + j] * prior;
                }
                b[i] = v;
            }
            rhs.copy_from_slice(&b[..n]);
            self.hits += 1;
            *total_hits += 1;
        }
        back_substitute(&entry.lu, rhs, true);
        super::progress::linear_solve();
        super::progress::reduced_dimension(n);
        if rhs.iter().any(|x| !x.is_finite()) {
            return Err(rejected("Non-finite segment correction"));
        }
        Ok(())
    }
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

pub(super) type PortValues = smallvec::SmallVec<[f64; 64]>;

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

    // Retiming factors a storage block of at most 64 rows. Its first
    // right-hand sides are already batched so no zero solve is needed.
    pub(super) fn factor_projection(
        &mut self,
        assemble: impl FnOnce(&mut [f64]),
    ) -> Result<(), Diagnostic> {
        assemble(&mut self.matrix);
        self.lu.copy_from_slice(&self.matrix);
        let n = self.rows.len();
        factor(&mut self.lu, &mut self.rows, &mut [0.; 64][..n], true)
    }

    /// Apply one factorization to eight independent port loads. Keep
    /// each lane's scalar summation order and check its backward residual.
    pub(super) fn solve_panel(
        &self,
        rhs: &[[f64; 8]],
        output: &mut [[f64; 8]],
    ) -> Result<(), Diagnostic> {
        #[multiversion::multiversion(targets("x86_64+avx2"))]
        fn solve(
            system: &PortSystem,
            rhs: &[[f64; 8]],
            output: &mut [[f64; 8]],
        ) -> Result<(), Diagnostic> {
            system.solve_panel_inner(rhs, output)
        }
        solve(self, rhs, output)
    }

    #[inline(always)]
    fn solve_panel_inner(
        &self,
        rhs: &[[f64; 8]],
        output: &mut [[f64; 8]],
    ) -> Result<(), Diagnostic> {
        let n = self.rows.len();
        let solve = |rhs: &[[f64; 8]], output: &mut [[f64; 8]]| {
            for (i, &(row, scale)) in self.rows.iter().enumerate() {
                let mut value = rhs[row].map(|v| v / scale);
                for (&a, previous) in self.lu[i * n..i * n + i].iter().zip(output.iter()) {
                    if a == 0. {
                        continue;
                    }
                    for lane in 0..8 {
                        value[lane] -= a * previous[lane];
                    }
                }
                output[i] = value;
            }
            for i in (0..n).rev() {
                let mut tail = [0.; 8];
                for (&a, x) in self.lu[i * n + i + 1..(i + 1) * n]
                    .iter()
                    .zip(&output[i + 1..])
                {
                    if a == 0. {
                        continue;
                    }
                    for lane in 0..8 {
                        tail[lane] += a * x[lane];
                    }
                }
                for lane in 0..8 {
                    output[i][lane] = (output[i][lane] - tail[lane]) / self.lu[i * n + i];
                }
            }
        };
        solve(rhs, output);
        let mut retry = [false; 8];
        let mut defect = [[0.; 8]; 64];
        let mut correction = [[0.; 8]; 64];
        for attempt in 0..=1 {
            retry.fill(false);

            for (i, (row, load)) in self.matrix.chunks_exact(n).zip(rhs).enumerate() {
                let mut product = [0.; 8];
                let mut magnitude = [0.; 8];
                for (&a, x) in row.iter().zip(output.iter()) {
                    if a == 0. {
                        continue;
                    }
                    for lane in 0..8 {
                        let term = a * x[lane];
                        product[lane] += term;
                        magnitude[lane] += term.abs();
                    }
                }
                for lane in 0..8 {
                    defect[i][lane] = load[lane] - product[lane];
                    let scale = load[lane].abs() + magnitude[lane];
                    retry[lane] |= !scale.is_finite()
                        || (product[lane] - load[lane]).abs()
                            > 1e-10 * scale.max(f64::MIN_POSITIVE);
                }
            }
            if attempt == 1 || !retry.contains(&true) {
                break;
            }
            // Refine all failed columns together. Recheck the corrected
            // panel before resorting to individually fused residuals.
            solve(&defect[..n], &mut correction[..n]);
            for (values, delta) in output.iter_mut().zip(&correction) {
                for lane in 0..8 {
                    if retry[lane] {
                        values[lane] += delta[lane];
                    }
                }
            }
        }
        for (lane, failed) in retry.into_iter().enumerate() {
            if failed {
                let load: PortValues = rhs.iter().map(|r| r[lane]).collect();
                for (row, value) in output.iter_mut().zip(self.solve(&load)?) {
                    row[lane] = value;
                }
            } else {
                super::progress::linear_solve();
            }
        }
        Ok(())
    }

    pub(super) fn accepts(&self, rhs: &[f64], weights: &[f64]) -> bool {
        balanced_residual(&self.matrix, rhs, weights)
    }

    pub(super) fn solve(&self, rhs: &[f64]) -> Result<PortValues, Diagnostic> {
        if rhs.len() != self.rows.len() || rhs.iter().any(|v| !v.is_finite()) {
            return Err(rejected("Invalid port correction"));
        }
        let mut b = smallvec::SmallVec::<[f64; 64]>::new();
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

#[multiversion::multiversion(targets("x86_64+avx2"))]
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

fn balanced_residual(matrix: &[f64], rhs: &[f64], x: &[f64]) -> bool {
    let n = rhs.len();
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
            return false;
        }
    }
    true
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
        if balanced_residual(matrix, rhs, x) {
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

// A continuously changing block needs only one Newton correction.
// Pivot in place on the trailing rows without building reusable factors.
// The caller retries a failed block with the full equilibrated system,
// then tests the physical equations again before accepting a solution.
#[multiversion::multiversion(targets("x86_64+avx2"))]
fn transient_eliminate(matrix: &mut [f64], rhs: &mut [f64]) -> Result<(), Diagnostic> {
    let timer = super::progress::timer();
    let n = rhs.len();
    for k in 0..n {
        let mut p = k;
        let mut best = matrix[k * n + k].abs();
        for i in k + 1..n {
            let magnitude = matrix[i * n + k].abs();
            if magnitude > best {
                best = magnitude;
                p = i;
            }
        }
        if !best.is_normal() {
            return Err(rejected("Singular port predictor"));
        }
        if p != k {
            let (top, bottom) = matrix.split_at_mut(p * n);
            top[k * n + k..(k + 1) * n].swap_with_slice(&mut bottom[k..n]);
            rhs.swap(k, p);
        }
        let (used, rest) = matrix.split_at_mut((k + 1) * n);
        let head = &used[k * n + k..];
        let first = rhs[k];
        for (row, b) in rest.chunks_exact_mut(n).zip(&mut rhs[k + 1..]) {
            if row[k] != 0. {
                let m = row[k] / head[0];
                for (v, &a) in row[k + 1..].iter_mut().zip(&head[1..]) {
                    *v -= m * a;
                }
                *b -= m * first;
            }
        }
    }
    super::progress::factored(timer, n, true);
    Ok(())
}
