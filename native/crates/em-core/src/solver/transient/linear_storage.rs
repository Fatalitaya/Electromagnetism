//! Fixed linear DAE Gx + Qx' = b(t). Cache the two-stage factors by interval length.
//! Assemble each right-hand side from accepted storage and the source voltage at its stage.
use super::*;
use crate::solver::{
    SolveError,
    coefficients::{Cache, Key},
    cooperative::checkpoint,
    sparse::{Matrix, PreparedMatrix, Symbolic},
};
use std::sync::{Arc, Mutex};

mod parallel;
pub(super) mod tr_bdf2;
mod windings;

/// Original Jacobian entries of Gx + Qx' = b in the selected circuit coordinates.
/// Callers project special series and winding equations before visiting their stamps.
pub(super) fn descriptor_entries<'a>(
    coordinates: &'a crate::topology::Coordinates,
    branch: usize,
    evaluation: &'a crate::model::Evaluation,
) -> impl Iterator<Item = (usize, usize, f64, f64)> + 'a {
    coordinates.assembly[branch].iter().flat_map(move |row| {
        row.derivatives.iter().filter_map(move |derivative| {
            let g = evaluation.residual_jacobian[derivative.local];
            let q = evaluation.charge_jacobian[derivative.local];
            (g != 0.0 || q != 0.0).then_some((row.global, derivative.column, g, q))
        })
    })
}

const BUTCHER: [[f64; 2]; 2] = [[5.0 / 12.0, -1.0 / 12.0], [0.75, 0.25]];

// Compile each possible coefficient into its row and column once. Multiple
// devices contributing to one slot retain their original addition order.
struct StageTerm {
    row: usize,
    col: usize,
    static_term: f64,
    storage_term: f64,
    series_capacitor: f64,
}

fn compile_stages(
    size: usize,
    stamps: Vec<(usize, usize, f64, f64)>,
    inverse_farads: Vec<(usize, f64)>,
) -> Vec<StageTerm> {
    let mut terms = Vec::new();
    for (r, c, g, q) in stamps {
        for (s, weights) in super::radau::INVERSE.iter().enumerate() {
            for (j, &weight) in weights.iter().enumerate() {
                let static_term = if s == j { g } else { 0.0 };
                if static_term != 0.0 || q != 0.0 {
                    terms.push(StageTerm {
                        row: s * size + r,
                        col: j * size + c,
                        static_term,
                        storage_term: weight * q,
                        series_capacitor: 0.0,
                    });
                }
            }
        }
    }
    for (row, reciprocal) in inverse_farads {
        for (s, weights) in BUTCHER.iter().enumerate() {
            for (j, &weight) in weights.iter().enumerate() {
                terms.push(StageTerm {
                    row: s * size + row,
                    col: j * size + row,
                    static_term: 0.0,
                    storage_term: 0.0,
                    series_capacitor: -weight * reciprocal,
                });
            }
        }
    }
    terms.sort_by_key(|term| (term.row, term.col));
    terms
}

pub(crate) struct Plan {
    pub(super) relay_mode: bool,
    stage_terms: Vec<StageTerm>,
    static_terms: Vec<(usize, usize, f64)>,
    storage_terms: Vec<(usize, usize, f64)>,
    size: usize,
    parallel: Option<parallel::ParallelStorage>,
    symbolic: Symbolic,
    winding_equations: Option<windings::Equations>,
    source_rows: Vec<(usize, usize, f64)>,
    segment_currents: Vec<Option<usize>>,
    windows: Mutex<Vec<(u64, Arc<PreparedMatrix>)>>,
    tr_bdf2: Option<tr_bdf2::Factors>,
}

impl TransientCircuit {
    pub(super) async fn linear_storage_plan(&self) -> Result<Option<&Arc<Plan>>, SolveError> {
        if let Some(plan) = self.linear_plan.get() {
            return Ok(plan.as_ref());
        }
        let plan = self.prepared_linear_storage().await?;
        self.linear_plan.activate();
        Ok(plan)
    }

