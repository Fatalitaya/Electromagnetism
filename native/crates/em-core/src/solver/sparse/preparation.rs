//! Symbolic stage plans, passive port predictions and prepared solves.
use super::*;

impl Symbolic {
    pub(in crate::solver) async fn affine_stage(
        &self,
        matrix: &Matrix,
        h: f64,
    ) -> Result<std::sync::Arc<PreparedMatrix>, crate::solver::SolveError> {
        let step = h.to_bits();
        if let Some((_, _, factor)) = self
            .affine_stages
            .lock()
            .unwrap()
            .iter()
            .find(|(s, m, _)| *s == step && m == matrix)
        {
            return Ok(factor.clone());
        }
        let factor = std::sync::Arc::new(PreparedMatrix::new(matrix.clone(), self).await?);
        let mut entries = self.affine_stages.lock().unwrap();
        if entries.len() == 4 {
            entries.remove(0);
        }
        entries.push((step, matrix.clone(), factor.clone()));
        Ok(factor)
    }

    pub(in crate::solver) async fn stage_reduction(
        &self,
        fixed: &std::sync::Arc<Matrix>,
        changing: &[usize],
        step: f64,
    ) -> Result<Option<std::sync::Arc<reduction::Reduced>>, crate::solver::SolveError> {
        if changing.is_empty() || fixed.rows.len().saturating_sub(changing.len()) < 8 {
            return Ok(None);
        }
        let key = step.to_bits();
        if let Some((_, _, _, plan)) =
            self.stage_reductions
                .lock()
                .unwrap()
                .iter()
                .find(|(m, rows, h, _)| {
                    *h == key
                        && rows == changing
                        && (std::sync::Arc::ptr_eq(m, fixed) || m == fixed)
                })
        {
            if plan.is_some() {
                crate::solver::progress::stage_cache_hit();
            }
            return Ok(plan.clone());
        }
        let plan = reduction::Reduced::compile_stage(fixed, self, changing)
            .await?
            .map(std::sync::Arc::new);
        let mut cache = self.stage_reductions.lock().unwrap();
        if cache.len() == 4 {
            cache.remove(0);
        }
        cache.push((fixed.clone(), changing.to_vec(), key, plan.clone()));
        Ok(plan)
    }

    pub(crate) fn coupled_stages(&self) -> Self {
        // Number the two stages of each unknown adjacently, keeping cross-stage charge derivatives
        // in the corresponding block.
        let n = self.order.len();
        let order: Vec<_> = self.order.iter().flat_map(|&old| [old, n + old]).collect();
        let mut inverse = vec![0; 2 * n];
        for (new, &old) in order.iter().enumerate() {
            inverse[old] = new;
        }
        let blocks = self
            .blocks
            .iter()
            .map(|block| block.iter().flat_map(|&i| [2 * i, 2 * i + 1]).collect())
            .collect();
        let pivots = self
            .pivots
            .iter()
            .flat_map(|&(a, b)| [(a, b), (a + n, b + n)])
            .collect();
        let contacts = self.contacts.iter().flat_map(|&i| [i, i + n]).collect();
        let dynamic_cut = self
            .dynamic_cut
            .iter()
            .flat_map(|&row| [row, n + row])
            .collect();
        Self {
            newton_factors: Default::default(),
            order,
            inverse,
            blocks,
            work: MAX_WORK,
            pivots,
            contacts,
            dynamic_cut,
            affine_stages: Default::default(),
            stage_reductions: Default::default(),
            matrices: Default::default(),
        }
    }

