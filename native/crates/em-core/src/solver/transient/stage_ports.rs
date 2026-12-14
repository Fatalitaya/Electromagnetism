//! Two-stage driving-point impedance at rectifier terminals. A parallel
//! conductance makes the passive solve well defined on a floating DC bus.
//! Subtract its current in the port law to recover the original equations.
use super::*;
use crate::solver::{
    SolveError,
    cooperative::checkpoint,
    linear::{self, PortValues},
    sparse::{Matrix, PortPredictor, PreparedMatrix},
};
use std::sync::{Arc, Mutex};

const SHUNT_SIEMENS: f64 = 0.001;

// Retain the regular phase step and the shorter intervals at both
// commutations. Bound the extra storage to small bridge systems.
impl TransientCircuit {
    pub(super) fn stage_cache_capacity(&self) -> usize {
        match self.layout.size {
            0..=96 => 16,
            // Winding-fed bridges revisit several step lengths with different
            // conducting pairs. Keep those responses across commutations.
            97..=192 if self.layout.game_observations.magnetic_bridge => 24,
            97..=192 => 8,
            _ => 4,
        }
    }
}
type Pins = [Option<usize>; 2];
struct Entry {
    fixed: Arc<Matrix>,
    branches: Arc<Vec<DcBranch>>,
    port_branches: Vec<usize>,
    step_seconds: f64,
    constraints: Vec<crate::solver::newton::InitialVoltageRow>,
    response: Arc<Response>,
}

#[derive(Default)]
pub(crate) struct Cache(Mutex<Vec<Entry>>);

struct Response {
    // The surrounding cache keys the passive operator by topology, ordered
    // conducting ports, constraints and step length. Only reuse a tangent
    // inside that operator and always certify the nonlinear port law again.
    tangent: Mutex<Option<Arc<linear::PortSystem>>>,
    factors: PortPredictor,
    impedance: Vec<f64>,
    // Full response to a unit withdrawal at each port. Reuse the same
    // passive solutions to reconstruct both stages after port Newton.
    columns: Vec<Vec<f64>>,
}

// Current, own derivative, coupled column, coupled derivative.
type LawValue = (f64, f64, usize, f64);

#[derive(Default)]
pub(super) struct PortWorkspace {
    initial: Vec<LawValue>,
    laws: Vec<LawValue>,
    recovered: Vec<LawValue>,
}

/// Linearize the same port laws for a correction driven by the residual
/// measured after reconstructing all node voltages and branch currents.
pub(super) struct PortCorrection<'a> {
    response: Arc<Response>,
    pins: &'a [Pins],
    laws: &'a [LawValue],
    jacobian: Arc<linear::PortSystem>,
}

impl PortCorrection<'_> {
    pub(super) async fn solve(
        &self,
        rhs: &[f64],
        symbolic: &crate::solver::sparse::Symbolic,
    ) -> Result<Vec<f64>, SolveError> {
        // This is a correction to the predictor. Check the recovered
        // original equations before spending any more substitutions on
        // roundoff, particularly when L/h magnifies winding errors.
        let mut free = self.response.factors.predict(rhs, symbolic).await?;
        let open: PortValues = self.pins.iter().map(|&p| voltage(p, &free)).collect();
        let ports = self.jacobian.solve(&open)?;
        self.response.withdraw(
            &mut free,
            self.laws
                .iter()
                .enumerate()
                .map(|(i, &(_, slope, coupled, derivative))| {
                    slope * ports[i] + derivative * ports[coupled]
                }),
        );
        Ok(free)
    }
}

impl Response {
    fn withdraw(&self, state: &mut [f64], currents: impl Iterator<Item = f64>) {
        for (column, current) in self.columns.iter().zip(currents) {
            if current != 0.0 {
                for (value, coefficient) in state.iter_mut().zip(column) {
                    *value -= current * coefficient;
                }
            }
        }
    }
}

fn voltage(pins: Pins, values: &[f64]) -> f64 {
    pins[0].map_or(0.0, |r| values[r]) - pins[1].map_or(0.0, |r| values[r])
}