    pub(super) async fn prepared_linear_storage(&self) -> Result<Option<&Arc<Plan>>, SolveError> {
        if let Some(plan) = self.linear_plan.prepared() {
            return Ok(plan.as_ref());
        }
        let ports = self
            .layout
            .series
            .as_ref()
            .filter(|p| p.reduces_linear_stages());
        let coordinates = ports.map_or(&self.layout.coordinates, |p| &p.coordinates);
        let winding_network = ((!super::reference_replay() && self.single_transformer())
            || self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::FieldShaft { .. })))
            && !self.branches.iter().any(|b| {
                matches!(
                    b.element,
                    Element::Capacitor { .. } | Element::Inductor { .. }
                )
            });
        let shunts = ports
            .filter(|_| winding_network)
            .map_or(&[][..], |p| p.shunts.as_slice());
        let size = coordinates.size + shunts.len();
        let max_size = if winding_network {
            crate::solver::sparse::BITSET_MAX_ROWS / 2
        } else {
            128
        };
        // A relay has a linear contact law between acknowledged events. Its
        // active bit is part of the existing numerical plan key. Localization
        // and the storage transfer on acknowledgement use the ordinary path.
        static RELAYS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let relay_mode = !winding_network
            && *RELAYS.get_or_init(|| std::env::var("EM_COMPILED_RELAY").as_deref() == Ok("1"))
            && self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Relay { .. }));
        let supported = size <= max_size
            && self.branches.iter().all(|b| {
                matches!(
                    b.element,
                    Element::Resistor { .. }
                        | Element::DcVoltageSource { .. } | Element::SineVoltageSource { .. }
                        | Element::AcShaft { .. } | Element::ShaftBoundary { .. }
                        | Element::FieldShaft { .. }
                        | Element::Capacitor { .. }
                        | Element::Inductor { .. }
                        | Element::Windings(_)
                        | Element::IdealTransformer { .. }
                        | Element::Meter { .. }
                ) || (relay_mode && matches!(b.element, Element::Relay { .. }))
                    || (ports.is_some() && matches!(b.element, Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0))
            })
            && self.branches.iter().any(|b| {
                matches!(
                    b.element,
                    Element::Inductor { .. } | Element::Windings(_) | Element::Capacitor { .. }
                )
            });
        let plan = if supported {
            static CACHE: Cache<Plan> = Cache::new();
            let key = Key::matrix(&self.branches, &self.layout);
            Some(if let Some(plan) = CACHE.get(&key) {
                plan
            } else {
                super::record_plan_build();
                let mut source_rows = Vec::new();
                let mut segment_currents = vec![None; self.branches.len()];
                let mut inverse_farads = Vec::new();
                let mut stamps = Vec::new();
                let parallel = parallel::ParallelStorage::compile(self, coordinates);
                for (i, (b, map)) in self.branches.iter().zip(&coordinates.mappings).enumerate() {
                    checkpoint().await;
                    if map.is_empty() {
                        continue;
                    }
                    if let Some((ports, j)) = ports.and_then(|p| p.path_for[i].map(|j| (p, j))) {
                        let path = &ports.paths[j];
                        let current = map[2].unwrap();
                        for (node, sign) in map[..2].iter().zip([1.0, -1.0]) {
                            if let Some(node) = *node {
                                stamps.push((node, current, sign, 0.0));
                                stamps.push((current, node, sign, 0.0));
                            }
                        }
                        let (mut ohms, mut henries, mut reciprocal) = (0.0, 0.0, 0.0);
                        for segment in &path.segments {
                            segment_currents[segment.branch] = Some(current);
                            match self.branches[segment.branch].element {
                                Element::Resistor { ohms: r } => ohms += r,
                                Element::ThermalResistor(m) => ohms += m.ambient_ohms,
                                Element::Inductor { henries: l } => henries += l,
                                Element::Capacitor { farads } => reciprocal += 1.0 / farads,
                                Element::DcVoltageSource { .. }
                                | Element::SineVoltageSource { .. }
                                | Element::AcShaft { .. }
                                | Element::ShaftBoundary { .. } => {
                                    source_rows.push((current, segment.branch, segment.sign));
                                }
                                _ => unreachable!("linear storage admission"),
                            }
                        }
                        stamps.push((current, current, -ohms, -henries));
                        if reciprocal != 0.0 {
                            inverse_farads.push((current, reciprocal));
                        }
                        continue;
                    }
                    if let Element::Resistor { ohms } = b.element
                        && map[2].is_none()
                    {
                        if !winding_network {
                            let siemens = ports
                                .and_then(|p| p.parallel_conductance(i, &self.branches))
                                .unwrap_or_else(|| ohms.recip());
                            if !siemens.is_finite() {
                                return Ok(None);
                            }
                            for (r, row_sign) in map[..2].iter().zip([1.0, -1.0]) {
                                for (c, col_sign) in map[..2].iter().zip([1.0, -1.0]) {
                                    if let (Some(r), Some(c)) = (r, c) {
                                        stamps.push((*r, *c, row_sign * col_sign * siemens, 0.0));
                                    }
                                }
                            }
                            continue;
                        }
                        // Retain the shunt current in the stage equations. Recovering it
                        // as a difference of nearby rail potentials amplifies roundoff by 1/R.
                        let current = coordinates.size + shunts.binary_search(&i).unwrap();
                        for (&node, sign) in map[..2].iter().zip([1.0, -1.0]) {
                            if let Some(row) = node {
                                stamps.push((row, current, sign, 0.0));
                                stamps.push((current, row, sign, 0.0));
                            }
                        }
                        stamps.push((current, current, -ohms, 0.0));
                        continue;
                    }
                    let element = if let Some(groups) = &parallel {
                        let Some(element) = groups.stamp_element(i, &b.element) else {
                            continue;
                        };
                        element
                    } else {
                        &b.element
                    };
                    let mut e = element.evaluate(&vec![0.0; map.len()], 0.0)?;
                    if let Some(p) = ports {
                        p.project(i, &mut e);
                    }
                    if matches!(
                        b.element,
                        Element::DcVoltageSource { .. }
                            | Element::SineVoltageSource { .. }
                            | Element::AcShaft { .. }
                            | Element::ShaftBoundary { .. }
                    ) && let Some(row) = map[2]
                    {
                        source_rows.push((row, i, 1.0));
                    }
                    stamps.extend(descriptor_entries(coordinates, i, &e));
                }
                let static_terms = stamps
                    .iter()
                    .filter(|term| term.2 != 0.0)
                    .map(|&(row, col, g, _)| (row, col, g))
                    .collect();
                let storage_terms = stamps
                    .iter()
                    .filter(|term| term.3 != 0.0)
                    .map(|&(row, col, _, q)| (row, col, q))
                    .collect();
                let factor_size = parallel.as_ref().map_or(size, |groups| {
                    groups.pack_terms(&mut stamps, &mut inverse_farads);
                    groups.size()
                });
                let stage_terms = compile_stages(factor_size, stamps, inverse_farads);
                let mut pattern = Matrix::new(2 * factor_size)?;
                for slot in stage_terms.chunk_by(|a, b| a.row == b.row && a.col == b.col) {
                    pattern.append(slot[0].row, slot[0].col, 1.0)?;
                }
                let winding_equations = if winding_network {
                    Some(windings::Equations::compile(self)?)
                } else {
                    None
                };
                CACHE.publish(
                    key,
                    Plan {
                        relay_mode,
                        storage_terms,
                        static_terms,
                        stage_terms,
                        tr_bdf2: tr_bdf2::Factors::compile(self),
                        size,
                        parallel,
                        symbolic: pattern.analyze()?,
                        winding_equations,
                        source_rows,
                        segment_currents,
                        windows: Default::default(),
                    },
                )
            })
        } else {
            None
        };
        Ok(self.linear_plan.publish(plan).as_ref())
    }
}