    /// Each pair eliminates a degree-two node voltage and a redundant series current.
    pub(crate) fn plan_series(
        &mut self,
        nodes: usize,
        mappings: &[Vec<Option<usize>>],
        branches: &[crate::solver::dc::DcBranch],
    ) {
        let mut incident = vec![Vec::new(); nodes];
        use crate::model::element::Element;
        for (mapping, branch) in mappings.iter().zip(branches) {
            match branch.element {
                Element::Meter { .. } => {
                    self.contacts.extend(mapping[4]);
                    self.contacts.extend(mapping[2]);
                }
                Element::Resistor { .. } | Element::ThermalResistor(_) => {
                    self.contacts.extend(mapping[2]);
                }
                _ => {}
            }
            for (local, row) in mapping.iter().enumerate() {
                if let Some(row) = *row
                    && row < nodes
                {
                    let current = match local {
                        0 | 1 => mapping[2],
                        _ => mapping.get(local + 1).copied().flatten(),
                    };
                    incident[row].push(current);
                }
            }
        }
        let mut used = BTreeSet::new();
        for (node, edges) in incident.iter().enumerate() {
            if edges.len() == 2 {
                if let Some(current) = edges
                    .iter()
                    .flatten()
                    .find(|&&current| !used.contains(&current))
                {
                    used.insert(*current);
                    self.pivots.push((node, *current));
                }
            }
        }
        if crate::topology::passive::enabled() {
            // A zero-volt source is an actual equipotential connection. At a
            // junction otherwise touched only by positive fixed resistances,
            // its own signed current is determined by the original KCL row.
            let fixed_currents: BTreeSet<_> = branches
                .iter()
                .zip(mappings)
                .filter(|(branch, _)| branch.element.shunt_conductance().is_some())
                .filter_map(|(_, map)| map[2])
                .collect();
            for (branch, map) in branches.iter().zip(mappings) {
                if !matches!(branch.element, Element::DcVoltageSource { volts: 0.0 })
                    || map[0] == map[1]
                {
                    continue;
                }
                let current = map[2].unwrap();
                if used.contains(&current) {
                    continue;
                }
                if let Some(&node) = map[..2].iter().flatten().find(|&&node| {
                    incident[node].len() > 2
                        && incident[node]
                            .iter()
                            .all(|i| i.is_some_and(|i| i == current || fixed_currents.contains(&i)))
                }) {
                    self.pivots.push((node, current));
                    used.insert(current);
                }
            }
            let (interior, _) =
                crate::topology::passive::tree_rows(nodes, mappings, branches, false);
            // First substitute fixed resistor currents. The remaining interior
            // node diagonals then belong to the conductance Laplacian.
            self.contacts.extend(
                self.order
                    .iter()
                    .copied()
                    .filter(|&row| row < nodes && interior[row]),
            );
        }
        if crate::topology::passive::linear_dynamic_enabled()
            && branches.iter().any(|b| {
                b.element.is_nonlinear() && b.element.fixed_resistance_thermal_row().is_none()
            })
        {
            let (interior, currents) =
                crate::topology::passive::tree_rows(nodes, mappings, branches, true);
            self.dynamic_cut = currents;
            self.dynamic_cut.extend(
                self.order
                    .iter()
                    .copied()
                    .filter(|&row| row < nodes && interior[row]),
            );
        }
    }

    pub(in crate::solver) fn prepared(
        &self,
        branches: &std::sync::Arc<Vec<crate::solver::dc::DcBranch>>,
        step: u64,
    ) -> Option<std::sync::Arc<PreparedMatrix>> {
        let owner = std::sync::Arc::downgrade(branches);
        self.matrices
            .lock()
            .ok()?
            .iter()
            .find(|entry| entry.step == step && entry.branches.ptr_eq(&owner))
            .map(|entry| entry.matrix.clone())
    }

    pub(in crate::solver) async fn prepare(
        &self,
        branches: &std::sync::Arc<Vec<crate::solver::dc::DcBranch>>,
        step: u64,
        matrix: Matrix,
    ) -> Result<std::sync::Arc<PreparedMatrix>, crate::solver::SolveError> {
        let prepared = std::sync::Arc::new(PreparedMatrix::new(matrix, self).await?);
        if let Ok(mut entries) = self.matrices.lock() {
            if entries.len() >= 4 {
                entries.remove(0);
            }
            entries.push(CachedMatrix {
                branches: std::sync::Arc::downgrade(branches),
                step,
                matrix: prepared.clone(),
            });
        }
        Ok(prepared)
    }
}

/// A passive port response is an intermediate prediction. Its consumer
/// verifies the complete nonlinear stage equations after applying port currents.
/// Unit responses and condensed systems retain the ordinary checked solve.
pub(in crate::solver) enum PortPredictor {
    Checked(Box<PreparedMatrix>),
    Direct {
        entries: usize,
        inputs: Vec<(usize, crate::solver::Divisor)>,
        lower: Vec<(usize, usize, f64)>,
        upper: Vec<(usize, usize, f64)>,
        tails: Vec<(usize, f64)>,
    },
}

