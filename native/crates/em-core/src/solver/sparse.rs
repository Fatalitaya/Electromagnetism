//! Equilibrate rows before sparse elimination with partial pivoting. Algebraically independent
//! blocks solve within one candidate and are accepted together.
use crate::model::element::rejected;
use em_protocol::contract::Diagnostic;
use std::collections::{BTreeMap, BTreeSet};

const MAX_UNKNOWNS: usize = 8 * em_protocol::contract::MAX_BRANCHES;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_WORK: usize = 100_000_000;
pub(super) const BITSET_MAX_ROWS: usize = 4 * u128::BITS as usize;

/// Traverse rows in ascending order across representations to preserve pivot tie-breaking and
/// floating-point update order.
enum ColumnRows {
    Small(Vec<u128>),
    Medium(Vec<[u128; 4]>),
    Large(Vec<BTreeSet<usize>>),
}

impl ColumnRows {
    fn new(rows: usize) -> Self {
        if rows <= u128::BITS as usize {
            Self::Small(vec![0; rows])
        } else if rows <= BITSET_MAX_ROWS {
            Self::Medium(vec![[0; 4]; rows])
        } else {
            Self::Large(vec![BTreeSet::new(); rows])
        }
    }

    fn insert(&mut self, column: usize, row: usize) {
        match self {
            Self::Small(columns) => columns[column] |= 1_u128 << row,
            Self::Medium(columns) => columns[column][row / 128] |= 1_u128 << (row % 128),
            Self::Large(columns) => { columns[column].insert(row); }
        }
    }

    fn remove(&mut self, column: usize, row: usize) {
        match self {
            Self::Small(columns) => columns[column] &= !(1_u128 << row),
            Self::Medium(columns) => columns[column][row / 128] &= !(1_u128 << (row % 128)),
            Self::Large(columns) => { columns[column].remove(&row); }
        }
    }

    fn clear(&mut self, column: usize) {
        match self {
            Self::Small(columns) => columns[column] = 0,
            Self::Medium(columns) => columns[column] = [0; 4],
            Self::Large(columns) => columns[column].clear(),
        }
    }

    fn rows_from(&self, column: usize, start: usize, rows: &mut Vec<usize>) {
        rows.clear();
        match self {
            Self::Small(columns) => {
                let bits = columns[column] & u128::MAX.checked_shl(start as u32).unwrap_or(0);
                Self::append_bits(bits, 0, rows);
            }
            Self::Medium(columns) => {
                let mut mask = u128::MAX << (start % 128);
                for (word, &bits) in columns[column].iter().enumerate().skip(start / 128) {
                    Self::append_bits(bits & mask, word * 128, rows);
                    mask = u128::MAX;
                }
            }
            Self::Large(columns) => rows.extend(columns[column].range(start..).copied()),
        }
    }

    fn append_bits(mut bits: u128, offset: usize, rows: &mut Vec<usize>) {
        while bits != 0 {
            rows.push(offset + bits.trailing_zeros() as usize);
            bits &= bits - 1;
        }
    }
}

/// Keep coefficients contiguous and sorted. Elimination allocates storage per row.
#[derive(Clone, Default, Debug, PartialEq)]
struct Row(Vec<(usize, f64)>);
impl Row {
    fn get(&self, col: &usize) -> Option<&f64> { self.0.binary_search_by_key(col, |e| e.0).ok().map(|i| &self.0[i].1) }
    fn remove(&mut self, col: &usize) -> Option<f64> { self.0.binary_search_by_key(col, |e| e.0).ok().map(|i| self.0.remove(i).1) }
    fn iter(&self) -> impl Iterator<Item = (&usize, &f64)> { self.0.iter().map(|(c,v)| (c,v)) }
    fn keys(&self) -> impl Iterator<Item = &usize> { self.0.iter().map(|(c,_)| c) }
    fn values(&self) -> impl Iterator<Item = &f64> { self.0.iter().map(|(_,v)| v) }
    fn range(&self, range: std::ops::RangeFrom<usize>) -> impl Iterator<Item = (&usize, &f64)> {
        let start = self.0.partition_point(|(c,_)| *c < range.start);
        self.0[start..].iter().map(|(c,v)| (c,v))
    }
}
impl std::ops::Index<&usize> for Row {
    type Output = f64;
    fn index(&self, col: &usize) -> &f64 { self.get(col).expect("existing pivot") }
}

// Retain row operations to solve further right-hand sides against the same coefficient matrix.
#[derive(Default)]
struct Elimination {
    scales: Vec<super::Divisor>,
    operations: Vec<RowOperation>,
}

enum RowOperation {
    Swap(usize, usize),
    Subtract { row: usize, pivot: usize, factor: f64 },
}

struct Factors {
    upper: Matrix,
    elimination: Elimination,
}