impl Plan {
    pub(super) fn supports_winding_forcing(&self) -> bool {
        self.winding_equations.is_some()
    }
    pub(super) fn has_parallel_storage(&self) -> bool {
        self.parallel.is_some()
    }

    async fn transition(&self, h: f64) -> Result<Arc<PreparedMatrix>, SolveError> {
        let key = h.to_bits();
        let lookup = |windows: &Vec<(u64, Arc<PreparedMatrix>)>| {
            windows
                .iter()
                .find(|entry| entry.0 == key)
                .map(|entry| entry.1.clone())
        };
        if let Some(hit) = lookup(&self.windows.lock().unwrap()) {
            return Ok(hit);
        }
        let n = self
            .parallel
            .as_ref()
            .map_or(self.size, |groups| groups.size());
        let mut matrix = Matrix::new(2 * n)?;
        for slot in self
            .stage_terms
            .chunk_by(|a, b| a.row == b.row && a.col == b.col)
        {
            checkpoint().await;
            let coefficient = slot
                .iter()
                .map(|term| term.static_term + term.storage_term / h + term.series_capacitor * h)
                .sum();
            matrix.append(slot[0].row, slot[0].col, coefficient)?;
        }
        let matrix = PreparedMatrix::new(matrix, &self.symbolic).await?;
        let mut windows = self.windows.lock().unwrap();
        if let Some(hit) = lookup(&windows) {
            return Ok(hit);
        }
        if windows.len() >= 4 {
            windows.remove(0);
        }
        let transition = Arc::new(matrix);
        windows.push((key, transition.clone()));
        Ok(transition)
    }

