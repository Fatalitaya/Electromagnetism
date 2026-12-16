//! A bounded numeric workspace for medium Newton systems. Masks describe the live entries;
//! inactive numeric slots can keep their values across factorizations.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint, progress};
use std::time::Instant;

pub(super) const MAX_ROWS: usize = 1024;

pub(super) fn supported(n: usize, max_entries: usize) -> bool {
    (65..=MAX_ROWS).contains(&n) && n * n <= max_entries
}

// Large coupled stages touch a small fraction of the square workspace.
// Allocate 16 adjacent slots at a time. Row masks still decide which
// coefficients are live, so reused pages need no clearing between solves.
#[derive(Default)]
struct Values {
    slots: Vec<f64>,
    pages: Vec<u16>,
    used: usize,
}

impl Values {
    const WIDTH: usize = 16;

    fn reset(&mut self, n: usize, entries: usize) {
        let size = n * n;
        let count = size.div_ceil(Self::WIDTH);
        self.pages.clear();
        self.used = 0;
        if n > 256 && entries < 8 * n && count <= u16::MAX as usize {
            self.pages.resize(count, u16::MAX);
            // Near-diagonal circuit rows usually occupy only a few pages.
            self.slots
                .reserve((3 * n * Self::WIDTH).saturating_sub(self.slots.len()));
        } else if self.slots.len() < size {
            self.slots.resize(size, 0.);
        }
    }

    #[inline]
    fn read(&self, index: usize) -> f64 {
        if self.pages.is_empty() {
            return self.slots[index];
        }
        let page = self.pages[index / Self::WIDTH] as usize;
        self.slots[page * Self::WIDTH + index % Self::WIDTH]
    }

    #[inline]
    fn slot(&mut self, index: usize) -> &mut f64 {
        if self.pages.is_empty() {
            return &mut self.slots[index];
        }
        let page = &mut self.pages[index / Self::WIDTH];
        if *page == u16::MAX {
            *page = self.used as u16;
            self.used += 1;
            if self.used * Self::WIDTH > self.slots.len() {
                self.slots.resize(self.used * Self::WIDTH, 0.);
            }
        }
        &mut self.slots[*page as usize * Self::WIDTH + index % Self::WIDTH]
    }
}

#[derive(Default)]
struct Workspace {
    values: Values,
    // Each row and column occupies ceil(n / 64) consecutive words.
    rows: Vec<u64>,
    columns: Vec<u64>,
    order: Vec<usize>,
    tail: Vec<(usize, f64)>,
}

thread_local! {
    static WORK: std::cell::Cell<Workspace> = std::cell::Cell::default();
}

#[inline]
fn indices(mask: &[u64], start: usize) -> impl Iterator<Item = usize> + '_ {
    let mut word = start / 64;
    let mut bits = mask.get(word).copied().unwrap_or(0) & (u64::MAX << (start % 64));
    std::iter::from_fn(move || {
        while bits == 0 {
            word += 1;
            bits = *mask.get(word)?;
        }
        let index = word * 64 + bits.trailing_zeros() as usize;
        bits &= bits - 1;
        Some(index)
    })
}

