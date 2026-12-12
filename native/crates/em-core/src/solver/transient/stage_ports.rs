//! Two-stage driving-point impedance at rectifier terminals. A parallel
//! conductance makes the passive solve well defined on a floating DC bus.
//! Subtract its current in the port law to recover the original equations.
use super::*;
use crate::solver::{
    SolveError,
    cooperative::checkpoint,
    linear,
    sparse::{Matrix, PreparedMatrix},
};
use std::sync::{Arc, Mutex};

const SHUNT_SIEMENS: f64 = 0.001;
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
    network: Matrix,
    factors: PreparedMatrix,
    impedance: Vec<f64>,
    // Full response to a unit withdrawal at each port. Reuse the same
    // passive solutions to reconstruct both stages after port Newton.
    columns: Vec<Vec<f64>>,
}

/// Linearize the same port laws for a correction driven by the residual
/// measured after reconstructing all node voltages and branch currents.
pub(super) struct PortCorrection {
    response: Arc<Response>,
    pins: Vec<Pins>,
    laws: Vec<(f64, f64, usize, f64)>,
    jacobian: Vec<f64>,
}

impl PortCorrection {
    pub(super) async fn solve(&self, rhs: &[f64], symbolic: &crate::solver::sparse::Symbolic)
        -> Result<Vec<f64>, SolveError> {
        let mut free = self.response.solve(rhs, symbolic).await?;
        let open: Vec<_> = self.pins.iter().map(|&p| voltage(p, &free)).collect();
        let ports = linear::solve_ports(&self.jacobian, &open)?;
        self.response.withdraw(&mut free, self.laws.iter().enumerate().map(
            |(i, &(_, slope, coupled, derivative))| slope * ports[i] + derivative * ports[coupled]));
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

    // Normwise pivot tolerances can leave a small absolute current in an open
    // winding. At short steps L/h amplifies that roundoff into a voltage error.
    async fn solve(
        &self,
        rhs: &[f64],
        symbolic: &crate::solver::sparse::Symbolic,
    ) -> Result<Vec<f64>, SolveError> {
        let mut x = self.factors.solve(rhs, symbolic).await?;
        for _ in 0..3 {
            let mut balanced = true;
            let defect: Vec<_> = rhs.iter().enumerate().map(|(r, &b)| {
                let (product, magnitude) = self.network.product_and_magnitude(r, &x);
                let error = b - product;
                balanced &= error.abs() <= 16.0 * f64::EPSILON * (b.abs() + magnitude);
                error
            }).collect();
            if balanced {
                break;
            }
            let dx = self.factors.solve(&defect, symbolic).await?;
            for (v, d) in x.iter_mut().zip(dx) {
                *v += d;
            }
        }
        Ok(x)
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

impl TransientCircuit {
    pub(super) async fn junction_increments(
        &self,
        fixed: &Arc<Matrix>,
        indices: &[usize],
        h: f64,
        cutsets: &[crate::solver::newton::InitialVoltageRow],
        anchor: &[f64],
        base: &[f64],
    ) -> Result<Option<(Vec<f64>, PortCorrection)>, SolveError> {
        let mut pins = Vec::new();
        let mut models = Vec::new();
        let mut damping = Vec::new();
        let mut rhs: Vec<_> = base.iter().map(|v| -v).collect();
        for offset in [0, self.layout.size] {
            for &i in indices {
                let branch = &self.branches[i];
                let map = &self.layout.mappings[i];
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
                        inject(pair, -anchor[current], &mut rhs);
                        rhs[current] -= voltage(pair, anchor) - m.ambient_ohms * anchor[current];
                        rhs[temperature] -= m.conductance_watts_per_kelvin * anchor[temperature];
                        pins.extend([[Some(current), None], [Some(temperature), None]]);
                        models.extend([
                            Law::CopperDrop(m.ambient_ohms * m.coefficient_per_kelvin),
                            Law::JouleHeat(m),
                        ]);
                    }
                    _ => return Ok(None),
                }
            }
        }
        let ports = pins.len();
        let symbolic = self.layout.coupled_pattern();
        let cache = &self.layout.rectifier_stages.0;
        let cached = cache
            .lock()
            .unwrap()
            .iter()
            .find(|entry| {
                // The passive response also contains the ordered port columns,
                // hot-wire coefficients and the actual replacement constraint rows.
                Arc::ptr_eq(&entry.fixed, fixed) && Arc::ptr_eq(&entry.branches, &self.branches)
                    && entry.step_seconds == h && entry.port_branches == indices
                    && entry.constraints == cutsets
            })
            .map(|entry| entry.response.clone());
        let response = if let Some(response) = cached {
            response
        } else {
            let mut network = (**fixed).clone();
            for (pair, law) in pins.iter().zip(&models) {
                if !matches!(law, Law::Junction(_)) {
                    continue;
                }
                for (a, row) in pair.iter().enumerate() {
                    for (b, col) in pair.iter().enumerate() {
                        if let (Some(row), Some(col)) = (row, col) {
                            network.add_solver(
                                *row,
                                *col,
                                if a == b {
                                    SHUNT_SIEMENS
                                } else {
                                    -SHUNT_SIEMENS
                                },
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
            let factors = PreparedMatrix::new(network.clone(), symbolic).await?;
            let mut response = Response {
                network,
                factors,
                impedance: vec![0.0; ports * ports],
                columns: Vec::with_capacity(ports),
            };

            let mut rhs = vec![0.0; base.len()];
            for (j, &port) in pins.iter().enumerate() {
                rhs.fill(0.0);
                inject(port, 1.0, &mut rhs);
                for offset in [0, self.layout.size] {
                    for c in cutsets {
                        rhs[offset + c.row] = 0.0;
                    }
                }
                let column = response.solve(&rhs, symbolic).await?;
                for (i, &pair) in pins.iter().enumerate() {
                    response.impedance[i * ports + j] = voltage(pair, &column);
                }
                response.columns.push(column);
            }
            let response = Arc::new(response);
            let mut entries = cache.lock().unwrap();
            if entries.len() == 4 {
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
        let before: Vec<_> = pins.iter().map(|&p| voltage(p, anchor)).collect();
        let evaluate = |port_values: &[f64]| {
            models
                .iter()
                .enumerate()
                .map(|(i, m)| match m {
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
                })
                .collect::<Vec<_>>()
        };
        let initial = evaluate(&before);
        for (&pair, law) in pins.iter().zip(&initial) {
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
        let free = response.solve(&rhs, symbolic).await?;
        let open: Vec<_> = pins.iter().map(|&p| voltage(p, &free)).collect();
        let mut port_values = before.clone();
        let mut jacobian = vec![0.0; ports * ports];
        let mut residual = Vec::with_capacity(ports);
        for iteration in 0..20 {
            checkpoint().await;
            let _iteration = crate::solver::progress::newton_iteration();
            let mut laws = evaluate(&port_values);
            for (law, old) in laws.iter_mut().zip(&initial) {
                law.0 -= old.0;
            }
            residual.clone_from(&open);
            jacobian.fill(0.0);
            for i in 0..ports {
                residual[i] -= port_values[i] - before[i];
                for j in 0..ports {
                    let z = response.impedance[i * ports + j];
                    residual[i] -= z * laws[j].0;
                    jacobian[i * ports + j] += z * laws[j].1;
                    jacobian[i * ports + laws[j].2] += z * laws[j].3;
                }
                jacobian[i * ports + i] += 1.0;
            }
            let mut dx = linear::solve_ports(&jacobian, &residual)?;
            if dx.iter().all(|d| d.abs() < 1e-9) {
                let mut recovered = free.clone();
                response.withdraw(&mut recovered, laws.iter().map(|law| law.0));
                let actual: Vec<_> = pins
                    .iter()
                    .map(|pair| {
                        let get = |r: Option<usize>| r.map_or(0.0, |r| anchor[r] + recovered[r]);
                        get(pair[0]) - get(pair[1])
                    })
                    .collect();
                let actual_laws = evaluate(&actual);
                if cutsets.is_empty() {
                    // Recovering node voltages can round a forward-biased
                    // junction drop. Propagate the resulting current mismatch
                    // through the same port Jacobian before the full KCL check.
                    let errors: Vec<_> = actual_laws.iter().zip(&initial).zip(&laws)
                        .map(|((actual, old), law)| actual.0 - old.0 - law.0).collect();
                    if errors.iter().any(|value| value.abs() > 1e-13) {
                        let open: Vec<_> = response.impedance.chunks_exact(ports).map(|row|
                            -row.iter().zip(&errors).map(|(z, error)| z * error).sum::<f64>()).collect();
                        let voltages = linear::solve_ports(&jacobian, &open)?;
                        response.withdraw(&mut recovered, laws.iter().enumerate().map(
                            |(i, &(_, slope, coupled, derivative))|
                                errors[i] + slope * voltages[i] + derivative * voltages[coupled]));
                    }
                }
                if cutsets.is_empty()
                    || iteration >= 4
                    || actual_laws
                        .iter()
                        .zip(&initial)
                        .zip(&laws)
                        .all(|((a, b), c)| {
                            (a.0 - b.0 - c.0).abs() <= 1e-13 + 8.0 * f64::EPSILON * a.0.abs()
                        })
                {
                    return Ok(Some((recovered, PortCorrection { response, pins, laws, jacobian })));
                }
                let mismatch: Vec<_> = actual.iter().zip(&port_values).map(|(a, b)| a - b).collect();
                dx = linear::solve_ports(&jacobian, &mismatch)?;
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