fn inject(pins: Pins, amps: f64, rhs: &mut [f64]) {
    if let Some(row) = pins[0] {
        rhs[row] += amps;
    }
    if let Some(row) = pins[1] {
        rhs[row] -= amps;
    }
}

enum Law {
    Junction(crate::model::rectifier::Rectifier),
    CopperDrop(f64),
    JouleHeat(crate::model::thermal::ThermalResistor),
}

/// Parameter edits invalidate the owning StageDevices. Within one plan the
/// two-stage pins, junction limits and thermal coordinates are immutable.
pub(super) struct PortPlan {
    pins: Vec<Pins>,
    models: Vec<Law>,
    damping: Vec<crate::solver::newton::Junction>,
    heat: Vec<(Pins, usize, usize, crate::model::thermal::ThermalResistor)>,
    active: Mutex<Vec<Arc<ActivePorts>>>,
}

pub(super) struct ActivePorts {
    plan: PortPlan,
    indices: Vec<usize>,
    mask: u32,
    fixed: Vec<(Pins, crate::model::rectifier::Rectifier)>,
}

impl ActivePorts {
    pub(super) fn valid(&self, candidate: &[f64]) -> bool {
        self.fixed
            .iter()
            .all(|&(pair, m)| m.reverse_predictor(voltage(pair, candidate)))
    }
}
impl PortPlan {
    // Stamp the reverse segment as a fixed conductance for this active set.
    // Keep the parallel capacitances, winding fluxes and meters in the
    // passive network. The complete stage still verifies every junction.
    pub(super) fn active(
        &self,
        circuit: &TransientCircuit,
        indices: &[usize],
        anchor: &[f64],
    ) -> Option<Arc<ActivePorts>> {
        if indices.len() < 3 || radau::reference_replay() {
            return None;
        }
        let mut mask = 0u32;
        for (i, &branch) in indices.iter().enumerate() {
            let map = &circuit.layout.mappings[branch];
            if !matches!(circuit.branches[branch].element, Element::Rectifier(m) if m.reverse_predictor(voltage([map[0],map[1]],anchor)))
            {
                mask |= 1 << i;
            }
        }
        if (mask.count_ones() as usize) < 2 + self.heat.len() / 2
            || mask.count_ones() as usize == indices.len()
        {
            return None;
        }
        let mut cached = self.active.lock().unwrap();
        if let Some(found) = cached.iter().find(|p| p.mask == mask) {
            return Some(found.clone());
        }
        let mut fixed = Vec::new();
        let mut keep = Vec::new();
        for (i, &branch) in indices.iter().enumerate() {
            if mask & (1 << i) != 0 {
                keep.push(branch);
            } else {
                let map = &circuit.layout.mappings[branch];
                let Element::Rectifier(m) = circuit.branches[branch].element else {
                    return None;
                };
                for offset in [0, circuit.layout.size] {
                    fixed.push(([map[0], map[1]].map(|r| r.map(|r| offset + r)), m));
                }
            }
        }
        let junctions: Vec<_> = keep
            .iter()
            .copied()
            .filter(|&i| matches!(circuit.branches[i].element, Element::Rectifier(_)))
            .collect();
        let selected = Arc::new(ActivePorts {
            plan: Self::compile(circuit, &junctions)?,
            indices: keep,
            mask,
            fixed,
        });
        // Retain recurring conducting pairs through a complete six-pulse cycle.
        // Parameter edits replace the parent plan and its entire mask cache.
        if cached.len() >= 12 {
            cached.remove(0);
        }
        cached.push(selected.clone());
        Some(selected)
    }

