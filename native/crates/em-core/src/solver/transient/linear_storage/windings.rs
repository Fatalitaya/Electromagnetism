//! Verify the original branch equations after lifting both winding stages.
//! All electrical stamps are constant during a prescribed-speed interval.
use super::*;

pub(super) struct Equations {
    rows: Vec<Vec<(usize, f64)>>,
    tolerances: Vec<f64>,
    sources: Vec<(usize, usize)>,
    coils: Vec<(usize, [usize; 2])>,
    thermal: Vec<(usize, usize, usize, f64, f64)>,
}

impl Equations {
    pub(super) fn compile(c: &TransientCircuit) -> Result<Self, SolveError> {
        let mut result = Self {
            rows: vec![Vec::new(); c.layout.size],
            tolerances: vec![0.0; c.layout.size],
            sources: Vec::new(),
            coils: Vec::new(),
            thermal: Vec::new(),
        };
        for (i, (b, map)) in c.branches.iter().zip(&c.layout.mappings).enumerate() {
            let e = b.element.evaluate(&vec![0.0; map.len()], 0.0)?;
            for (r, &row) in map.iter().enumerate() {
                let Some(row) = row else {
                    continue;
                };
                result.tolerances[row] =
                    crate::solver::newton::residual_tolerance(&e.residual_units[r]);
                for (j, &col) in map.iter().enumerate() {
                    let g = e.residual_jacobian[r * map.len() + j];
                    if let Some(col) = col
                        && g != 0.0
                    {
                        result.rows[row].push((col, g));
                    }
                }
            }
            match b.element {
                Element::Windings(_) => result.coils.push((i, [map[2].unwrap(), map[4].unwrap()])),
                Element::ThermalResistor(m) => result.thermal.push((
                    i,
                    map[2].unwrap(),
                    map[3].unwrap(),
                    m.ambient_ohms,
                    m.heat_capacity_joules_per_kelvin,
                )),
                Element::SineVoltageSource { .. }
                | Element::DcVoltageSource { .. }
                | Element::AcShaft { .. }
                | Element::ShaftBoundary { .. } => result.sources.push((i, map[2].unwrap())),
                _ => {}
            }
        }
        Ok(result)
    }

    pub(super) fn balanced(
        &self,
        full: &[f64],
        h: f64,
        volts: &[[f64; 2]],
        heat: &[[f64; 2]],
        flux: &[[[f64; 2]; 2]],
        forcing: Option<&[[[f64; 2]; 2]]>,
    ) -> bool {
        let mut residual = vec![0.0; self.rows.len()];
        for (s, stage) in full.chunks_exact(self.rows.len()).enumerate() {
            for (value, terms) in residual.iter_mut().zip(&self.rows) {
                *value = terms.iter().map(|&(col, g)| g * stage[col]).sum();
            }
            for &(i, row) in &self.sources {
                residual[row] -= volts[i][s];
            }
            let weights = radau::INVERSE[s];
            for &(i, rows) in &self.coils {
                for (w, row) in rows.into_iter().enumerate() {
                    residual[row] += (weights[0] * flux[i][0][w] + weights[1] * flux[i][1][w]) / h;
                    if let Some(forcing) = forcing {
                        residual[row] += forcing[i][s][w];
                    }
                }
            }
            for &(i, current, row, ohms, capacity) in &self.thermal {
                residual[row] -= ohms * stage[current] * stage[current];
                residual[row] += capacity * (weights[0] * heat[i][0] + weights[1] * heat[i][1]) / h;
            }
            if !residual
                .iter()
                .zip(&self.tolerances)
                .all(|(v, t)| v.is_finite() && v.abs() <= *t)
            {
                return false;
            }
        }
        true
    }
}