impl PortPredictor {
    pub(in crate::solver) async fn new(mut prepared: PreparedMatrix, symbolic: &Symbolic) -> Self {
        if prepared.reduction.is_some() {
            return Self::Checked(Box::new(prepared));
        }
        let Some(factors) = prepared.factors.take() else {
            return Self::Checked(Box::new(prepared));
        };
        // Trace every pivot swap backwards from the physical solution slots.
        // Each subtraction can then address its final slot directly without
        // moving the RHS. Keep the numerical updates in their original order.
        let mut slots = symbolic.order.clone();
        let mut lower = Vec::with_capacity(factors.elimination.operations.len());
        for (index, op) in factors.elimination.operations.into_iter().rev().enumerate() {
            if index % 128 == 0 {
                crate::solver::cooperative::checkpoint().await;
            }
            match op {
                RowOperation::Swap(i, j) => slots.swap(i, j),
                RowOperation::Subtract { row, pivot, factor } => {
                    lower.push((slots[row], slots[pivot], factor))
                }
            }
        }
        lower.reverse();
        let mut inputs = vec![(0, crate::solver::Divisor::Direct(1.0)); slots.len()];
        for (i, slot) in slots.into_iter().enumerate() {
            inputs[slot] = (symbolic.order[i], factors.elimination.scales[i]);
        }
        let mut upper = Vec::with_capacity(inputs.len());
        let mut tails = Vec::with_capacity(factors.upper.entries);
        for block in &symbolic.blocks {
            for &row in block.iter().rev() {
                let entries = &factors.upper.rows[row].0;
                if upper.len() % 32 == 0 || entries.len() > 128 {
                    crate::solver::cooperative::checkpoint().await;
                }
                let pivot = entries.partition_point(|&(col, _)| col < row);
                debug_assert_eq!(entries[pivot].0, row);
                tails.extend(
                    entries[pivot + 1..]
                        .iter()
                        .map(|&(col, v)| (symbolic.order[col], v)),
                );
                upper.push((symbolic.order[row], tails.len(), entries[pivot].1));
            }
        }
        // The predictor now owns a packed copy of every coefficient it needs.
        // Recycle only the row buffers, never the factors or a checked fallback.
        if inputs.len() <= BITSET_MAX_ROWS {
            if let Some(original) = prepared.original_for_reduction {
                PORT_ROWS.set(original);
            }
            PERMUTED_ROWS.set(prepared.matrix);
            UPPER_ROWS.set(factors.upper);
        }
        Self::Direct {
            entries: prepared.original_entries,
            inputs,
            lower,
            upper,
            tails,
        }
    }

    pub(in crate::solver) async fn predict(
        &self,
        rhs: &[f64],
        symbolic: &Symbolic,
    ) -> Result<Vec<f64>, crate::solver::SolveError> {
        let (entries, inputs, lower, upper, tails) = match self {
            Self::Checked(matrix) => return matrix.solve(rhs, symbolic).await,
            Self::Direct {
                entries,
                inputs,
                lower,
                upper,
                tails,
            } => (entries, inputs, lower, upper, tails),
        };
        if inputs.len() != rhs.len() {
            return Err(crate::solver::permanent(
                "Invalid passive port right-hand side",
            ));
        }
        crate::solver::progress::matrix_size(rhs.len(), *entries);
        crate::solver::progress::linear_solve();
        let timing = crate::solver::progress::timer();
        let mut x: Vec<_> = inputs
            .iter()
            .map(|&(row, scale)| scale.divide(rhs[row]))
            .collect();
        for chunk in lower.chunks(128) {
            crate::solver::cooperative::checkpoint().await;
            for &(row, pivot, factor) in chunk {
                x[row] -= factor * x[pivot];
            }
        }
        let mut start = 0;
        for (index, &(row, end, diagonal)) in upper.iter().enumerate() {
            if index % 32 == 0 || end - start > 128 {
                crate::solver::cooperative::checkpoint().await;
            }
            let sum: f64 = tails[start..end].iter().map(|&(col, v)| v * x[col]).sum();
            x[row] = (x[row] - sum) / diagonal;
            if !x[row].is_finite() {
                return Err(rejected("Non-finite passive port solution").into());
            }
            start = end;
        }
        crate::solver::progress::substituted(timing, true);
        Ok(x)
    }
}