    // With the two currents prescribed, each winding resistor's heat
    // equation is linear in the two temperature rises. Solve in increments
    // so even a sub-ulp temperature change contributes to the energy balance.
    pub(super) fn recover_heat(
        &self,
        h: f64,
        anchor: &[f64],
        candidate: &mut [f64],
        increment: &mut [f64],
    ) -> bool {
        let n = anchor.len() / 2;
        let [[a, b], [c, d]] = radau::INVERSE;
        for &(_, current, temp, m) in &self.heat[..self.heat.len() / 2] {
            let old = anchor[temp];
            let rate = h / m.heat_capacity_joules_per_kelvin;
            let dr = m.ambient_ohms * m.coefficient_per_kelvin;
            let r = m.ambient_ohms + dr * old;
            let g = m.conductance_watts_per_kelvin;
            let [[p, u], [q, v]] = [0, n].map(|offset| {
                let i = candidate[offset + current];
                [rate * (g - dr * i * i), rate * (r * i * i - g * old)]
            });
            let det = (a + p) * (d + q) - b * c;
            if !(det > 0.0 && det.is_finite()) {
                return false;
            }
            for (row, change) in [
                (temp, ((d + q) * u - b * v) / det),
                (temp + n, ((a + p) * v - c * u) / det),
            ] {
                let rise = old + change;
                if !rise.is_finite() || m.ambient_ohms + dr * rise <= 0.0 {
                    return false;
                }
                increment[row] = change;
                candidate[row] = rise;
            }
        }
        true
    }

    pub(super) fn compile(circuit: &TransientCircuit, indices: &[usize]) -> Option<Self> {
        if indices.is_empty() || indices.len() > 32 {
            return None;
        }
        let mut pins = Vec::new();
        let mut models = Vec::new();
        let mut damping = Vec::new();
        let mut heat = Vec::new();
        for offset in [0, circuit.layout.size] {
            for &i in indices {
                let branch = &circuit.branches[i];
                let map = &circuit.layout.mappings[i];
                let pair = [map[0], map[1]].map(|r| r.map(|r| offset + r));
                match branch.element {
                    Element::Rectifier(model) => {
                        crate::solver::newton::Junction::collect(
                            branch,
                            &[Some(models.len()), None],
                            &mut damping,
                        );
                        pins.push(pair);
                        models.push(Law::Junction(model));
                    }
                    Element::ThermalResistor(m) => {
                        let current = offset + map[2].unwrap();
                        let temperature = offset + map[3].unwrap();
                        heat.push((pair, current, temperature, m));
                        pins.extend([[Some(current), None], [Some(temperature), None]]);
                        models.extend([
                            Law::CopperDrop(m.ambient_ohms * m.coefficient_per_kelvin),
                            Law::JouleHeat(m),
                        ]);
                    }
                    _ => return None,
                }
                if pins.len() > 64 || pins.len() >= 2 * circuit.layout.size {
                    return None;
                }
            }
        }
        Some(Self {
            pins,
            models,
            damping,
            heat,
            active: Mutex::default(),
        })
    }
}