impl Factors {
    /// Bound the feedback from changed coefficients through these factors.
    /// Only the changed columns can feed another iteration of A⁻¹ ΔA.
    async fn contracts_update(&self, old: &Matrix, new: &Matrix) -> bool {
        let mut bound = vec![0.0; old.rows.len()];
        let mut changed = vec![false; old.rows.len()];
        for (row, (previous, current)) in old.rows.iter().zip(&new.rows).enumerate() {
            if row % 64 == 0 { super::cooperative::checkpoint().await; }
            if previous == current { continue; }
            for &(column, value) in &previous.0 {
                let difference = (value - current.get(&column).copied().unwrap_or(0.0)).abs();
                if difference != 0.0 {
                    changed[column] = true;
                    bound[row] += difference;
                }
            }
            for &(column, value) in &current.0 {
                if previous.get(&column).is_none() {
                    changed[column] = true;
                    bound[row] += value.abs();
                }
            }
            bound[row] = self.elimination.scales[row].divide(bound[row]);
        }
        // Propagate row-sum bounds through the equilibrated pivot permutation
        // and triangular solves without relying on cancellation.
        for (i, op) in self.elimination.operations.iter().enumerate() {
            if i % 128 == 0 { super::cooperative::checkpoint().await; }
            match *op {
                RowOperation::Swap(i, j) => bound.swap(i, j),
                RowOperation::Subtract { row, pivot, factor } => bound[row] += factor.abs() * bound[pivot],
            }
        }
        for (i, row) in self.upper.rows.iter().enumerate().rev() {
            if i % 64 == 0 { super::cooperative::checkpoint().await; }
            let tail: f64 = row.range(i + 1..).map(|(&j, &a)| a.abs() * bound[j]).sum();
            bound[i] = (bound[i] + tail) / row[&i].abs();
            // Keep a margin below the unit bound for a nonsingular update.
            if !bound[i].is_finite() || (changed[i] && bound[i] >= 0.5) { return false; }
        }
        true
    }
}

type FactorCache = std::sync::OnceLock<Factors>;

pub(super) struct PreparedMatrix {
    original_for_reduction: Option<Matrix>,
    original_entries: usize,
    reduction: Option<reduction::Reduced>,
    matrix: Matrix,
    factors: FactorCache,
    fallback: std::sync::OnceLock<(Matrix, FactorCache)>,
}

struct CachedMatrix {
    branches: std::sync::Weak<Vec<super::dc::DcBranch>>,
    step: u64,
    matrix: std::sync::Arc<PreparedMatrix>,
}

mod indexed;
mod refactor;
pub(super) mod reduction;
mod small;

pub(crate) struct Symbolic {
    newton_factors: std::sync::Mutex<Option<refactor::Factors>>,
    pivots: Vec<(usize, usize)>,
    contacts: Vec<usize>,
    dynamic_cut: Vec<usize>,
    affine_stages: std::sync::Mutex<Vec<(u64, Matrix, std::sync::Arc<PreparedMatrix>)>>,
    stage_reductions: std::sync::Mutex<Vec<(std::sync::Arc<Matrix>, Vec<usize>, u64, Option<std::sync::Arc<reduction::Reduced>>)>>,
    matrices: std::sync::Mutex<Vec<CachedMatrix>>,
    order: Vec<usize>, inverse: Vec<usize>, blocks: Vec<Vec<usize>>, work: usize,
}

#[derive(Default, PartialEq)]
pub struct Matrix {
    rows: Vec<Row>,
    entries: usize,
}

// Take ownership of the factors before suspension. Another trajectory or nested solve may use this
// thread meanwhile.
thread_local! {
    static PERMUTED_ROWS: std::cell::Cell<Matrix> = std::cell::Cell::default();
    static UPPER_ROWS: std::cell::Cell<Matrix> = std::cell::Cell::default();
}

impl Clone for Matrix {
    fn clone(&self) -> Self {
        Self { rows: self.rows.clone(), entries: self.entries }
    }

    fn clone_from(&mut self, source: &Self) {
        self.rows.resize_with(source.rows.len(), Row::default);
        for (target, row) in self.rows.iter_mut().zip(&source.rows) {
            target.0.clone_from(&row.0);
        }
        self.entries = source.entries;
    }
}

impl Matrix {
    pub fn new(size: usize) -> Result<Self, Diagnostic> {
        if size > MAX_UNKNOWNS {
            return Err(rejected("Sparse unknown resource limit exceeded"));
        }
        Ok(Self {
            rows: vec![Row::default(); size],
            entries: 0,
        })
    }

    pub(super) fn reset(&mut self, size: usize) -> Result<(), Diagnostic> {
        if size > MAX_UNKNOWNS { return Err(rejected("Sparse unknown resource limit exceeded")); }
        self.rows.resize_with(size, Row::default);
        for row in &mut self.rows { row.0.clear(); }
        self.entries = 0;
        Ok(())
    }