impl PreparedMatrix {
    /// Apply the same equilibrated elimination to a panel of unit loads.
    /// Factorization and all backward-error checks remain shared with solve().
    pub(in crate::solver) async fn unit_columns(
        &self,
        rows: &[usize],
        symbolic: &Symbolic,
    ) -> Result<Vec<Vec<f64>>, crate::solver::SolveError> {
        let n = self.matrix.rows.len();
        let mut columns = Vec::with_capacity(rows.len());
        let mut rhs = vec![0.; n];
        // A single load materializes the elimination schedule. Batch the
        // remaining loads immediately, including the rest of the first panel.
        let mut pending = rows;
        if self.reduction.is_none()
            && self.factors.get().is_none()
            && let Some((&first, rest)) = rows.split_first()
        {
            rhs[first] = 1.;
            columns.push(self.solve(&rhs, symbolic).await?);
            rhs[first] = 0.;
            pending = rest;
        }
        // The first solve fixes the pivot sequence. Only independent RHS
        // panels can share the scheduler's spare permit. Keep their original
        // order and let each panel check and retry its own columns.
        if pending.len() >= 48
            && n >= 512
            && self.reduction.is_none()
            && crate::solver::cooperative::helper_available()
        {
            let (left, right) = pending.split_at((pending.len() / 16) * 8);
            let ((), tail) = crate::solver::cooperative::poll_pair(
                self.unit_panels(left, symbolic, &mut columns, &mut rhs),
                async {
                    let mut tail = Vec::with_capacity(right.len());
                    self.unit_panels(right, symbolic, &mut tail, &mut vec![0.; n])
                        .await?;
                    Ok(tail)
                },
            )
            .await?;
            columns.extend(tail);
        } else {
            self.unit_panels(pending, symbolic, &mut columns, &mut rhs)
                .await?;
        }
        Ok(columns)
    }

    async fn unit_panels(
        &self,
        pending: &[usize],
        symbolic: &Symbolic,
        columns: &mut Vec<Vec<f64>>,
        rhs: &mut [f64],
    ) -> Result<(), crate::solver::SolveError> {
        const LANES: usize = 8;
        let n = self.matrix.rows.len();
        let mut panel = vec![[0.; LANES]; n];
        let mut norms = vec![[0_f64; LANES]; n];
        for chunk in pending.chunks(LANES) {
            crate::solver::cooperative::checkpoint().await;
            let Some(factors) = self.factors.get().filter(|_| self.reduction.is_none()) else {
                for &row in chunk {
                    rhs[row] = 1.;
                    columns.push(self.solve(rhs, symbolic).await?);
                    rhs[row] = 0.;
                }
                continue;
            };
            let timer = crate::solver::progress::timer();
            panel.fill([0.; LANES]);
            for (lane, &row) in chunk.iter().enumerate() {
                let r = symbolic.inverse[row];
                panel[r][lane] = factors.elimination.scales[r].divide(1.);
            }
            for (i, operation) in factors.elimination.operations.iter().enumerate() {
                if i % 512 == 0 {
                    crate::solver::cooperative::checkpoint().await;
                }
                match *operation {
                    RowOperation::Swap(a, b) => panel.swap(a, b),
                    RowOperation::Subtract { row, pivot, factor } => {
                        let from = panel[pivot];
                        for (v, x) in panel[row].iter_mut().zip(from) {
                            *v -= factor * x;
                        }
                    }
                }
            }
            for block in &symbolic.blocks {
                for &row in block.iter().rev() {
                    let (diagonal, tail) = factors.upper.rows[row].upper(row);
                    let mut sum = [0.; LANES];
                    for &(j, coefficient) in tail {
                        for (v, x) in sum.iter_mut().zip(panel[j]) {
                            *v += coefficient * x;
                        }
                    }
                    for (v, total) in panel[row].iter_mut().zip(sum) {
                        *v = (*v - total) / diagonal;
                    }
                }
            }
            // Validate the panel while it is still in elimination order.
            // All columns share the row traversal and coefficient norm.
            for block in &symbolic.blocks {
                let mut maximum = [0_f64; LANES];
                for &row in block {
                    for (m, x) in maximum.iter_mut().zip(panel[row]) {
                        *m = m.max(x.abs());
                    }
                }
                for &row in block {
                    norms[row] = maximum;
                }
            }
            let mut valid = [true; LANES];
            for (row, values) in self.matrix.rows.iter().enumerate() {
                if row % 32 == 0 || values.0.len() > 128 {
                    crate::solver::cooperative::checkpoint().await;
                }
                let mut product = [0.; LANES];
                let mut magnitude = [0.; LANES];
                let mut coefficient_norm = 0.;
                for &(col, a) in &values.0 {
                    coefficient_norm += a.abs();
                    let x = &panel[col];
                    for lane in 0..LANES {
                        let term = a * x[lane];
                        product[lane] += term;
                        magnitude[lane] += term.abs();
                    }
                }
                for (lane, &target) in chunk.iter().enumerate() {
                    valid[lane] &= Matrix::residual_ok(
                        product[lane],
                        magnitude[lane],
                        coefficient_norm,
                        norms[row][lane],
                        f64::from(symbolic.inverse[target] == row),
                        values.0.len(),
                    );
                }
            }
            for (lane, &target) in chunk.iter().enumerate() {
                crate::solver::progress::linear_solve();
                if valid[lane] {
                    let mut column = vec![0.; n];
                    for (j, &r) in symbolic.order.iter().enumerate() {
                        column[r] = panel[j][lane];
                    }
                    columns.push(column);
                } else {
                    rhs[target] = 1.;
                    columns.push(self.solve(rhs, symbolic).await?);
                    rhs[target] = 0.;
                }
            }
            crate::solver::progress::substituted(timer, true);
        }
        Ok(())
    }