impl TransientCircuit {
    pub(super) async fn junction_increments<'a>(
        &self,
        fixed: &Arc<Matrix>,
        plan: &'a PortPlan,
        indices: &[usize],
        h: f64,
        cutsets: &[crate::solver::newton::InitialVoltageRow],
        anchor: &[f64],
        base: &[f64],
        active: Option<&'a ActivePorts>,
        workspace: &'a mut PortWorkspace,
    ) -> Result<Option<(Vec<f64>, PortCorrection<'a>)>, SolveError> {
        let mut rhs: Vec<_> = base.iter().map(|v| -v).collect();
        let heat = &plan.heat;
        let (plan, indices) = if let Some(selected) = active {
            for &(pair, _) in &selected.fixed {
                inject(
                    pair,
                    -voltage(pair, anchor) * crate::model::rectifier::Rectifier::OFF_SIEMENS,
                    &mut rhs,
                );
            }
            (&selected.plan, selected.indices.as_slice())
        } else {
            (plan, indices)
        };
        let PortPlan {
            pins,
            models,
            damping,
            ..
        } = plan;
        for &(pair, current, temperature, m) in heat {
            inject(pair, -anchor[current], &mut rhs);
            let mut resistance = m.ambient_ohms;
            if active.is_some() {
                resistance += m.ambient_ohms * m.coefficient_per_kelvin * anchor[temperature];
            } else {
                rhs[temperature] -= m.conductance_watts_per_kelvin * anchor[temperature];
            }
            rhs[current] -= voltage(pair, anchor) - resistance * anchor[current];
        }
        let ports = pins.len();
        let symbolic = self.layout.coupled_pattern();
        let cache = &self.layout.rectifier_stages.0;
        let cached = {
            let mut entries = cache.lock().unwrap();
            entries
                .iter()
                .position(|entry| {
                    // The passive response also contains the ordered port columns,
                    // hot-wire coefficients and the actual replacement constraint rows.
                    Arc::ptr_eq(&entry.fixed, fixed)
                        && Arc::ptr_eq(&entry.branches, &self.branches)
                        && entry.step_seconds == h
                        && entry.port_branches == indices
                        && entry.constraints == cutsets
                })
                .map(|index| {
                    // Keep the common step resident across brief changes of conduction.
                    let entry = entries.remove(index);
                    let response = entry.response.clone();
                    entries.push(entry);
                    response
                })
        };
        let response = if let Some(response) = cached {
            response
        } else {
            let mut network = fixed.port_network();
            let active_pins = pins.iter().zip(models).filter_map(|(pair, law)| {
                matches!(law, Law::Junction(_)).then_some((pair, SHUNT_SIEMENS))
            });
            let reverse_pins = active
                .into_iter()
                .flat_map(|p| &p.fixed)
                .map(|(pair, _)| (pair, crate::model::rectifier::Rectifier::OFF_SIEMENS));
            for (pair, conductance) in active_pins.chain(reverse_pins) {
                for (a, row) in pair.iter().enumerate() {
                    for (b, col) in pair.iter().enumerate() {
                        if let (Some(row), Some(col)) = (row, col) {
                            network.add_solver(
                                *row,
                                *col,
                                if a == b { conductance } else { -conductance },
                            )?;
                        }
                    }
                }
            }
            for &i in indices {
                let Element::ThermalResistor(m) = self.branches[i].element else {
                    continue;
                };
                let map = &self.layout.mappings[i];
                for (stage, offset) in [0, self.layout.size].into_iter().enumerate() {
                    let current = offset + map[2].unwrap();
                    let temperature = offset + map[3].unwrap();
                    for (pin, sign) in [(map[0], 1.0), (map[1], -1.0)] {
                        if let Some(row) = pin {
                            network.add_solver(offset + row, current, sign)?;
                            network.add_solver(current, offset + row, sign)?;
                        }
                    }
                    if active.is_some() {
                        // Keep the passive factor independent of the trial
                        // temperature. The RHS uses the actual hot resistance
                        // and Radau checks the coupled laws after recovery.
                        network.add_solver(current, current, -m.ambient_ohms)?;
                        network.add_solver(temperature, temperature, 1.0)?;
                        continue;
                    }
                    network.add_solver(current, current, -m.ambient_ohms)?;
                    network.add_solver(temperature, temperature, m.conductance_watts_per_kelvin)?;
                    for (j, weight) in radau::INVERSE[stage].into_iter().enumerate() {
                        network.add_solver(
                            temperature,
                            j * self.layout.size + map[3].unwrap(),
                            weight * m.heat_capacity_joules_per_kelvin / h,
                        )?;
                    }
                }
            }
            for offset in [0, self.layout.size] {
                for constraint in cutsets {
                    let row = offset + constraint.row;
                    network.clear_row(row);
                    for &(col, weight) in &constraint.coefficients {
                        network.add_solver(row, offset + col, weight)?;
                    }
                }
            }
            // Each pair of stages has many right-hand sides. Prefer one
            // pivoted factorization for all excitations, with condensation
            // available if a particular right-hand side fails validation.
            let factors = PreparedMatrix::newton_pair(network, symbolic).await?;
            let mut impedance = vec![0.0; ports * ports];
            let mut columns = Vec::with_capacity(ports);

            let mut rhs = vec![0.0; base.len()];
            for (j, &port) in pins.iter().enumerate() {
                rhs.fill(0.0);
                inject(port, 1.0, &mut rhs);
                for offset in [0, self.layout.size] {
                    for c in cutsets {
                        rhs[offset + c.row] = 0.0;
                    }
                }
                let column = factors.solve(&rhs, symbolic).await?;
                for (i, &pair) in pins.iter().enumerate() {
                    impedance[i * ports + j] = voltage(pair, &column);
                }
                columns.push(column);
            }
            let response = Arc::new(Response {
                tangent: Mutex::default(),
                factors: PortPredictor::new(factors, symbolic).await,
                impedance,
                columns,
            });
            let mut entries = cache.lock().unwrap();
            // A step may need both the reduced and full port response.
            if entries.len() == 2 * self.stage_cache_capacity() {
                entries.remove(0);
            }
            entries.push(Entry {
                fixed: fixed.clone(),
                branches: self.branches.clone(),
                port_branches: indices.to_vec(),
                step_seconds: h,
                constraints: cutsets.to_vec(),
                response: response.clone(),
            });
            response
        };
        let before: PortValues = pins.iter().map(|&p| voltage(p, anchor)).collect();
        let PortWorkspace {
            initial,
            laws,
            recovered: actual_laws,
        } = workspace;
        let evaluate = |port_values: &[f64], values: &mut Vec<LawValue>| {
            values.clear();
            values.extend(models.iter().enumerate().map(|(i, m)| match m {
                Law::Junction(junction) => {
                    let (amps, slope) = junction.characteristic(port_values[i]);
                    (
                        amps - SHUNT_SIEMENS * (port_values[i] - before[i]),
                        slope - SHUNT_SIEMENS,
                        i,
                        0.0,
                    )
                }
                Law::CopperDrop(dr) => (
                    -dr * port_values[i + 1] * port_values[i],
                    -dr * port_values[i + 1],
                    i + 1,
                    -dr * port_values[i],
                ),
                Law::JouleHeat(m) => {
                    let dr = m.ambient_ohms * m.coefficient_per_kelvin;
                    let resistance = m.ambient_ohms + dr * port_values[i];
                    let amps = port_values[i - 1];
                    (
                        -resistance * amps * amps,
                        -dr * amps * amps,
                        i - 1,
                        -2.0 * resistance * amps,
                    )
                }
            }));
        };
        evaluate(&before, initial);
        for (&pair, law) in pins.iter().zip(initial.iter()) {
            inject(pair, -law.0, &mut rhs);
        }
        let constrain = |rhs: &mut [f64]| {
            for offset in [0, self.layout.size] {
                for c in cutsets {
                    rhs[offset + c.row] = -c
                        .coefficients
                        .iter()
                        .map(|&(col, w)| w * anchor[offset + col])
                        .sum::<f64>();
                }
            }
        };
        constrain(&mut rhs);
        // This is a predictor. The coupled solve checks the reconstructed
        // equations and refines the whole candidate if needed.
        let free = response.factors.predict(&rhs, symbolic).await?;
        let open: PortValues = pins.iter().map(|&p| voltage(p, &free)).collect();
        let mut port_values = before.clone();
        let propagate = crate::solver::experiment::options().predictors
            && !radau::reference_replay()
            && ports <= 24
            && models.iter().all(|law| matches!(law, Law::Junction(_)));
        let mut tangent = if propagate {
            response.tangent.lock().unwrap().clone()
        } else {
            None
        };
        if let Some(operator) = &tangent {
            // Predict both collocation nodes with the same linear response.
            // Near a knee the chord is unreliable. Start ordinary Newton at
            // the accepted voltages instead of extrapolating across the knee.
            if let Ok(change) = operator.solve(&open)
                && models.iter().enumerate().all(|(j, law)| {
                    let Law::Junction(model) = law else {
                        return false;
                    };
                    let v = before[j] + change[j];
                    v > -model.knee_volts + 0.1
                        && ((v < -0.1 && before[j] < -0.1) || change[j].abs() < 0.01)
                })
            {
                for (v, dv) in port_values.iter_mut().zip(change) {
                    *v += dv;
                }
            } else {
                tangent = None;
            }
        }
        let mut local = None;
        let mut residual = PortValues::with_capacity(ports);
        for iteration in 0..20 {
            checkpoint().await;
            let _iteration = crate::solver::progress::newton_iteration();
            if iteration == 0 && tangent.is_none() {
                laws.clone_from(initial);
            } else {
                evaluate(&port_values, laws);
            }
            for (law, old) in laws.iter_mut().zip(initial.iter()) {
                law.0 -= old.0;
            }
            residual.clone_from(&open);
            for i in 0..ports {
                residual[i] -= port_values[i] - before[i];
                for j in 0..ports {
                    residual[i] -= response.impedance[i * ports + j] * laws[j].0;
                }
            }
            let predicted = tangent
                .as_ref()
                .filter(|_| residual.iter().all(|r| r.abs() < 1e-11));
            let mut dx = if let Some(operator) = predicted {
                operator.solve(&residual)?
            } else {
                tangent = None;
                let jacobian = local.get_or_insert_with(|| linear::PortSystem::new(ports));
                jacobian.refactor(&mut residual, |jacobian, _| {
                    for i in 0..ports {
                        for j in 0..ports {
                            let z = response.impedance[i * ports + j];
                            jacobian[i * ports + j] += z * laws[j].1;
                            jacobian[i * ports + laws[j].2] += z * laws[j].3;
                        }
                        jacobian[i * ports + i] += 1.0;
                    }
                })?
            };
            if dx.iter().all(|d| d.abs() < 1e-9) {
                let jacobian = tangent
                    .take()
                    .unwrap_or_else(|| Arc::new(local.take().unwrap()));
                // The passive RHS is dead after prediction. Reuse its allocation
                // and retain the free response in case a cutset needs another iteration.
                let recovered = &mut rhs;
                recovered.copy_from_slice(&free);
                response.withdraw(recovered, laws.iter().map(|law| law.0));
                let actual: PortValues = pins
                    .iter()
                    .map(|pair| {
                        let get = |r: Option<usize>| r.map_or(0.0, |r| anchor[r] + recovered[r]);
                        get(pair[0]) - get(pair[1])
                    })
                    .collect();
                evaluate(&actual, actual_laws);
                // Reduced ports contain only junctions. Their unit responses
                // have homogeneous cutset rows, so a current correction preserves
                // the imposed winding constraints up to roundoff. Keep iterating
                // for the coupled temperature and current laws on the full path.
                let correct_currents = cutsets.is_empty() || active.is_some();
                if correct_currents {
                    // Recovering node voltages can round a forward-biased
                    // junction drop. Propagate the resulting current mismatch
                    // through the same port Jacobian before the full KCL check.
                    let errors: PortValues = actual_laws
                        .iter()
                        .zip(initial.iter())
                        .zip(laws.iter())
                        .map(|((actual, old), law)| actual.0 - old.0 - law.0)
                        .collect();
                    if errors.iter().any(|value| value.abs() > 1e-13) {
                        let open: PortValues = response
                            .impedance
                            .chunks_exact(ports)
                            .map(|row| {
                                -row.iter()
                                    .zip(&errors)
                                    .map(|(z, error)| z * error)
                                    .sum::<f64>()
                            })
                            .collect();
                        let voltages = jacobian.solve(&open)?;
                        response.withdraw(
                            recovered,
                            laws.iter()
                                .enumerate()
                                .map(|(i, &(_, slope, coupled, derivative))| {
                                    errors[i] + slope * voltages[i] + derivative * voltages[coupled]
                                }),
                        );
                    }
                }
                if correct_currents
                    || iteration >= 4
                    || actual_laws
                        .iter()
                        .zip(initial.iter())
                        .zip(laws.iter())
                        .all(|((a, b), c)| {
                            (a.0 - b.0 - c.0).abs() <= 1e-13 + 8.0 * f64::EPSILON * a.0.abs()
                        })
                {
                    if propagate {
                        *response.tangent.lock().unwrap() = Some(jacobian.clone());
                    }
                    return Ok(Some((
                        rhs,
                        PortCorrection {
                            response,
                            pins,
                            laws,
                            jacobian,
                        },
                    )));
                }
                let mismatch: PortValues = actual
                    .iter()
                    .zip(&port_values)
                    .map(|(a, b)| a - b)
                    .collect();
                dx = jacobian.solve(&mismatch)?;
            }
            let alpha = damping
                .iter()
                .map(|j| j.damping(&port_values, &dx))
                .fold(1.0, f64::min);
            crate::solver::replay_profile::newton_damping(alpha);
            for (v, d) in port_values.iter_mut().zip(dx) {
                *v += alpha * d;
            }
        }
        Ok(None)
    }
}
