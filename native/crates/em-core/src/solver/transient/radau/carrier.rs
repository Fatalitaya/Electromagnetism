//! Two-stage response of a passive receiver with ideal converters and junctions.
//! Keep junction capacitance in the passive system. Each converter contributes
//! an output voltage and a supply current, each junction a conduction current.
use super::*;
use crate::model::rectifier::Rectifier;
use crate::solver::{
    linear,
    sparse::{PortPredictor, PreparedMatrix},
};
use std::sync::{Arc, Mutex};

// Two drives per converter and one per junction, with at most
// one extra control input for each pair of converter drives.
const MAX_DRIVES: usize = 24;
const MAX_INPUTS: usize = MAX_DRIVES * 3 / 2;

mod link;

// Extend the forward tangent only to predict the next iterate. Acceptance
// always requires an evaluation of the original junction law.
fn junction(element: &Element, v: f64, limit: &mut f64) -> Option<(f64, f64, bool)> {
    let u = v.min(*limit);
    let (current, slope, vt) = match *element {
        Element::Diode {
            saturation_amperes,
            thermal_volts,
            ..
        } => {
            let (a, b) = crate::model::catalog::junction_exponent(u / thermal_volts);
            (
                saturation_amperes * a,
                saturation_amperes * b / thermal_volts,
                thermal_volts,
            )
        }
        Element::Rectifier(m) => {
            let (a, b) = m.characteristic(u);
            (a, b, Rectifier::FORWARD_THERMAL_VOLTS)
        }
        _ => return None,
    };
    if v > u {
        *limit += 2. * vt;
    }
    Some((current + slope * (v - u), slope, v > u))
}

type Pair = [Option<usize>; 2];
fn read([a, b]: Pair, x: &[f64]) -> f64 {
    a.map_or(0.0, |i| x[i]) - b.map_or(0.0, |i| x[i])
}
fn add([a, b]: Pair, x: &mut [f64], v: f64) {
    if let Some(i) = a {
        x[i] += v;
    }
    if let Some(i) = b {
        x[i] -= v;
    }
}

#[derive(Default)]
pub(super) struct Cache(Mutex<Vec<Arc<Response>>>);
struct Response {
    fixed: Arc<Matrix>,
    factors: PortPredictor,
    inputs: Vec<Pair>,
    columns: Vec<Vec<(usize, f64)>>,
    transfer: Vec<f64>,
    link: Option<link::Link>,
}

impl Cache {
    async fn response(
        &self,
        c: &TransientCircuit,
        devices: &StageDevices,
        fixed: &Arc<Matrix>,
        h: f64,
    ) -> Result<Arc<Response>, SolveError> {
        if let Some(hit) = self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|v| Arc::ptr_eq(fixed, &v.fixed))
            .cloned()
        {
            return Ok(hit);
        }
        let mut network = fixed.port_network();
        let mut inputs = Vec::new();
        let mut drives = Vec::new();
        let n = c.layout.size;
        for (stage, offset) in [0, n].into_iter().enumerate() {
            for &i in &devices.nonlinear {
                let map = &c.layout.mappings[i];
                let at = |k: usize| map[k].map(|r| offset + r);
                let pair = [at(0), at(1)];
                let element = &c.branches[i].element;
                if matches!(element, Element::Rectifier(_)) {
                    inputs.push(pair);
                    drives.push([at(1), at(0)]);
                    continue;
                }
                // All differential ports return to local terminal 1.
                for k in (2..map.len()).step_by(2) {
                    let node = if k == 2 { 0 } else { k - 1 };
                    if let Some(row) = at(node) {
                        network.add_solver(row, at(k).unwrap(), 1.0)?;
                    }
                    if let Some(row) = at(1) {
                        network.add_solver(row, at(k).unwrap(), -1.0)?;
                    }
                }
                let r = at(2).unwrap();
                drives.push([Some(r), None]);
                inputs.push(pair);
                if let Element::Diode {
                    junction_farads, ..
                } = element
                {
                    network.add_solver(r, r, 1.0)?;
                    for (s, weight) in Collocation::Lobatto.weights()[stage]
                        .into_iter()
                        .enumerate()
                    {
                        for (k, sign) in [(0, -1.0), (1, 1.0)] {
                            if let Some(row) = map[k] {
                                network.add_solver(
                                    r,
                                    s * n + row,
                                    sign * (weight / h) * junction_farads,
                                )?;
                            }
                        }
                    }
                } else {
                    for (k, sign) in [(3, 1.0), (5, -1.0)] {
                        if let Some(row) = at(k) {
                            network.add_solver(r, row, sign)?;
                        }
                    }
                    network.add_solver(at(4).unwrap(), r, 1.0)?;
                    network.add_solver(at(6).unwrap(), at(4).unwrap(), 1.0)?;
                    network.add_solver(at(6).unwrap(), at(6).unwrap(), 1.0)?;
                    inputs.push([at(4), None]);
                    drives.push([at(4), None]);
                    if matches!(element, Element::ControlledGain { .. }) {
                        inputs.push([at(7), at(9)]);
                        for k in [8, 10] {
                            network.add_solver(at(k).unwrap(), at(k).unwrap(), 1.0)?;
                        }
                    }
                }
            }
        }
        let symbolic = c.layout.coupled_pattern();
        let factors = PreparedMatrix::newton_pair(network, symbolic).await?;
        let mut columns = Vec::with_capacity(drives.len());
        let mut transfer = vec![0.0; inputs.len() * drives.len()];
        let mut rhs = vec![0.0; 2 * n];
        for (j, &drive) in drives.iter().enumerate() {
            rhs.fill(0.0);
            add(drive, &mut rhs, 1.0);
            let column = factors.solve(&rhs, symbolic).await?;
            for (k, &pair) in inputs.iter().enumerate() {
                transfer[k * drives.len() + j] = read(pair, &column);
            }
            // Converter islands couple only through the drive equations.
            // Store the exact support, including arbitrarily small entries.
            columns.push(
                column
                    .into_iter()
                    .enumerate()
                    .filter(|(_, v)| *v != 0.0)
                    .collect(),
            );
        }
        let response = Arc::new(Response {
            fixed: fixed.clone(),
            factors: PortPredictor::new(factors, symbolic).await,
            inputs,
            columns,
            link: link::Link::compile(c, devices, &transfer),
            transfer,
        });
        let mut entries = self.0.lock().unwrap();
        if entries.len() >= crate::solver::sparse::row_update::CAPACITY {
            entries.remove(0);
        }
        entries.push(response.clone());
        Ok(response)
    }
}