    pub(in crate::solver) async fn new(
        matrix: Matrix,
        symbolic: &Symbolic,
    ) -> Result<Self, crate::solver::SolveError> {
        let original_entries = matrix.entries;
        let reduction = reduction::Reduced::compile(&matrix, symbolic).await?;
        let matrix = if reduction.is_some() {
            matrix
        } else {
            matrix.permute(symbolic).await?
        };
        Ok(Self {
            original_for_reduction: None,
            original_entries,
            reduction,
            matrix,
            factors: Default::default(),
            fallback: Default::default(),
        })
    }
    /// Reuse the full factors for two right-hand sides at the same Jacobian. Fall back to
    /// condensation if pivoting or validation fails.
    pub(in crate::solver) async fn newton_pair(
        original: Matrix,
        symbolic: &Symbolic,
    ) -> Result<Self, crate::solver::SolveError> {
        if original.rows.len() > BITSET_MAX_ROWS
            || (symbolic.pivots.is_empty() && symbolic.contacts.is_empty())
        {
            return Self::new(original, symbolic).await;
        }
        let mut matrix = PERMUTED_ROWS.take();
        original.permute_into(symbolic, &mut matrix).await;
        Ok(Self {
            original_entries: original.entries,
            original_for_reduction: Some(original),
            reduction: None,
            matrix,
            factors: Default::default(),
            fallback: Default::default(),
        })
    }

    pub(in crate::solver) async fn solve(
        &self,
        rhs: &[f64],
        symbolic: &Symbolic,
    ) -> Result<Vec<f64>, crate::solver::SolveError> {
        crate::solver::progress::matrix_size(rhs.len(), self.original_entries);
        if let Some(original) = &self.original_for_reduction {
            let result = self
                .matrix
                .solve_permuted(rhs, symbolic, Some(&self.factors))
                .await;
            if result.is_err()
                && let Some(reduced) = reduction::Reduced::compile(original, symbolic).await?
                && let Some(x) = reduced.solve(original, rhs, None).await?
            {
                return Ok(x);
            }
            return result;
        }
        if let Some(reduction) = &self.reduction {
            if let Some(x) = reduction
                .solve(&self.matrix, rhs, Some(&self.factors))
                .await?
            {
                return Ok(x);
            }
            if self.fallback.get().is_none() {
                let _ = self
                    .fallback
                    .set((self.matrix.permute(symbolic).await?, Default::default()));
            }
            let (matrix, factors) = self.fallback.get().expect("initialized full system");
            return matrix.solve_permuted(rhs, symbolic, Some(factors)).await;
        }
        self.matrix
            .solve_permuted(rhs, symbolic, Some(&self.factors))
            .await
    }
}