pub(super) async fn solve(
    matrix: &Matrix,
    rhs: &[f64],
    blocks: &[Vec<usize>],
    mut work: usize,
    timing: Option<Instant>,
    reduced: bool,
    cache: Option<&FactorCache>,
    permutation: Option<&Symbolic>,
) -> Result<Vec<f64>, SolveError> {
    let n = rhs.len();
    let words = n.div_ceil(64);
    let mut scratch = WORK.take();
    scratch.values.reset(n, matrix.entries);
    scratch.rows.clear();
    scratch.rows.resize(n * words, 0);
    scratch.columns.clear();
    scratch.columns.resize(n * words, 0);
    scratch.order.clear();
    scratch.order.extend(0..n);
    let Workspace {
        values,
        rows,
        columns,
        order,
        tail,
    } = &mut scratch;
    // With n? <= MAX_ENTRIES, at most n swaps and n(n-1)/2
    // subtractions fit the existing factor-storage budget.
    let mut record = if cache.is_some() {
        let mut upper = UPPER_ROWS.take();
        upper.reset(n)?;
        Some(Factors {
            upper,
            elimination: Elimination {
                scales: Vec::with_capacity(n),
                operations: Vec::with_capacity(matrix.entries),
            },
        })
    } else {
        None
    };
    // For a one-use Newton matrix, scatter directly into elimination
    // order. Bit masks enumerate columns in order without sorting a copy.
    debug_assert!(permutation.is_none() || cache.is_none());
    let mut b = Vec::with_capacity(n);
    for i in 0..n {
        let source = permutation.map_or(i, |p| p.order[i]);
        let row = &matrix.rows[source];
        if i % 16 == 0 || row.0.len() > 128 {
            checkpoint().await;
        }
        let scale = row.values().fold(0.0_f64, |s, v| s.max(v.abs()));
        if scale == 0.0 {
            return Err(rejected("Singular system: empty equation").into());
        }
        let scale = crate::solver::Divisor::new(scale);
        for &(column, value) in &row.0 {
            let j = permutation.map_or(column, |p| p.inverse[column]);
            *values.slot(i * n + j) = scale.divide(value);
            rows[i * words + j / 64] |= 1 << (j % 64);
            columns[j * words + i / 64] |= 1 << (i % 64);
        }
        if let Some(f) = &mut record {
            f.elimination.scales.push(scale);
        }
        b.push(scale.divide(rhs[source]));
        if !b[i].is_finite() {
            return Err(rejected("Non-finite equilibrated right-hand side").into());
        }
    }
    let mut fill = 0;
    for block in blocks {
        for &col in block {
            if col % 16 == 0 {
                checkpoint().await;
            }
            let candidates = &columns[col * words..(col + 1) * words];
            let mut peak = 0.0;
            let mut pivot = None;
            for row in indices(candidates, col) {
                spend(&mut work, 1).map_err(SolveError::Permanent)?;
                let value = values.read(order[row] * n + col);
                if value.abs() >= peak {
                    peak = value.abs();
                    pivot = Some(row);
                }
            }
            let pivot = pivot.ok_or_else(|| rejected("Singular system: empty pivot column"))?;
            if peak <= 64.0 * f64::EPSILON {
                return Err(rejected(
                    "Singular or ill-conditioned system: dependent branch constraints",
                )
                .into());
            }
            if pivot != col {
                // Only the uneliminated position needs updating, and
                // columns shared by both rows keep their membership.
                for word in col / 64..words {
                    let mut changed =
                        rows[order[pivot] * words + word] ^ rows[order[col] * words + word];
                    while changed != 0 {
                        let j = word * 64 + changed.trailing_zeros() as usize;
                        columns[j * words + pivot / 64] ^= 1 << (pivot % 64);
                        changed &= changed - 1;
                    }
                }
                order.swap(col, pivot);
                if let Some(f) = &mut record {
                    f.elimination
                        .operations
                        .push(RowOperation::Swap(col, pivot));
                }
                b.swap(col, pivot);
            }
            let pivot_row = order[col];
            let pivot_divisor = crate::solver::Divisor::new(values.read(pivot_row * n + col));
            tail.clear();
            tail.extend(
                indices(&rows[pivot_row * words..(pivot_row + 1) * words], col + 1)
                    .map(|j| (j, values.read(pivot_row * n + j))),
            );
            if let Some(f) = &mut record {
                let upper = &mut f.upper.rows[col].0;
                upper.reserve_exact(tail.len() + 1);
                upper.push((col, values.read(pivot_row * n + col)));
                upper.extend_from_slice(tail);
                f.upper.entries += upper.len();
            }
            // Only columns strictly to the right of this pivot can change.
            let (prefix, trailing) = columns.split_at_mut((col + 1) * words);
            let mask = &prefix[col * words..];
            for (index, row) in indices(mask, col + 1).enumerate() {
                if index % 16 == 15 || tail.len() > 128 {
                    checkpoint().await;
                }
                let physical = order[row];
                rows[physical * words + col / 64] &= !(1 << (col % 64));
                let factor = pivot_divisor.divide(values.read(physical * n + col));
                if factor == 0.0 {
                    continue;
                }
                spend(&mut work, tail.len() + 1).map_err(SolveError::Permanent)?;
                for &(j, v) in tail.iter() {
                    let bit = 1_u64 << (j % 64);
                    let exists = rows[physical * words + j / 64] & bit != 0;
                    let slot = values.slot(physical * n + j);
                    let delta = -factor * v;
                    if delta == 0.0 {
                        continue;
                    }
                    *slot = if exists { *slot + delta } else { delta };
                    if !slot.is_finite() {
                        return Err(rejected("Non-finite sparse coefficient sum").into());
                    }
                    if !exists {
                        rows[physical * words + j / 64] |= bit;
                        trailing[(j - col - 1) * words + row / 64] |= 1 << (row % 64);
                        fill += 1;
                    } else if *slot == 0.0 {
                        rows[physical * words + j / 64] &= !bit;
                        trailing[(j - col - 1) * words + row / 64] &= !(1 << (row % 64));
                    }
                }
                if let Some(f) = &mut record {
                    f.elimination.operations.push(RowOperation::Subtract {
                        row,
                        pivot: col,
                        factor,
                    });
                }
                b[row] -= factor * b[col];
                if !b[row].is_finite() {
                    return Err(rejected("Non-finite elimination right-hand side").into());
                }
            }
        }
    }
    progress::InitializationProfile::fill(fill);
    progress::factored(timing, n, reduced);
    let timing = progress::timer();
    let mut x = vec![0.0; n];
    let mut norms = vec![0.0; n];
    for block in blocks {
        let mut norm = 0.0_f64;
        for &i in block.iter().rev() {
            if i % 16 == 0 {
                checkpoint().await;
            }
            let row = order[i];
            let sum: f64 = if let Some(f) = &record {
                f.upper.rows[i].0[1..].iter().map(|&(j, v)| v * x[j]).sum()
            } else {
                indices(&rows[row * words..(row + 1) * words], i + 1)
                    .map(|j| values.read(row * n + j) * x[j])
                    .sum()
            };
            x[i] = (b[i] - sum) / values.read(row * n + i);
            if !x[i].is_finite() {
                return Err(rejected("Non-finite linear solution").into());
            }
            norm = norm.max(x[i].abs());
        }
        for &i in block {
            norms[permutation.map_or(i, |p| p.order[i])] = norm;
        }
    }
    WORK.set(scratch);
    if let Some(p) = permutation {
        // Restore physical coordinates before checking the original equations.
        for (i, &source) in p.order.iter().enumerate() {
            b[source] = x[i];
        }
        x = b;
    }
    matrix.check_solution(&x, &norms, rhs).await?;
    if let (Some(cache), Some(factors)) = (cache, record) {
        let _ = cache.set(factors);
    }
    progress::substituted(timing, false);
    Ok(x)
}