impl StageDevices {
    pub(super) async fn radio_increments(
        &self,
        c: &TransientCircuit,
        fixed: &Arc<Matrix>,
        base: &[f64],
        anchor: &[f64],
        phases: &[Phases; 2],
        h: f64,
        prediction: Option<&crate::state::RadioPrediction>,
    ) -> Option<Vec<f64>> {
        // A rectifier may share a node with another junction. Count the
        // independent drives before allocating any response columns.
        let drives: usize = self
            .nonlinear
            .iter()
            .map(|&i| match c.branches[i].element {
                Element::Mixer { .. } | Element::ControlledGain { .. } => 4,
                Element::Diode { .. } | Element::Rectifier(_) => 2,
                _ => MAX_DRIVES + 1,
            })
            .sum();
        if drives > MAX_DRIVES {
            return None;
        }
        let response = self.carrier.response(c, self, fixed, h).await.ok()?;
        let count = response.columns.len();
        debug_assert_eq!(count, drives);
        let n = c.layout.size;
        let mut rhs: Vec<_> = base.iter().map(|v| -v).collect();
        let mut gains = [0.0; MAX_DRIVES];
        let mut q = [0.0; MAX_DRIVES];
        let mut forward_limit = [0.0; MAX_DRIVES];
        let mut index = 0;
        for (s, offset) in [0, n].into_iter().enumerate() {
            let ratio = [0.5, 1.0][s] * h;
            for &i in &self.nonlinear {
                let map = &c.layout.mappings[i];
                let at = |k: usize| map[k].map(|r| offset + r);
                let old = |k| at(k).map_or(0.0, |r| anchor[r]);
                let guess = |k| {
                    at(k).map_or(0.0, |r| {
                        anchor[r]
                            + prediction.map_or(0.0, |p| {
                                let [a, b] = p.coefficients[r % n];
                                let t = ratio / p.step;
                                t * (a + t * b)
                            })
                    })
                };
                let element = &c.branches[i].element;
                if let Element::Rectifier(m) = element {
                    // Start above the forward slope transition, or two
                    // thermal volts above an already conducting junction.
                    let vt = Rectifier::FORWARD_THERMAL_VOLTS;
                    let limit = (old(0) - old(1)).max(14. * vt) + 2. * vt;
                    forward_limit[index] = limit;
                    q[index] = m.characteristic((guess(0) - guess(1)).min(limit)).0;
                    add([at(1), at(0)], &mut rhs, q[index]);
                    index += 1;
                    continue;
                }
                for k in (2..map.len()).step_by(2) {
                    add(
                        [at(if k == 2 { 0 } else { k - 1 }), at(1)],
                        &mut rhs,
                        -old(k),
                    );
                }
                let row = at(2)?;
                if let Element::Diode {
                    saturation_amperes,
                    thermal_volts,
                    ..
                } = element
                {
                    let current = |v: f64| {
                        saturation_amperes
                            * crate::model::catalog::junction_exponent(v / thermal_volts).0
                    };
                    rhs[row] -= old(2) + [0.5, -1.0][s] * (old(2) - current(old(0) - old(1)));
                    // The detector operates at lower forward currents.
                    let limit = (old(0) - old(1)).max(10. * thermal_volts) + 2. * thermal_volts;
                    forward_limit[index] = limit;
                    q[index] = current((guess(0) - guess(1)).min(limit));
                    rhs[row] += q[index];
                    index += 1;
                } else {
                    rhs[row] -= old(3) - old(5);
                    rhs[at(4)?] -= old(2);
                    rhs[at(6)?] -= old(4) + old(6);
                    let gain = match *element {
                        Element::ControlledGain {
                            full_scale,
                            bias,
                            span,
                        } => {
                            for k in [8, 10] {
                                rhs[at(k)?] -= old(k);
                            }
                            bias + span * ((guess(7) - guess(9)) / full_scale).clamp(-1.0, 1.0)
                        }
                        Element::Mixer { ratio, .. } => {
                            let angle = *phases[s].get(&c.branches[i].clock_id())?;
                            ratio * crate::model::catalog::sin_cos(angle).1
                        }
                        _ => return None,
                    };
                    gains[index] = gain;
                    q[index] = gain * (guess(0) - guess(1));
                    q[index + 1] = -gain * guess(4);
                    rhs[row] += q[index];
                    rhs[at(4)?] += q[index + 1];
                    index += 2;
                }
            }
        }
        // Center each drive on the predictor before solving the passive
        // network. This keeps small flux increments out of the difference
        // between large, nearly equal responses.
        let reference = q;
        q.fill(0.0);
        let free = response
            .factors
            .predict(&rhs, c.layout.coupled_pattern())
            .await
            .ok()?;
        let mut open = [0.0; MAX_INPUTS];
        for (j, &pair) in response.inputs.iter().enumerate() {
            open[j] = read(pair, anchor) + read(pair, &free);
        }
        // Solve q = device(open + transfer*q). The full stage equations
        // independently check the reconstructed state before acceptance.
        let recover = |mut free: Vec<f64>, q: &[f64], dx: &[f64]| {
            // Bound the undamped correction in original coordinates. Small
            // port residuals alone do not bound high-impedance node errors.
            let mut correction = vec![0.; free.len()];
            for ((column, &d), &drive) in response.columns.iter().zip(dx).zip(q) {
                for &(row, x) in column {
                    correction[row] += x * d;
                    free[row] += x * drive;
                }
            }
            free.iter()
                .enumerate()
                .all(|(r, v)| {
                    v.is_finite()
                        && correction[r].abs()
                            <= c.layout.unknown_units[r % n].absolute_tolerance()
                                + 1e-9 * (anchor[r] + v).abs()
                })
                .then_some(free)
        };
        if let Some(link) = &response.link
            && let Some((projected, delta)) =
                link.predict(c, &response, &open, &reference, &gains, forward_limit)
        {
            return recover(free, &projected, &delta);
        }
        let mut jac = [0.0; MAX_DRIVES * MAX_DRIVES];
        let mut residual = [0.0; MAX_DRIVES];
        for _ in 0..14 {
            checkpoint().await;
            let _iteration = progress::newton_iteration();
            let mut input = 0;
            let mut k = 0;
            let mut balanced = true;
            let line = |j: usize| &response.transfer[j * count..(j + 1) * count];
            let voltage =
                |j: usize| open[j] + line(j).iter().zip(&q).map(|(z, v)| z * v).sum::<f64>();
            for &i in self.nonlinear.iter().cycle().take(2 * self.nonlinear.len()) {
                let v = voltage(input);
                let element = &c.branches[i].element;
                if !v.is_finite() {
                    return None;
                }
                if let Some((current, slope, limited)) = junction(element, v, &mut forward_limit[k])
                {
                    balanced &= !limited;
                    residual[k] = current - reference[k] - q[k];
                    balanced &= residual[k].abs() <= 2e-14;
                    for (j, &x) in line(input).iter().enumerate() {
                        jac[k * count + j] = -slope * x;
                    }
                    jac[k * count + k] += 1.0;
                    k += 1;
                    input += 1;
                } else {
                    let mut gain = gains[k];
                    let mut slope = 0.0;
                    let current = voltage(input + 1);
                    let controlled = if let Element::ControlledGain {
                        full_scale,
                        bias,
                        span,
                    } = *element
                    {
                        let ctrl = voltage(input + 2) / full_scale;
                        gain = bias + span * ctrl.clamp(-1.0, 1.0);
                        if ctrl.abs() < 1.0 {
                            slope = span / full_scale;
                        }
                        true
                    } else {
                        false
                    };
                    residual[k] = gain * v - reference[k] - q[k];
                    residual[k + 1] = -gain * current - reference[k + 1] - q[k + 1];
                    balanced &= residual[k].abs() <= 1e-12 && residual[k + 1].abs() <= 2e-14;
                    for j in 0..count {
                        let change = if controlled {
                            slope * line(input + 2)[j]
                        } else {
                            0.0
                        };
                        jac[k * count + j] = -gain * line(input)[j] - v * change;
                        jac[(k + 1) * count + j] = gain * line(input + 1)[j] + current * change;
                    }
                    jac[k * count + k] += 1.0;
                    jac[(k + 1) * count + k + 1] += 1.0;
                    k += 2;
                    input += 2 + usize::from(controlled);
                }
            }
            let dx = &mut residual[..count];
            linear::carrier_step::<MAX_DRIVES>(&mut jac[..count * count], dx, balanced).ok()?;
            if balanced {
                return recover(free, &q, dx);
            }
            let dx = dx.iter().copied();
            for (x, d) in q.iter_mut().zip(dx) {
                *x += d;
            }
        }
        None
    }
}
