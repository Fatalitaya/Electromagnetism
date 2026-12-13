//! Compact numeric storage for changing Newton rows. Structural zeros keep
//! their slots until compression into the factorizer's sorted sparse rows.
use crate::solver::{SolveError, experiment, permanent, sparse::Matrix};
use crate::topology::Coordinates;

pub(super) struct Pattern {
    offsets: Vec<usize>,
    columns: Vec<usize>,
}

impl Pattern {
    pub fn compile(layout: &Coordinates, changing: &[usize]) -> Self {
        let mut offsets = vec![0; layout.size + 1];
        for row in layout.assembly.iter().flatten() {
            if changing.binary_search(&row.global).is_ok() {
                for d in &row.derivatives {
                    offsets[row.global + 1] = offsets[row.global + 1].max(d.slot + 1);
                }
            }
        }
        for i in 0..layout.size {
            offsets[i + 1] += offsets[i];
        }
        let mut columns = vec![0; offsets[layout.size]];
        for row in layout.assembly.iter().flatten() {
            if offsets[row.global] != offsets[row.global + 1] {
                for d in &row.derivatives {
                    columns[offsets[row.global] + d.slot] = d.column;
                }
            }
        }
        Self { offsets, columns }
    }

    fn range(&self, row: usize) -> std::ops::Range<usize> {
        self.offsets[row]..self.offsets[row + 1]
    }

    pub fn bind(&self, matrix: &Matrix, changing: &[usize]) -> Option<Values<'_>> {
        let mut fixed = vec![0.0; self.columns.len()];
        for &row in changing {
            for &(column, value) in matrix.coefficients(row) {
                // Projected linear terms outside the branch layout use the generic path.
                let slot = self.columns[self.range(row)].binary_search(&column).ok()?;
                fixed[self.offsets[row] + slot] = value;
            }
        }
        Some(Values {
            pattern: self,
            numeric: Vec::new(),
            fixed,
        })
    }
}

pub(super) struct Values<'a> {
    pattern: &'a Pattern,
    numeric: Vec<f64>,
    fixed: Vec<f64>,
}

impl Values<'_> {
    pub fn reset(&mut self) {
        self.numeric.clone_from(&self.fixed);
    }

    pub fn stamp(
        &mut self,
        layout: &Coordinates,
        branch: usize,
        local: &[f64],
    ) -> Result<(), SolveError> {
        for row in &layout.assembly[branch] {
            let start = self.pattern.offsets[row.global];
            for d in &row.derivatives {
                let value = &mut self.numeric[start + d.slot];
                *value += local[d.local];
                if !value.is_finite() {
                    return Err(permanent("Non-finite Newton coefficient"));
                }
            }
        }
        Ok(())
    }

    pub fn write(&self, matrix: &mut Matrix, changing: &[usize]) -> Result<(), SolveError> {
        experiment::count(&experiment::STAMPS);
        for &row in changing {
            matrix.clear_row(row);
        }
        for &row in changing {
            for i in self.pattern.range(row) {
                matrix.append(row, self.pattern.columns[i], self.numeric[i])?;
            }
        }
        Ok(())
    }
}