    /// The compiled stamp list supplies each slot once, in increasing column order.
    pub(super) fn append(&mut self, row: usize, col: usize, value: f64) -> Result<(), super::SolveError> {
        if value == 0.0 { return Ok(()); }
        if !value.is_finite() || self.entries == MAX_ENTRIES {
            return Err(super::permanent("Invalid compiled sparse coefficient or fill limit"));
        }
        debug_assert!(self.rows[row].0.last().is_none_or(|&(last, _)| last < col));
        self.rows[row].0.push((col, value));
        self.entries += 1;
        Ok(())
    }

    pub fn add(&mut self, row: usize, col: usize, value: f64) -> Result<(), Diagnostic> {
        self.add_solver(row, col, value).map_err(Into::into)
    }

    /// Compact rows can omit zero entries. Check the bound slot before
    /// falling back to insertion, including when a coefficient cancels.
    pub(crate) fn add_bound(&mut self, row: usize, col: usize, slot: usize, value: f64)
        -> Result<(), super::SolveError> {
        if let Some((column, coefficient)) = self.rows[row].0.get_mut(slot)
            && *column == col
        {
            let sum = *coefficient + value;
            if sum.is_finite() && sum != 0.0 {
                *coefficient = sum;
                return Ok(());
            }
        }
        self.add_solver(row, col, value)
    }

    pub(crate) fn add_solver(&mut self, row: usize, col: usize, value: f64) -> Result<(), super::SolveError> {
        if row >= self.rows.len() || col >= self.rows.len() || !value.is_finite() {
            return Err(super::permanent("Invalid sparse coefficient or index"));
        }
        if value == 0.0 {
            return Ok(());
        }
        let coefficients = &mut self.rows[row].0;
        match coefficients.binary_search_by_key(&col, |entry| entry.0) {
            Ok(index) => {
                let next = coefficients[index].1 + value;
                if !next.is_finite() {
                    return Err(rejected("Non-finite sparse coefficient sum").into());
                }
                if next == 0.0 {
                    coefficients.remove(index);
                    self.entries -= 1;
                } else {
                    coefficients[index].1 = next;
                }
            }
            Err(index) => {
                if self.entries == MAX_ENTRIES {
                    return Err(super::permanent("Sparse fill resource limit exceeded"));
                }
                coefficients.insert(index, (col, value));
                self.entries += 1;
            }
        }
        Ok(())
    }

    /// Both workspaces start from the same fixed matrix. Only device and constraint rows
    /// can have acquired (or lost) coefficients since the previous assembly.
    pub(super) fn restore_rows(&mut self, fixed: &Self, rows: &[usize]) {
        if rows.len() == self.rows.len() {
            self.clone_from(fixed);
            return;
        }
        for &row in rows {
            let target = &mut self.rows[row].0;
            self.entries -= target.len();
            target.clone_from(&fixed.rows[row].0);
            self.entries += target.len();
        }
    }

    pub(super) fn clear_row(&mut self, row: usize) {
        self.entries -= self.rows[row].0.len();
        self.rows[row].0.clear();
    }

    pub(super) fn principal_block(&self, owned: &[usize]) -> Result<Matrix, super::SolveError> {
        let mut block = Matrix::new(owned.len())?;
        for (i, &row) in owned.iter().enumerate() {
            for (&col, &value) in self.rows[row].iter() {
                if let Ok(j) = owned.binary_search(&col) { block.append(i,j,value)?; }
            }
        }
        Ok(block)
    }

    pub(super) fn row_product(&self, row: usize, x: &[f64]) -> f64 {
        self.rows[row].iter().map(|(&col, &value)| value * x[col]).sum()
    }

    pub(super) fn product_and_magnitude(&self, row: usize, x: &[f64]) -> (f64, f64) {
        self.rows[row].0.iter().fold((0.0, 0.0), |(sum, magnitude), &(col, value)| {
            let term = value * x[col];
            (sum + term, magnitude + term.abs())
        })
    }

    pub(crate) fn row_magnitude(&self, row: usize, x: &[f64]) -> f64 {
        self.rows[row]
            .iter()
            .map(|(&col, &v)| (v * x[col]).abs())
            .sum()
    }

    pub fn nonzeros(&self) -> usize {
        self.entries
    }