    pub(super) async fn stages(
        &self,
        c: &TransientCircuit,
        seed: &AcceptedState,
        h: f64,
        phases: &[Phases; 2],
        forcing: Option<&[[[f64; 2]; 2]]>,
    ) -> Result<(Vec<f64>, Option<bool>), SolveError> {
        let n = self.size;
        let mut initial = vec![0.0; n];
        let ports = c
            .layout
            .series
            .as_ref()
            .filter(|p| p.reduces_linear_stages());
        let coordinates = ports.map_or(&c.layout.coordinates, |p| &p.coordinates);
        let mut rhs = vec![0.0; 2 * n];
        let mut source_volts = Vec::new();
        if (ports.is_some() || self.supports_winding_forcing()) && !self.source_rows.is_empty() {
            source_volts.resize(c.branches.len(), [0.0; 2]);
        }
        for &(row, i, sign) in &self.source_rows {
            let branch = &c.branches[i];
            for (stage, clocks) in phases.iter().enumerate() {
                let volts = match branch.element {
                    Element::DcVoltageSource { volts } => volts,
                    Element::ShaftBoundary {
                        newton_metres_per_ampere,
                        radians_per_second,
                    } => newton_metres_per_ampere * radians_per_second,
                    ref model => {
                        let phase = clocks
                            .get(&branch.clock_id())
                            .ok_or_else(|| rejected("Missing source clock"))?;
                        model
                            .source_voltage(*phase)
                            .ok_or_else(|| rejected("Invalid linear stage source"))?
                    }
                };
                rhs[stage * n + row] += sign * volts;
                if !source_volts.is_empty() {
                    source_volts[i][stage] = volts;
                }
            }
        }
        for (i, (map, point)) in coordinates
            .mappings
            .iter()
            .zip(&seed.operating_point.branches)
            .enumerate()
        {
            if let Some(forcing) = forcing
                && matches!(c.branches[i].element, Element::Windings(_))
            {
                for s in 0..2 {
                    for (winding, local) in [2, 4].into_iter().enumerate() {
                        rhs[s * n + map[local].unwrap()] -= forcing[i][s][winding];
                    }
                }
            }
            if let Some((p, j)) = ports.and_then(|p| p.path_for[i].map(|j| (p, j))) {
                let path = &p.paths[j];
                let r = map[2].unwrap();
                // Use each accepted inductor current independently. KCL need only
                // hold at the new stages following a change of topology.
                for seg in &path.segments {
                    let old = &seed.operating_point.branches[seg.branch];
                    for (s, weights) in super::radau::INVERSE.iter().enumerate() {
                        rhs[s * n + r] += seg.sign
                            * match c.branches[seg.branch].element {
                                Element::Inductor { henries } => {
                                    -weights.iter().sum::<f64>() * henries * old.current / h
                                }
                                Element::Capacitor { .. } => old.voltage,
                                _ => 0.0,
                            };
                    }
                }
            }
            // A projected sense current can have the opposite orientation to its
            // winding current. Read accepted history from original coordinates.
            for (&row, &value) in c.layout.mappings[i].iter().zip(&point.local_values) {
                if let Some(full) = row {
                    let compact = ports.map_or(Some(full), |p| p.rows[full]);
                    if let Some(r) = compact
                        && ports.is_none_or(|p| p.kept[r] == full)
                    {
                        initial[r] = value;
                    }
                }
            }
        }
        if let Some(groups) = &self.parallel {
            groups.initial(seed, &mut initial)?;
        }
        if self.supports_winding_forcing() {
            if let Some(ports) = ports {
                for (j, &i) in ports.shunts.iter().enumerate() {
                    initial[coordinates.size + j] = seed.operating_point.branches[i].current;
                }
            }
            // Solve for stage increments. Q*x_old / h would swamp a small
            // winding voltage when an edited network requires a very short step.
            let mut applied = vec![0.0; n];
            for &(r, col, g) in &self.static_terms {
                applied[r] += g * initial[col];
            }
            for stage in rhs.chunks_exact_mut(n) {
                for (b, gx) in stage.iter_mut().zip(&applied) {
                    *b -= gx;
                }
            }
        } else {
            let mut charge = vec![0.0; n];
            for &(r, col, q) in &self.storage_terms {
                charge[r] += q * initial[col];
            }
            for (stage, weights) in super::radau::INVERSE.iter().enumerate() {
                for (r, q) in charge.iter().enumerate() {
                    rhs[stage * n + r] += weights.iter().sum::<f64>() * q / h;
                }
            }
        }
        let transition = self.transition(h).await?;
        let mut x = if let Some(groups) = &self.parallel {
            let packed = transition
                .solve(&groups.pack_rhs(&rhs, n), &self.symbolic)
                .await?;
            groups.recover(&packed, seed, &initial)?
        } else {
            transition.solve(&rhs, &self.symbolic).await?
        };
        let mut flux = Vec::new();
        if self.supports_winding_forcing() {
            flux.resize(c.branches.len(), [[0.0; 2]; 2]);
            for (i, branch) in c.branches.iter().enumerate() {
                if let Element::Windings(m) = branch.element {
                    let map = &coordinates.mappings[i];
                    for (s, stage) in x.chunks_exact(n).enumerate() {
                        let (a, b) = m.fluxes(stage[map[2].unwrap()], stage[map[4].unwrap()]);
                        flux[i][s] = [-a, -b];
                    }
                }
            }
            for stage in x.chunks_exact_mut(n) {
                for (value, old) in stage.iter_mut().zip(&initial) {
                    *value += old;
                }
            }
        }
        let Some(ports) = ports else {
            let verified = self
                .winding_equations
                .as_ref()
                .map(|equations| equations.balanced(&x, h, &source_volts, &[], &flux, forcing));
            return Ok((x, verified));
        };
        let mut full = Vec::with_capacity(c.layout.size * 2);
        for s in 0..2 {
            let stage = &x[s * n..(s + 1) * n];
            let mut recovered = ports
                .recover(stage, &c.layout.mappings, |segment, amps| {
                    let i = segment.branch;
                    let old = &seed.operating_point.branches[i];
                    match c.branches[i].element {
                        Element::Resistor { ohms } => ohms * amps,
                        Element::ThermalResistor(m) => m.ambient_ohms * amps,
                        Element::DcVoltageSource { .. }
                        | Element::SineVoltageSource { .. }
                        | Element::AcShaft { .. }
                        | Element::ShaftBoundary { .. } => source_volts[i][s],
                        ref element => {
                            let r = self.segment_currents[i].expect("series current row");
                            let currents = [segment.sign * x[r], segment.sign * x[n + r]];
                            match *element {
                                Element::Inductor { henries } => {
                                    henries
                                        * super::radau::INVERSE[s]
                                            .iter()
                                            .zip(currents)
                                            .map(|(w, a)| w * (a - old.current))
                                            .sum::<f64>()
                                        / h
                                }
                                Element::Capacitor { farads } => {
                                    old.voltage
                                        + h * BUTCHER[s]
                                            .iter()
                                            .zip(currents)
                                            .map(|(w, a)| w * a)
                                            .sum::<f64>()
                                            / farads
                                }
                                _ => unreachable!("linear storage admission"),
                            }
                        }
                    }
                })
                .await
                .ok_or_else(|| rejected("Series voltage recovery lost precision"))?;
            if self.supports_winding_forcing() {
                for (j, &i) in ports.shunts.iter().enumerate() {
                    recovered[c.layout.mappings[i][2].unwrap()] = stage[coordinates.size + j];
                }
            } else {
                ports.restore_shunts(&c.layout.mappings, &mut recovered, |i, volts| {
                    let Element::Resistor { ohms } = c.branches[i].element else {
                        unreachable!("linear storage shunts are resistors")
                    };
                    volts / ohms
                });
            }
            if !ports.parallel_balanced(&c.branches, &c.layout.mappings, &recovered) {
                return Err(rejected(
                    "Parallel resistor recovery failed its branch or port equation",
                )
                .into());
            }
            full.extend(recovered);
        }
        let mut heat = Vec::new();
        if !ports.thermal.is_empty() && self.supports_winding_forcing() {
            heat.resize(c.branches.len(), [0.0; 2]);
            c.recover_stage_heat_into(seed, h, &mut full, |i, rise| heat[i] = rise)?;
        } else if !ports.thermal.is_empty() {
            c.recover_stage_heat(seed, h, &mut full)?;
        }
        let verified = self
            .winding_equations
            .as_ref()
            .map(|equations| equations.balanced(&full, h, &source_volts, &heat, &flux, forcing));
        Ok((full, verified))
    }
}