    /// Partition by the union of row and column dependencies, including coupling between real and
    /// imaginary AC variables.
    fn blocks(&self) -> Vec<Vec<usize>> {
        fn root(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        let mut parent: Vec<_> = (0..self.rows.len()).collect();
        for (row, values) in self.rows.iter().enumerate() {
            for &col in values.keys() {
                let a = root(&mut parent, row);
                let b = root(&mut parent, col);
                parent[a.max(b)] = a.min(b);
            }
        }
        let mut blocks = BTreeMap::<usize, Vec<usize>>::new();
        for row in 0..self.rows.len() {
            blocks.entry(root(&mut parent, row)).or_default().push(row);
        }
        blocks.into_values().collect()
    }

    /// Return a solution only after every block and the original backward residual pass validation.
    pub fn solve(&self, rhs: &[f64]) -> Result<Vec<f64>, Diagnostic> {
        if rhs.len() != self.rows.len() || rhs.iter().any(|v| !v.is_finite()) {
            return Err(rejected("Invalid sparse right-hand side"));
        }
        let symbolic = self.analyze()?;
        self.solve_symbolic(rhs, &symbolic)
    }

    pub(crate) fn analyze(&self) -> Result<Symbolic, Diagnostic> {
        super::progress::symbolic_rebuild();
        let mut work = MAX_WORK;
        let order = self.minimum_degree(&mut work)?;
        let mut inverse = vec![0; order.len()];
        for (new, &old) in order.iter().enumerate() { inverse[old] = new; }
        let blocks = self.blocks().into_iter().map(|block| {
            let mut block: Vec<_> = block.into_iter().map(|old| inverse[old]).collect();
            block.sort_unstable(); block
        }).collect();
        Ok(Symbolic { newton_factors: Default::default(), pivots: Vec::new(), contacts: Vec::new(), dynamic_cut: Vec::new(), affine_stages:Default::default(), stage_reductions: Default::default(), matrices: Default::default(), order, inverse, blocks, work })
    }

    pub(crate) fn solve_symbolic(&self, rhs: &[f64], symbolic: &Symbolic) -> Result<Vec<f64>, Diagnostic> {
        super::cooperative::complete(self.solve_symbolic_async(rhs, symbolic)).map_err(Into::into)
    }

    pub(super) async fn solve_symbolic_async(
        &self, rhs: &[f64], symbolic: &Symbolic,
    ) -> Result<Vec<f64>, super::SolveError> {
        super::progress::matrix_size(self.rows.len(), self.entries);
        if let Some(reduced) = reduction::Reduced::compile(self, symbolic).await? {
            if let Some(x) = reduced.solve(self, rhs, None).await? { return Ok(x); }
        }
        let matrix = self.permute(symbolic).await?;
        matrix.solve_permuted(rhs, symbolic, None).await
    }

    /// For bitset columns, try full factorization first to avoid unnecessary condensation and
    /// voltage recovery.
    pub(super) async fn solve_newton_async(
        &self, rhs: &[f64], symbolic: &Symbolic,
    ) -> Result<Vec<f64>, super::SolveError> {
        if self.rows.len() > BITSET_MAX_ROWS {
            return self.solve_symbolic_async(rhs, symbolic).await;
        }
        super::progress::matrix_size(self.rows.len(), self.entries);
        if let Some(solution) = refactor::solve(self, rhs, symbolic) {
            return Ok(solution);
        }
        let mut matrix = PERMUTED_ROWS.take();
        self.permute_into(symbolic, &mut matrix).await;
        let result = matrix.solve_permuted(rhs, symbolic, None).await;
        PERMUTED_ROWS.set(matrix);
        match result {
            Ok(solution) => Ok(solution),
            Err(full_error) => {
                if let Some(reduced) = reduction::Reduced::compile(self, symbolic).await?
                    && let Some(solution) = reduced.solve(self, rhs, None).await?
                {
                    return Ok(solution);
                }
                Err(full_error)
            }
        }
    }

    pub(super) async fn solve_after_reduction(
        &self, rhs: &[f64], symbolic: &Symbolic,
    ) -> Result<Vec<f64>, super::SolveError> {
        if self.rows.len() <= BITSET_MAX_ROWS {
            return self.solve_newton_async(rhs, symbolic).await;
        }
        // The stage reduction already failed its original-equation check.
        // Try the full pivoted system before compiling a second reduction.
        let full = self.permute(symbolic).await?;
        if let Ok(solution) = full.solve_permuted(rhs, symbolic, None).await {
            return Ok(solution);
        }
        // Full elimination can also exhaust its fill/work budget on a
        // system that the ordinary static condensation can still solve.
        self.solve_newton_async(rhs, symbolic).await
    }

    async fn permute(&self, symbolic: &Symbolic) -> Result<Self, super::SolveError> {
        let mut matrix = Self::default();
        self.permute_into(symbolic, &mut matrix).await;
        Ok(matrix)
    }

    async fn permute_into(&self, symbolic: &Symbolic, matrix: &mut Matrix) {
        matrix.rows.resize_with(symbolic.order.len(), Row::default);
        for (&row, target) in symbolic.order.iter().zip(&mut matrix.rows) {
            super::cooperative::checkpoint().await;
            // The permutation is bijective, so finite, unique coefficients can be written directly
            // to their destinations.
            target.0.clear();
            target.0.extend(self.rows[row].0.iter().map(|&(col, value)| (symbolic.inverse[col], value)));
            target.0.sort_unstable_by_key(|&(col, _)| col);
        }
        matrix.entries = self.entries;
    }

    async fn solve_permuted(&self, rhs: &[f64], symbolic: &Symbolic, cache: Option<&FactorCache>) -> Result<Vec<f64>, super::SolveError> {
        super::progress::linear_solve();
        let order = &symbolic.order;
        if rhs.len() != order.len() {
            return Err(super::permanent("Invalid sparse right-hand side or symbolic layout"));
        }
        let b: Vec<_> = order.iter().map(|&old| rhs[old]).collect();
        let solution = self.solve_blocks(&b, MAX_ENTRIES, symbolic.work, &symbolic.blocks, cache, false).await?;
        let mut x = vec![0.0; order.len()];
        for (new, &old) in order.iter().enumerate() {
            x[old] = solution[new];
        }
        Ok(x)
    }

    /// Apply symmetric minimum-degree ordering to the structural union to reduce fill. The
    /// numerical matrix may be asymmetric or indefinite.
    fn minimum_degree(&self, work: &mut usize) -> Result<Vec<usize>, Diagnostic> {
        let n = self.rows.len();
        let mut graph = vec![BTreeSet::new(); n];
        let mut edges = 0;
        for (row, values) in self.rows.iter().enumerate() {
            for &col in values.keys() {
                if row != col && graph[row].insert(col) {
                    graph[col].insert(row);
                    edges += 2;
                }
            }
        }
        let mut queue: BTreeSet<_> = graph
            .iter()
            .enumerate()
            .map(|(i, neighbors)| (neighbors.len(), i))
            .collect();
        let mut order = Vec::with_capacity(n);
        while let Some((_, node)) = queue.pop_first() {
            let neighbors: Vec<_> = graph[node].iter().copied().collect();
            spend(work, neighbors.len().saturating_mul(neighbors.len()).max(1))?;
            for &a in &neighbors {
                queue.remove(&(graph[a].len(), a));
            }
            for (i, &a) in neighbors.iter().enumerate() {
                graph[a].remove(&node);
                edges -= 2;
                for &b in &neighbors[i + 1..] {
                    if graph[a].insert(b) {
                        graph[b].insert(a);
                        edges += 2;
                        if edges > 2 * MAX_ENTRIES {
                            return Err(rejected("Sparse ordering fill resource limit exceeded"));
                        }
                    }
                }
            }
            for &a in &neighbors {
                queue.insert((graph[a].len(), a));
            }
            graph[node].clear();
            order.push(node);
        }
        Ok(order)
    }

    async fn solve_blocks(&self, rhs: &[f64], max_entries: usize, work: usize, blocks: &[Vec<usize>], cache: Option<&FactorCache>, reduced: bool) -> Result<Vec<f64>, super::SolveError> {
        let sample = super::replay_profile::matrix_sample();
        let cached = sample.is_some() && cache.is_some_and(|c| c.get().is_some());
        let result = self.eliminate(rhs, max_entries, work, blocks, cache, reduced).await;
        if let Some((number, start)) = sample {
            let nanos = start.elapsed().as_nanos();
            let entries: Vec<_> = self.rows.iter().enumerate().flat_map(|(i, row)|
                row.0.iter().map(move |&(j, value)| format!("[{i},{j},{value:e}]"))).collect();
            let x = result.as_ref().map_or_else(|_| "null".to_string(), |x| format!("{x:?}"));
            println!(concat!(r#"{{"matrix_sample":{},"custom_ns":{},"blocks":{},"cached":{},"reduced":{},"#,
                r#""entries":[{}],"rhs":{:?},"solution":{}}}"#),
                number, nanos, blocks.len(), cached, reduced,
                entries.join(","), rhs, x);
        }
        result
    }

    async fn eliminate(&self, rhs: &[f64], max_entries: usize, mut work: usize, blocks: &[Vec<usize>], cache: Option<&FactorCache>, reduced: bool) -> Result<Vec<f64>, super::SolveError> {
        let n = self.rows.len();
        if rhs.len() != n || rhs.iter().any(|v| !v.is_finite()) {
            return Err(super::permanent("Invalid sparse right-hand side"));
        }
        let timing = super::progress::timer();
        // Use stack elimination for small islands when the budget covers even complete fill.
        if n <= small::LIMIT && cache.is_none() && max_entries >= n * n && work >= n * n * (n + 2) {
            return small::solve(self, rhs, blocks, timing, reduced).await;
        }
        if cache.is_none() && (129..=indexed::MAX_ROWS).contains(&n) && max_entries >= n*n {
            return indexed::solve(self, rhs, blocks, work, timing, reduced).await;
        }
        let cached = cache.and_then(FactorCache::get);
        if let Some(factors) = cached {
            let mut b: Vec<_> = rhs.iter().zip(&factors.elimination.scales).map(|(&value, scale)| scale.divide(value)).collect();
            for (i, op) in factors.elimination.operations.iter().enumerate() {
                if i % 128 == 0 { super::cooperative::checkpoint().await; }
                match *op {
                    RowOperation::Swap(i, j) => b.swap(i, j),
                    RowOperation::Subtract { row, pivot, factor } => b[row] -= factor * b[pivot],
                }
            }
            let solution = self.back_substitute(&factors.upper, &b, blocks, rhs).await;
            super::progress::substituted(timing, true);
            return solution;
        }
        let mut record = cache.map(|_| Elimination::default());
        let mut fill_insertions = 0;
        let reusable = cache.is_none() && n <= BITSET_MAX_ROWS;
        let mut a = if reusable {
            let mut rows = UPPER_ROWS.take();
            rows.clone_from(self);
            rows
        } else {
            self.clone()
        };
        let mut b = rhs.to_vec();
        let mut columns = ColumnRows::new(n);
        for (row, values) in a.rows.iter_mut().enumerate() {
            super::cooperative::checkpoint().await;
            let scale = values.values().fold(0.0_f64, |s, v| s.max(v.abs()));
            if scale == 0.0 {
                return Err(rejected("Singular system: empty equation").into());
            }
            let scale = super::Divisor::new(scale);
            for (col, value) in &mut values.0 {
                *value = scale.divide(*value);
                columns.insert(*col, row);
            }
            if let Some(record) = &mut record { record.scales.push(scale); }
            b[row] = scale.divide(b[row]);
            if !b[row].is_finite() {
                return Err(rejected("Non-finite equilibrated right-hand side").into());
            }
        }
        let mut remaining = Vec::new();
        let mut tail = Vec::new();

        for block in blocks {
            for &col in block {
                super::cooperative::checkpoint().await;
                columns.rows_from(col, col, &mut remaining);
                if remaining.is_empty() { return Err(rejected("Singular system: empty pivot column").into()); }
                spend(&mut work, remaining.len()).map_err(super::SolveError::Permanent)?;
                let (pivot, diagonal) = remaining.iter()
                    .map(|&row| (row, a.rows[row][&col]))
                    .max_by(|(_, x), (_, y)| x.abs().total_cmp(&y.abs()))
                    .unwrap();
                if diagonal.abs() <= 64.0 * f64::EPSILON {
                    return Err(rejected(
                        "Singular or ill-conditioned system: dependent branch constraints",
                    ).into());
                }
                if col != pivot {
                    if let Some(record) = &mut record { record.operations.push(RowOperation::Swap(col, pivot)); }
                    // Subsequent pivots search only rows below col. Only the displaced
                    // equation at pivot needs its column index updated.
                    for &j in a.rows[pivot].keys() { columns.remove(j, pivot); }
                    for &j in a.rows[col].keys() { columns.insert(j, pivot); }
                    a.rows.swap(col, pivot);
                }
                b.swap(col, pivot);
                tail.clear();
                tail.extend(a.rows[col]
                    .range(col + 1..)
                    .map(|(&j, &v)| (j, v)));
                // The swap may remove pivot from the rows below col, but cannot add a
                // new row there. remove() below checks the displaced equation.
                columns.clear(col);
                let pivot_divisor = super::Divisor::new(diagonal);
                for &row in &remaining {
                    if row == col { continue; }
                    super::cooperative::checkpoint().await;
                    let Some(value) = a.rows[row].remove(&col) else {
                        continue;
                    };
                    a.entries -= 1;
                    let factor = pivot_divisor.divide(value);
                    // Row equilibration can underflow a coefficient to zero after its pivot-column
                    // entry has already been removed.
                    if factor == 0.0 {
                        continue;
                    }
                    spend(&mut work, tail.len() + 1).map_err(super::SolveError::Permanent)?;
                    for (entry, &(j, v)) in tail.iter().enumerate() {
                        if entry % 128 == 127 { super::cooperative::checkpoint().await; }
                        let previous_entries = a.entries;
                        a.add_solver(row, j, -factor * v)?;
                        if a.entries > previous_entries {
                            columns.insert(j, row);
                            fill_insertions += 1;
                        } else if a.entries < previous_entries {
                            columns.remove(j, row);
                        }
                        if a.entries > max_entries {
                            return Err(super::permanent("Sparse fill resource limit exceeded"));
                        }
                    }
                    if record.as_ref().is_some_and(|r| r.operations.len() >= MAX_ENTRIES) {
                        record = None;
                    }
                    if let Some(record) = &mut record {
                        record.operations.push(RowOperation::Subtract { row, pivot: col, factor });
                    }
                    b[row] -= factor * b[col];
                    if !b[row].is_finite() {
                        return Err(rejected("Non-finite elimination right-hand side").into());
                    }
                }
            }
        }
        super::progress::InitializationProfile::fill(fill_insertions);
        super::progress::factored(timing, n, reduced);
        let timing = super::progress::timer();
        let solution = self.back_substitute(&a, &b, blocks, rhs).await?;
        super::progress::substituted(timing, false);
        if let (Some(cache), Some(elimination)) = (cache, record) {
            let _ = cache.set(Factors { upper: a, elimination });
        } else if reusable {
            UPPER_ROWS.set(a);
        }
        Ok(solution)
    }

    async fn back_substitute(&self, a: &Matrix, b: &[f64], blocks: &[Vec<usize>], rhs: &[f64]) -> Result<Vec<f64>, super::SolveError> {
        let mut x = vec![0.0; rhs.len()];
        let mut block_norm = vec![0.0; rhs.len()];
        for block in blocks {
            for &row in block.iter().rev() {
                super::cooperative::checkpoint().await;
                let tail: f64 = a.rows[row]
                    .range(row + 1..)
                    .map(|(&col, &v)| v * x[col])
                    .sum();
                x[row] = (b[row] - tail) / a.rows[row][&row];
                if !x[row].is_finite() {
                    return Err(rejected("Non-finite linear solution").into());
                }
            }
            let norm = block
                .iter()
                .fold(0.0_f64, |norm, &row| norm.max(x[row].abs()));
            for &row in block {
                block_norm[row] = norm;
            }
        }
        self.check_solution(&x, &block_norm, rhs).await?;
        Ok(x)
    }

    async fn check_solution(&self, x: &[f64], block_norm: &[f64], rhs: &[f64]) -> Result<(), super::SolveError> {
        for (row, values) in self.rows.iter().enumerate() {
            super::cooperative::checkpoint().await;
            let mut product = 0.0;
            let mut magnitude = 0.0;
            let mut coefficient_norm = 0.0;
            for &(col, value) in &values.0 {
                let term = value * x[col];
                product += term;
                magnitude += term.abs();
                coefficient_norm += value.abs();
            }
            let scale = rhs[row].abs() + magnitude;
            let residual = (product - rhs[row]).abs();
            // Zero solution components need a normwise roundoff allowance. Newton subsequently
            // verifies residuals in physical units.
            // At subnormal magnitudes a representable solution coordinate has
            // fixed absolute spacing. Its rounding error is amplified by the
            // row norm even when eps * ||x|| underflows to zero. The products
            // and final subtraction can each round by a subnormal unit too.
            let unit = f64::from_bits(1);
            let coordinate_roundoff = (64.0 * f64::EPSILON * block_norm[row]).max(64.0 * unit);
            let roundoff = coordinate_roundoff * coefficient_norm + (values.0.len() + 1) as f64 * unit;
            if !scale.is_finite()
                || !residual.is_finite()
                || !roundoff.is_finite()
                || residual > 1e-10 * scale.max(f64::MIN_POSITIVE) + roundoff
            {
                return Err(rejected(&format!(
                    "Linear backward residual exceeded tolerance: row={row}, residual={residual:e}, scale={scale:e}"
                )).into());
            }
        }
        Ok(())
    }
}

impl Symbolic {
    pub(super) async fn affine_stage(
        &self,
        matrix: &Matrix,
        h: f64,
    ) -> Result<std::sync::Arc<PreparedMatrix>, super::SolveError> {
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

    pub(super) async fn stage_reduction(
        &self,
        fixed: &std::sync::Arc<Matrix>,
        changing: &[usize],
        step: f64,
    ) -> Result<Option<std::sync::Arc<reduction::Reduced>>, super::SolveError> {
        if changing.is_empty() || fixed.rows.len().saturating_sub(changing.len()) < 8 {
            return Ok(None);
        }
        let key = step.to_bits();
        if let Some((_, _, _, plan)) = self
            .stage_reductions
            .lock()
            .unwrap()
            .iter()
            .find(|(m, rows, h, _)| *h == key && rows == changing && (std::sync::Arc::ptr_eq(m, fixed) || m == fixed))
        {
            if plan.is_some() {
                super::progress::stage_cache_hit();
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
        let mut inverse = vec![0; 2*n];
        for (new, &old) in order.iter().enumerate() { inverse[old] = new; }
        let blocks = self.blocks.iter().map(|block| block.iter().flat_map(|&i| [2*i, 2*i+1]).collect()).collect();
        let pivots=self.pivots.iter().flat_map(|&(a,b)| [(a,b),(a+n,b+n)]).collect();
        let contacts=self.contacts.iter().flat_map(|&i| [i,i+n]).collect();
        let dynamic_cut = self.dynamic_cut.iter().flat_map(|&row| [row, n + row]).collect();
        Self { newton_factors: Default::default(), order, inverse, blocks, work: MAX_WORK, pivots, contacts, dynamic_cut, affine_stages:Default::default(), stage_reductions: Default::default(), matrices: Default::default() }
    }

    /// Each pair eliminates a degree-two node voltage and a redundant series current.
    pub(crate) fn plan_series(&mut self, nodes: usize, mappings: &[Vec<Option<usize>>], branches: &[super::dc::DcBranch]) {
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
                if let Some(row) = *row && row < nodes {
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
                if let Some(current) = edges.iter().flatten().find(|&&current| !used.contains(&current)) {
                    used.insert(*current);
                    self.pivots.push((node, *current));
                }
            }
        }
        if crate::topology::passive::enabled() {
            // A zero-volt source is an actual equipotential connection. At a
            // junction otherwise touched only by positive fixed resistances,
            // its own signed current is determined by the original KCL row.
            let fixed_currents: BTreeSet<_> = branches.iter().zip(mappings)
                .filter(|(branch, _)| branch.element.shunt_conductance().is_some())
                .filter_map(|(_, map)| map[2]).collect();
            for (branch, map) in branches.iter().zip(mappings) {
                if !matches!(branch.element, Element::DcVoltageSource { volts: 0.0 })
                    || map[0] == map[1] { continue; }
                let current = map[2].unwrap();
                if used.contains(&current) { continue; }
                if let Some(&node) = map[..2].iter().flatten().find(|&&node| {
                    incident[node].len() > 2 && incident[node].iter().all(|i|
                        i.is_some_and(|i| i == current || fixed_currents.contains(&i)))
                }) {
                    self.pivots.push((node, current));
                    used.insert(current);
                }
            }
            let (interior, _) = crate::topology::passive::tree_rows(nodes, mappings, branches, false);
            // First substitute fixed resistor currents. The remaining interior
            // node diagonals then belong to the conductance Laplacian.
            self.contacts.extend(self.order.iter().copied().filter(|&row| row < nodes && interior[row]));
        }
        if crate::topology::passive::linear_dynamic_enabled()
            && branches.iter().any(|b| b.element.is_nonlinear() && b.element.fixed_resistance_thermal_row().is_none()) {
            let (interior, currents) = crate::topology::passive::tree_rows(nodes, mappings, branches, true);
            self.dynamic_cut = currents;
            self.dynamic_cut.extend(self.order.iter().copied().filter(|&row| row < nodes && interior[row]));
        }
    }

    pub(super) fn prepared(&self, branches: &std::sync::Arc<Vec<super::dc::DcBranch>>, step: u64)
        -> Option<std::sync::Arc<PreparedMatrix>>
    {
        let owner = std::sync::Arc::downgrade(branches);
        self.matrices.lock().ok()?.iter().find(|entry| {
            entry.step == step && entry.branches.ptr_eq(&owner)
        }).map(|entry| entry.matrix.clone())
    }

    pub(super) async fn prepare(&self, branches: &std::sync::Arc<Vec<super::dc::DcBranch>>, step: u64, matrix: Matrix)
        -> Result<std::sync::Arc<PreparedMatrix>, super::SolveError>
    {
        let prepared = std::sync::Arc::new(PreparedMatrix::new(matrix, self).await?);
        if let Ok(mut entries) = self.matrices.lock() {
            if entries.len() >= 4 { entries.remove(0); }
            entries.push(CachedMatrix { branches: std::sync::Arc::downgrade(branches), step, matrix: prepared.clone() });
        }
        Ok(prepared)
    }
}

impl PreparedMatrix {
    pub(super) async fn new(matrix: Matrix, symbolic: &Symbolic) -> Result<Self, super::SolveError> {
        let original_entries = matrix.entries;
        let reduction = reduction::Reduced::compile(&matrix, symbolic).await?;
        let matrix = if reduction.is_some() { matrix } else { matrix.permute(symbolic).await? };
        Ok(Self { original_for_reduction: None, original_entries, reduction, matrix, factors: Default::default(), fallback: Default::default() })
    }
    /// Reuse the full factors for two right-hand sides at the same Jacobian. Fall back to
    /// condensation if pivoting or validation fails.
    pub(super) async fn newton_pair(original: Matrix, symbolic: &Symbolic) -> Result<Self, super::SolveError> {
        if original.rows.len() > BITSET_MAX_ROWS || (symbolic.pivots.is_empty() && symbolic.contacts.is_empty()) {
            return Self::new(original, symbolic).await;
        }
        let matrix = original.permute(symbolic).await?;
        Ok(Self {
            original_entries: original.entries,
            original_for_reduction: Some(original),
            reduction: None,
            matrix,
            factors: Default::default(),
            fallback: Default::default(),
        })
    }

    pub(super) async fn solve(&self, rhs: &[f64], symbolic: &Symbolic) -> Result<Vec<f64>, super::SolveError> {
        super::progress::matrix_size(rhs.len(), self.original_entries);
        if let Some(original) = &self.original_for_reduction {
            let result = self.matrix.solve_permuted(rhs, symbolic, Some(&self.factors)).await;
            if result.is_err()
                && let Some(reduced) = reduction::Reduced::compile(original, symbolic).await?
                && let Some(x) = reduced.solve(original, rhs, None).await? {
                return Ok(x);
            }
            return result;
        }
        if let Some(reduction) = &self.reduction {
            if let Some(x) = reduction.solve(&self.matrix, rhs, Some(&self.factors)).await? { return Ok(x); }
            if self.fallback.get().is_none() {
                let _ = self.fallback.set((self.matrix.permute(symbolic).await?, Default::default()));
            }
            let (matrix, factors) = self.fallback.get().expect("initialized full system");
            return matrix.solve_permuted(rhs, symbolic, Some(factors)).await;
        }
        self.matrix.solve_permuted(rhs, symbolic, Some(&self.factors)).await
    }
}

fn spend(work: &mut usize, amount: usize) -> Result<(), Diagnostic> {
    *work = work
        .checked_sub(amount)
        .ok_or_else(|| rejected("Sparse elimination work budget exhausted"))?;
    Ok(())
}
