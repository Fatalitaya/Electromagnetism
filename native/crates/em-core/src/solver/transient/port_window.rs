//! Condense a passive electrical network onto its nonlinear terminal pairs.
//! A column is the full response to a unit right-hand side. The reduced
//! Newton system retains both directions of every converter and the common
//! neutral. No branch observations or accepted history are cached here.
use super::*;
use crate::solver::{
    SolveError,
    coefficients::Key,
    cooperative::checkpoint,
    sparse::{Matrix, PreparedMatrix},
};
use std::sync::{Arc, Mutex};

const MAX: usize = 52;
// Symplectic two-stage rule A = [[1/4, 1/4-d], [1/4+d, 1/4]].
// Match its rotation (1-d^2 z^2+i z/2)/(1-d^2 z^2-i z/2) to exp(i z).
// This avoids shifting the resonant peak of an external tuned detector.
fn carrier_node(radians: f64) -> f64 {
    if radians.abs() < 1e-3 || radians.abs() >= 2. {
        return (1_f64 / 12.).sqrt();
    }
    ((1. - 0.5 * radians / (0.5 * radians).tan()) / radians.powi(2)).sqrt()
}

fn plan_is_piecewise_linear(c: &TransientCircuit) -> bool {
    c.branches.iter().all(|b| match b.element {
        Element::Bipolar(_)
        | Element::Mosfet(_)
        | Element::Diode { .. }
        | Element::Mixer { .. }
        | Element::ControlledGain { .. }
        | Element::BatteryContact { .. } => false,
        Element::ThermalResistor(t) => t.coefficient_per_kelvin == 0.,
        _ => true,
    })
}
type Result<T> = std::result::Result<T, SolveError>;
fn decline<T>(reason: &str) -> Result<T> {
    Err(rejected(reason).into())
}

#[derive(Default)]
pub(crate) struct PortCache(Mutex<Vec<(Key, Arc<Response>)>>);

#[derive(Clone)]
struct Drive {
    stage: usize,
    branch: usize,
    row: usize,
    history: Vec<(usize, f64)>,
    column: Vec<(usize, f64)>,
}

#[derive(Clone)]
struct Feedback {
    stage: usize,
    branch: usize,
    index: usize,
    // V across the junction or input, output current, control voltage.
    inputs: [Signal; 3],
    shunt: f64,
}

#[derive(Clone, Default)]
struct Signal {
    nodes: [Option<usize>; 2],
    sensitivity: Vec<f64>,
}

impl Signal {
    fn read(&self, x: &[f64]) -> f64 {
        self.nodes[0].map_or(0., |j| x[j]) - self.nodes[1].map_or(0., |j| x[j])
    }
    fn value(&self, x: &[f64], q: &[f64]) -> f64 {
        self.read(x)
            + self
                .sensitivity
                .iter()
                .zip(q)
                .map(|(a, b)| a * b)
                .sum::<f64>()
    }
}

// Slow gain samples belong only to this candidate window. Each control
// has its own clock. Rapid changes force an implicit correction at RF rate.
#[derive(Clone, Copy, Default)]
struct Control {
    sample: Option<(f64, f64)>,
    slope: f64,
}

impl Control {
    fn predict(&self, time: f64) -> Option<f64> {
        let (last, value) = self.sample?;
        (time - last <= 0.00025).then_some(value + self.slope * (time - last))
    }

    fn synchronize(&mut self, time: f64, value: f64) {
        if let Some((last, old)) = self.sample {
            self.slope = (value - old) / (time - last);
        }
        self.sample = Some((time, value));
    }
}

struct Response {
    drives: Arc<Vec<Drive>>,
    feedback: Vec<Feedback>,
    columns: Arc<Vec<Vec<(usize, f64)>>>,
    scale: f64,
    correction: Option<crate::solver::linear::PortSystem>,
    refinements: Mutex<Vec<(f64, Arc<Response>)>>,
}

impl Response {
    // Changing the Radau step modifies only charge and flux rows. For
    // A' = A + E B, factor I + B A^-1 E and retain the original sparse
    // drives. Only nonlinear terminal differences are needed during Newton.
    fn project(&self, x: &[f64], rhs: &mut [f64]) {
        let n = x.len() / 2;
        for (v, d) in rhs
            .iter_mut()
            .zip(self.drives.iter().filter(|d| !d.history.is_empty()))
        {
            let (a, b) = if d.stage == 0 {
                (0.75, 0.25)
            } else {
                (2.25, -1.25)
            };
            *v = (self.scale - 1.)
                * d.history
                    .iter()
                    .map(|&(j, q)| q * (a * x[j] + b * x[j + n]))
                    .sum::<f64>();
        }
    }
    fn correct(&self, x: &mut [f64]) -> Result<()> {
        if let Some(system) = &self.correction {
            let mut rhs = [0.; 64];
            let size = self.drives.iter().filter(|d| !d.history.is_empty()).count();
            self.project(x, &mut rhs[..size]);
            let w = system.solve(&rhs[..size])?;
            for (d, &weight) in self.drives.iter().filter(|d| !d.history.is_empty()).zip(&w) {
                if weight != 0. {
                    for &(j, v) in &d.column {
                        x[j] -= weight * v;
                    }
                }
            }
        }
        Ok(())
    }
    fn retime(&self, n: usize, scale: f64) -> Result<Arc<Self>> {
        if let Some((_, plan)) = self
            .refinements
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == scale)
        {
            return Ok(plan.clone());
        }
        let storage: Vec<_> = self
            .drives
            .iter()
            .filter(|d| !d.history.is_empty())
            .collect();
        let size = storage.len();
        if size > 64 || self.correction.is_some() {
            return decline("Unsupported storage update");
        }
        let mut next = Self {
            drives: self.drives.clone(),
            feedback: self.feedback.clone(),
            columns: self.columns.clone(),
            scale,
            correction: None,
            refinements: Default::default(),
        };
        if size == 0 {
            return Ok(Arc::new(next));
        }
        let mut system = crate::solver::linear::PortSystem::new(size);
        let mut x = vec![0.; 2 * n];
        let mut rhs = vec![0.; size];
        let mut signals = vec![vec![0.; size]; 3 * self.feedback.len()];
        system.refactor(&mut vec![0.; size], |matrix, _| {
            for (j, d) in storage.iter().enumerate() {
                x.fill(0.);
                for &(r, v) in &d.column {
                    x[r] = v;
                }
                next.project(&x, &mut rhs);
                for i in 0..size {
                    matrix[i * size + j] = rhs[i] + f64::from(i == j);
                }
                for (row, s) in signals
                    .iter_mut()
                    .zip(self.feedback.iter().flat_map(|p| &p.inputs))
                {
                    row[j] = s.read(&x);
                }
            }
        })?;
        for (k, col) in self.columns.iter().enumerate() {
            x.fill(0.);
            for &(j, v) in col {
                x[j] = v;
            }
            next.project(&x, &mut rhs);
            let weights = system.solve(&rhs)?;
            for (row, s) in signals
                .iter()
                .zip(next.feedback.iter_mut().flat_map(|p| &mut p.inputs))
            {
                if s.nodes == [None, None] {
                    continue;
                }
                s.sensitivity[k] -= row.iter().zip(&weights).map(|(a, b)| a * b).sum::<f64>();
            }
        }
        next.correction = Some(system);
        let plan = Arc::new(next);
        let mut cache = self.refinements.lock().unwrap();
        if cache.len() < 12 {
            cache.push((scale, plan.clone()));
        }
        Ok(plan)
    }

    async fn compile(c: &TransientCircuit, half: f64) -> Result<Arc<Self>> {
        Self::collocation(c, half, None).await
    }

    async fn collocation(c: &TransientCircuit, half: f64, node: Option<f64>) -> Result<Arc<Self>> {
        let mut key = Key::matrix(&c.branches, &c.layout);
        key.bias(half);
        key.bias(node.unwrap_or(0.));
        let cache = &c.layout.port_cache.0;
        if let Some((_, plan)) = cache.lock().unwrap().iter().find(|(k, _)| *k == key) {
            return Ok(plan.clone());
        }
        let n = c.layout.size;
        let stages = 2;
        let mut matrix = Matrix::new(n * stages)?;
        let mut drives = Vec::new();
        let mut feedback = Vec::new();
        let mut ports = Vec::new();
        for stage in 0..stages {
            let offset = stage * n;
            for (i, b) in c.branches.iter().enumerate() {
                checkpoint().await;
                let map = &c.layout.mappings[i];
                let mut stamp = b.element.evaluate(&vec![0.; map.len()], 0.)?;
                let thermal = b.element.thermal_node().map(|(_, row)| map[row].unwrap());
                let mut history = [Vec::new(), Vec::new()];
                let mut inputs = [[map[0], map[1]], [map[2], None], [None, None]];
                let mut shunt = 0.;
                let width = match b.element {
                    Element::Rectifier(_) | Element::Diode { .. } | Element::Insulation(_) => {
                        shunt = -stamp.residual_jacobian[2 * map.len()];
                        // Scale the open network before condensation. The exact
                        // same current is subtracted in the port equation, so this
                        // admittance contributes neither leakage nor heating.
                        if matches!(b.element, Element::Rectifier(_)) {
                            shunt = 0.01;
                            stamp.residual_jacobian[2 * map.len()] = -shunt;
                            stamp.residual_jacobian[2 * map.len() + 1] = shunt;
                        }
                        1
                    }
                    Element::ThermalResistor(m) if m.coefficient_per_kelvin != 0. => 1,
                    Element::FieldAcShaft { .. } => {
                        stamp.residual_jacobian[18] = 0.;
                        inputs[1] = [map[4], None];
                        1
                    }
                    Element::Bipolar(_) | Element::Mosfet(_) | Element::BatteryContact { .. } => {
                        inputs[1] = [map[3], map[1]];
                        for row in [2, 4] {
                            stamp.residual_jacobian[row * 5..row * 5 + 5].fill(0.);
                            stamp.residual_jacobian[row * 5 + row] = 1.;
                        }
                        if matches!(b.element, Element::Bipolar(_)) {
                            2
                        } else {
                            1
                        }
                    }
                    Element::Mixer { .. } | Element::ControlledGain { .. } => {
                        // Stamp independent output voltage and supply current.
                        for row in [2, 4] {
                            let start = row * map.len();
                            stamp.residual_jacobian[start..start + map.len()].fill(0.);
                        }
                        stamp.residual_jacobian[2 * map.len() + 3] = 1.;
                        stamp.residual_jacobian[2 * map.len() + 5] = -1.;
                        stamp.residual_jacobian[4 * map.len() + 2] = 1.;
                        inputs[1] = [map[4], None];
                        if map.len() == 11 {
                            inputs[2] = [map[7], map[9]];
                        }
                        2
                    }
                    _ => 0,
                };
                if width > 0 {
                    feedback.push(Feedback {
                        stage,
                        branch: i,
                        index: ports.len(),
                        inputs: inputs.map(|nodes| Signal {
                            nodes: nodes.map(|r| r.map(|k| k + offset)),
                            ..Default::default()
                        }),
                        shunt,
                    });
                    ports.push(offset + map[2].unwrap());
                    if width == 2 {
                        ports.push(offset + map[4].unwrap());
                    }
                }
                if let Some(t) = thermal {
                    matrix.add(offset + t, offset + t, 1.)?;
                }
                for (r, col, g, q) in linear_storage::descriptor_entries(&c.layout, i, &stamp) {
                    if Some(r) == thermal || Some(col) == thermal {
                        continue;
                    }
                    if g != 0. {
                        matrix.add(offset + r, offset + col, g)?;
                    }
                    if q != 0. {
                        let side = usize::from(Some(r) != map[2]);
                        let weights = if let Some(d) = node {
                            let diagonal = 0.25 / d.powi(2);
                            [
                                [diagonal, d.recip() - diagonal],
                                [-d.recip() - diagonal, diagonal],
                            ][stage]
                        } else {
                            [[1.5, 0.5], [-4.5, 2.5]][stage]
                        };
                        for (j, w) in weights.into_iter().take(stages).enumerate() {
                            matrix.add(offset + r, j * n + col, q * w / half)?;
                        }
                        history[side].push((col, q * (weights[0] + weights[1]) / half));
                    }
                }
                for (k, h) in history.into_iter().enumerate() {
                    if !h.is_empty()
                        || k == 0
                            && matches!(
                                b.element,
                                Element::SineVoltageSource { .. }
                                    | Element::AcShaft { .. }
                                    | Element::DcVoltageSource { .. }
                                    | Element::ShaftBoundary { .. }
                                    | Element::Audio(_)
                            )
                    {
                        drives.push(Drive {
                            stage,
                            branch: i,
                            row: offset + map[2 + 2 * k].unwrap(),
                            history: h,
                            column: Vec::new(),
                        });
                    }
                }
            }
        }
        if ports.len() > MAX {
            return decline("Port count outside reduced solve");
        }
        let symbolic = matrix.analyze()?;
        let factor = PreparedMatrix::new(matrix, &symbolic).await?;
        let loads: Vec<_> = drives.iter().map(|d| d.row).chain(ports).collect();
        let mut responses = factor.unit_columns(&loads, &symbolic).await?.into_iter();
        let sparse = |x: Vec<f64>| {
            x.into_iter()
                .enumerate()
                .filter(|(_, v)| *v != 0.)
                .collect::<Vec<_>>()
        };
        for d in &mut drives {
            d.column = sparse(responses.next().unwrap());
        }
        let mut columns = Vec::new();
        for x in responses {
            for p in &mut feedback {
                for s in &mut p.inputs {
                    s.sensitivity.push(s.read(&x));
                }
            }
            columns.push(sparse(x));
        }
        let plan = Arc::new(Self {
            drives: Arc::new(drives),
            feedback,
            columns: Arc::new(columns),
            scale: 1.,
            correction: None,
            refinements: Default::default(),
        });
        let mut entries = cache.lock().unwrap();
        if entries.len() >= 24 {
            entries.remove(0);
        }
        entries.push((key, plan.clone()));
        Ok(plan)
    }

    fn solve<const DIM: usize>(
        &self,
        c: &TransientCircuit,
        x: &mut [f64],
        q: &mut [f64],
        phases: &[f64],
        rise: &[f64],
        old: &[f64],
        dt: f64,
        gauss: bool,
        times: [f64; 2],
        controls: &mut [Control],
        factors: &mut Option<crate::solver::linear::SegmentFactors>,
        delta: &mut Vec<f64>,
    ) -> Result<()> {
        let n = q.len();
        let mut work = [[0.; DIM]; DIM];
        let jac = work.as_flattened_mut();
        let mut rhs = [0.; DIM];
        let mut predicted = [None; DIM];
        let mut gains = [0.; DIM];
        for p in &self.feedback {
            match c.branches[p.branch].element {
                Element::Mixer { ratio, hertz, .. } => {
                    let phase = phases[p.branch]
                        + std::f64::consts::TAU * hertz * (times[p.stage] - times[0]);
                    gains[p.index] = ratio * phase.cos();
                }
                Element::ControlledGain { .. } if gauss => {
                    predicted[p.index] = controls[p.index].predict(times[p.stage]);
                }
                _ => {}
            }
        }
        for iteration in 0..24 {
            let mut active = [0usize; DIM];
            let mut fixed = [0usize; DIM];
            let mut count = 0;
            let mut known = 0;
            let mut converged = true;
            let mut first_rise = [0.; DIM];
            for p in &self.feedback {
                let i = p.branch;
                let k = p.index;
                let [a, b, s] = &p.inputs;
                let v = a.value(x, q);
                let mut equation = |r: usize, target: f64, da: f64, db: f64, ds: f64| {
                    let residual = target - q[r];
                    rhs[r] = residual;
                    if !residual.is_finite() || residual.abs() > 1e-11 + 2e-10 * target.abs() {
                        converged = false;
                    }
                    if da == 0. && db == 0. && ds == 0. {
                        fixed[known] = r;
                        known += 1;
                        return;
                    }
                    active[count] = r;
                    count += 1;
                    for j in 0..n {
                        jac[r * n + j] = f64::from(j == r)
                            - da * a.sensitivity[j]
                            - db * b.sensitivity[j]
                            - ds * s.sensitivity[j];
                    }
                };
                let e = &c.branches[i].element;
                match *e {
                    Element::Mixer { .. } | Element::ControlledGain { .. } => {
                        let (gain, derivative) = match *e {
                            Element::Mixer { .. } => (gains[k], 0.),
                            Element::ControlledGain {
                                full_scale,
                                bias,
                                span,
                            } => {
                                if let Some(gain) = predicted[k] {
                                    let out = b.value(x, q);
                                    equation(k, v * gain, gain, 0., 0.);
                                    equation(k + 1, -out * gain, 0., -gain, 0.);
                                    continue;
                                }
                                let u = s.value(x, q) / full_scale;
                                (
                                    bias + span * u.clamp(-1., 1.),
                                    if u.abs() < 1. { span / full_scale } else { 0. },
                                )
                            }
                            _ => unreachable!(),
                        };
                        let out = b.value(x, q);
                        equation(k, v * gain, gain, 0., v * derivative);
                        equation(k + 1, -out * gain, 0., -gain, -out * derivative);
                    }
                    Element::ThermalResistor(m) => {
                        let amps = b.value(x, q);
                        let dr = m.ambient_ohms * m.coefficient_per_kelvin;
                        let rate =
                            dt * if gauss {
                                0.5
                            } else if p.stage == 0 {
                                0.75
                            } else {
                                0.25
                            } / m.heat_capacity_joules_per_kelvin;
                        let w = 1.;
                        let den =
                            1. + w * rate * (m.conductance_watts_per_kelvin - dr * amps * amps);
                        if den <= 0. {
                            return decline("Unstable feedback in copper loss");
                        }
                        let start = if p.stage == 0 {
                            rise[i]
                        } else {
                            first_rise[k - n / 2]
                        };
                        let temp = (start + w * rate * m.ambient_ohms * amps * amps) / den;
                        first_rise[k] = temp;
                        let slope = 2. * w * rate * amps * (m.ambient_ohms + dr * temp) / den;
                        equation(k, dr * temp * amps, 0., dr * (temp + amps * slope), 0.);
                    }
                    Element::FieldAcShaft {
                        k: gain,
                        phase,
                        omega,
                        pole_pairs,
                    } => {
                        let angle = phases[i]
                            + phase
                            + if p.stage == 1 {
                                (times[1] - times[0]) * omega * pole_pairs
                            } else {
                                0.
                            };
                        let g = gain * omega * angle.sin();
                        equation(k, g * b.value(x, q), 0., g, 0.);
                    }
                    Element::Bipolar(_) | Element::Mosfet(_) | Element::BatteryContact { .. } => {
                        let u = b.value(x, q);
                        // Linear extension at a moving junction limit keeps tentative
                        // Newton voltages out of the exponential overflow region.
                        let (a, b) = if iteration == 0 {
                            // At the first iteration use the last physical bias.
                            // The open-port predictor can be several hundred volts
                            // from a conducting base even for a tiny current error.
                            let nodes = &c.layout.mappings[i];
                            let read = |j: usize| nodes[j].map_or(0., |r| old[r]);
                            (read(0) - read(1), read(3) - read(1))
                        } else {
                            match *e {
                                Element::Mosfet(m) => {
                                    let sign = if m.p_channel { -1. } else { 1. };
                                    (
                                        sign * (sign * v)
                                            .max(-m.thermal_volts * (24. + (iteration / 5) as f64)),
                                        u,
                                    )
                                }
                                Element::Bipolar(m) => {
                                    let sign = if m.pnp { -1. } else { 1. };
                                    let nodes = &c.layout.mappings[i];
                                    let read = |j: usize| nodes[j].map_or(0., |r| old[r]);
                                    let forward = sign * (read(3) - read(1));
                                    let reverse = sign * (read(3) - read(0));
                                    // A conducting junction can already be above the
                                    // cold-start limiter. Never clip its last bias.
                                    let limit = m.thermal_volts * (30. + (iteration / 5) as f64);
                                    let be =
                                        (sign * u).min(limit.max(forward + 2. * m.thermal_volts));
                                    let bc = (sign * (u - v))
                                        .min(limit.max(reverse + 2. * m.thermal_volts));
                                    (sign * (be - bc), sign * be)
                                }
                                _ => (v, u),
                            }
                        };
                        let evaluation = e.evaluate(&[a, 0., 0., b, 0.], 0.)?;
                        let j = &evaluation.residual_jacobian;
                        equation(
                            k,
                            -evaluation.residual[2] - j[10] * (v - a) - j[13] * (u - b),
                            -j[10],
                            -j[13],
                            0.,
                        );
                        if matches!(e, Element::Bipolar(_)) {
                            equation(
                                k + 1,
                                -evaluation.residual[4] - j[20] * (v - a) - j[23] * (u - b),
                                -j[20],
                                -j[23],
                                0.,
                            );
                        }
                        if (a - v).abs() + (b - u).abs() > 1e-12 {
                            converged = false;
                        }
                    }
                    Element::Diode {
                        saturation_amperes,
                        thermal_volts,
                        ..
                    } => {
                        let limit = thermal_volts * (14. + 2. * iteration as f64);
                        let u = v.min(limit);
                        let (d, g) = crate::model::catalog::junction_exponent(u / thermal_volts);
                        let slope = saturation_amperes * g / thermal_volts;
                        equation(
                            k,
                            saturation_amperes * d + slope * (v - u) - p.shunt * v,
                            slope - p.shunt,
                            0.,
                            0.,
                        );
                        if u < v {
                            converged = false;
                        }
                    }
                    _ => {
                        let u = if iteration == 0 && n > 20 {
                            let map = &c.layout.mappings[i];
                            map[0].map_or(0., |r| old[r]) - map[1].map_or(0., |r| old[r])
                        } else {
                            v
                        };
                        let (amps, g) = e.junction_current(u).unwrap();
                        equation(k, amps + g * (v - u) - p.shunt * v, g - p.shunt, 0., 0.);
                        if u != v {
                            converged = false;
                        }
                    }
                }
            }
            if converged {
                if gauss {
                    // Recheck both conjugate port equations before accepting.
                    // Use the same gain on both ports to keep net power zero.
                    for p in &self.feedback {
                        let k = p.index;
                        if let Element::ControlledGain {
                            full_scale,
                            bias,
                            span,
                        } = c.branches[p.branch].element
                        {
                            let [a, b, s] = &p.inputs;
                            let exact = bias + span * (s.value(x, q) / full_scale).clamp(-1., 1.);
                            gains[k] = exact;
                            if let Some(gain) = predicted[k] {
                                let error = (gain - exact).abs();
                                if !error.is_finite()
                                    || error * a.value(x, q).abs() > 1e-5
                                    || error * b.value(x, q).abs() > 1e-8
                                {
                                    predicted[k] = None;
                                    converged = false;
                                }
                            }
                        }
                    }
                    if !converged {
                        continue;
                    }
                    for p in &self.feedback {
                        if predicted[p.index].is_none()
                            && matches!(
                                c.branches[p.branch].element,
                                Element::ControlledGain { .. }
                            )
                        {
                            controls[p.index].synchronize(times[p.stage], gains[p.index]);
                        }
                    }
                }
                let y = if self.correction.is_some() {
                    delta.resize(x.len(), 0.);
                    delta.fill(0.);
                    delta.as_mut_slice()
                } else {
                    &mut *x
                };
                for (column, &drive) in self.columns.iter().zip(q.iter()) {
                    if drive != 0. {
                        for &(j, v) in column {
                            y[j] += drive * v;
                        }
                    }
                }
                if self.correction.is_some() {
                    self.correct(delta)?;
                    for (a, &b) in x.iter_mut().zip(delta.iter()) {
                        *a += b;
                    }
                }
                return Ok(());
            }
            // Feed forward fixed current/voltage ports. Only rows with
            // actual differential feedback enter the coupled correction.
            if known > 0 {
                for (i, &row) in active[..count].iter().enumerate() {
                    let mut value = rhs[row];
                    for &j in &fixed[..known] {
                        value -= jac[row * n + j] * rhs[j];
                    }
                    for (k, &j) in active[..count].iter().enumerate() {
                        jac[i * count + k] = jac[row * n + j];
                    }
                    rhs[row] = value;
                }
                for &j in &fixed[..known] {
                    q[j] += rhs[j];
                }
                for (i, &j) in active[..count].iter().enumerate() {
                    rhs[i] = rhs[j];
                }
            }
            if count > 0 {
                let matrix = &mut jac[..count * count];
                let values = &mut rhs[..count];
                if let Some(cache) = factors {
                    cache.correct::<DIM>(matrix, values, iteration >= 21)?;
                } else {
                    crate::solver::linear::carrier_step::<DIM>(matrix, values, iteration >= 21)?;
                }
                for (i, &j) in active[..count].iter().enumerate() {
                    q[j] += rhs[i];
                }
            }
        }
        decline("Port iteration did not settle")
    }
}

impl TransientCircuit {
    // A disconnected receiver still rings at its LC frequency even though
    // the transmitter clock has left this island. Bound the fastest tank
    // with the smallest positive L and C before applying the fitted rule.
    fn receiver_hertz(&self) -> Option<f64> {
        let obs = &self.layout.game_observations;
        if obs.has_mixer || !obs.has_rectifier {
            return None;
        }
        let mut l = f64::INFINITY;
        let mut c = f64::INFINITY;
        let mut gain = false;
        for b in self.branches.iter() {
            match b.element {
                Element::Inductor { henries } => l = l.min(henries),
                Element::Capacitor { farads } => c = c.min(farads),
                Element::ControlledGain { .. } => gain = true,
                _ => {}
            }
        }
        let hz = 1. / (std::f64::consts::TAU * (l * c).sqrt());
        (gain && hz.is_finite() && hz > 0.).then_some(hz)
    }

    pub(crate) fn port_window_ready(&self) -> bool {
        let obs = &self.layout.game_observations;
        if self.accepted.time_seconds < self.solve_budget.boundary_until && !obs.magnetic_bridge {
            return false;
        }
        if self.layout.size > 512
            || !(obs.has_mixer
                || obs.has_rectifier
                || self
                    .branches
                    .iter()
                    .any(|b| matches!(b.element, Element::Windings(_))))
            || self.electrically_idle()
            || self.constant_electrical()
            || self.cycle_ready()
        {
            return false;
        }
        // A recently interrupted winding can initially be supported only
        // by a very high resistance. Resolve that boundary before coarsening.
        if self
            .accepted
            .operating_point
            .branches
            .iter()
            .any(|p| p.voltage.abs() > 1e5)
            && !obs.magnetic_bridge
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Relay { .. }))
        {
            return false;
        }
        let mut clock = false;
        for branch in self.branches.iter() {
            match branch.element {
                Element::AcShaft { .. }
                | Element::SineVoltageSource { .. }
                | Element::Mixer { .. } => clock = true,
                Element::Resistor { .. }
                | Element::ThermalResistor(_)
                | Element::Meter { .. }
                | Element::DcVoltageSource { .. }
                | Element::Inductor { .. }
                | Element::Capacitor { .. }
                | Element::Rectifier(_)
                | Element::Insulation(_)
                | Element::Windings(_)
                | Element::IdealTransformer { .. }
                | Element::ControlledGain { .. }
                | Element::Diode { .. }
                | Element::Audio(_)
                | Element::AntennaPair { .. }
                | Element::ShaftBoundary { .. }
                | Element::Bipolar(_)
                | Element::Mosfet(_)
                | Element::BatteryContact { .. }
                | Element::Relay { .. } => {}
                Element::TappedWire(w) if w.thermal.coefficient_per_kelvin == 0. => {}
                Element::FieldAcShaft { .. } => clock = true,
                _ => return false,
            }
        }
        clock || self.receiver_hertz().is_some()
    }

    pub(crate) async fn port_window(&self, end: f64) -> Result<Trial> {
        let start = self.accepted.time_seconds;
        let mut end = end;
        let span = end - start;
        let mut rate = 0_f64;
        let mut clocks = Vec::new();
        let count = self.branches.len();
        let mut phases = vec![0.; count];
        let mut rise = vec![0.; count];
        let mut old = vec![0.; self.layout.size];
        let mut storage = Vec::new();
        let mut readings = Vec::new();
        let receiver = self.receiver_hertz();
        let radio = self.layout.game_observations.has_mixer || receiver.is_some();
        let mut state = self.accepted.clone();
        for (i, b) in self.branches.iter().enumerate() {
            let map = &self.layout.mappings[i];
            let p = &state.operating_point.branches[i];
            for (&row, &v) in map.iter().zip(&p.local_values) {
                if let Some(row) = row {
                    old[row] = v;
                }
            }
            if let Some((_, k)) = b.element.thermal_node() {
                rise[i] = p.local_values[k];
            }
            if let Some((hz, _)) = b.element.source_clock() {
                clocks.push((
                    i,
                    state.source_phases[&b.clock_id()],
                    std::f64::consts::TAU * hz,
                ));
                rate = rate.max(hz.abs());
            }
            if matches!(
                b.element,
                Element::Inductor { .. }
                    | Element::Capacitor { .. }
                    | Element::Windings(_)
                    | Element::Diode { .. }
                    | Element::Bipolar(_)
                    | Element::Mosfet(_)
            ) {
                storage.push(i);
            }
            readings.push((p.voltage, p.current));
        }
        let mut probes = Vec::new();
        for p in &state.sampler.channels {
            probes.push((
                self.layout.rows[&p.channel.positive],
                self.layout.rows[&p.channel.negative],
            ));
        }
        let mut curves = vec![(0., 0., 0.); probes.len()];
        let mut previous = if radio && !probes.is_empty() {
            old.clone()
        } else {
            Vec::new()
        };
        let mut previous_time = start;
        // Stiffly accurate Radau IIA for magnetic switching. The RF link
        // retains a symmetric local grid to avoid damping its tuned circuit.
        // A power-frequency winding without capacitive feedback has no
        // LC carrier to resolve. Retain the detailed grid for explicit
        // resonators, active electronics and weak-signal detector circuits.
        let power_grid = !radio
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Capacitor { .. }
                        | Element::Diode { .. }
                        | Element::Bipolar(_)
                        | Element::Mosfet(_)
                        | Element::Mixer { .. }
                        | Element::BatteryContact { .. }
                        | Element::Audio(_)
                        | Element::ControlledGain { .. }
                        | Element::AntennaPair { .. }
                )
            });
        let magnetic_edge = self.layout.game_observations.magnetic_bridge
            && (start < self.solve_budget.boundary_until
                || readings.iter().any(|&(v, _)| v.abs() > 1e5));
        if magnetic_edge && !power_grid {
            return decline("Resolve mixed magnetic boundary on the detailed grid");
        }
        let regulator = !radio
            && self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Relay { .. }))
            && self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Mosfet(_) | Element::Bipolar(_)))
            && self.layout.game_observations.has_rectifier
            && self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::FieldAcShaft { .. }));
        rate = rate.max(receiver.unwrap_or(0.));
        let fitting_omega = std::f64::consts::TAU * rate;
        let rate = if radio {
            (rate * 4.5).max(24000.)
        } else if regulator {
            (rate * 96.).max(640.)
        } else if power_grid && self.layout.game_observations.magnetic_bridge {
            (rate * 96.).max(960.)
        } else {
            (rate * 240.).max(2400.)
        };
        let steps = (span * rate - 1e-6).ceil().max(2.) as usize;
        if steps > 12000 || span <= 1e-9 {
            return decline("Unsupported window duration");
        }
        // Identical tick intervals can differ by one ULP when subtracted
        // from a large world clock. Canonicalize only if adding the interval
        // back yields exactly the requested endpoint.
        let base_h = if !radio && span > 0.049 && span < 0.051 && start + 0.05 == end {
            0.05 / steps as f64
        } else {
            span / steps as f64
        };
        // Gauss-Legendre preserves quadratic LC energy without midpoint
        // detuning. A short stiffly accurate tail restores algebraic currents.
        let half = if radio {
            span / (steps as f64 - 0.875)
        } else {
            base_h
        };
        let tail = if radio {
            Some(Response::compile(self, half / 8.).await?)
        } else {
            None
        };
        let diagnostics = crate::solver::experiment::options().diagnostics;
        let compilation = diagnostics.then(std::time::Instant::now);
        let d = carrier_node(half * fitting_omega);
        let plan = Response::collocation(self, half, radio.then_some(d)).await?;
        if let Some(timer) = compilation {
            eprintln!(
                "port compile_us={} width={} drives={} rows={} rate_hz={rate}",
                timer.elapsed().as_micros(),
                plan.columns.len(),
                plan.drives.len(),
                self.layout.size
            );
            if std::env::var_os("EM_REGION_LAYOUT").is_some() {
                for (i, b) in self.branches.iter().enumerate() {
                    eprintln!("unit {i} {:?} {:?}", self.layout.mappings[i], b.element);
                }
            }
        }
        let n = self.layout.size;
        let mut stages = vec![0.; 2 * n];
        let mut x = old.clone();
        let mut q = vec![0.; plan.columns.len()];
        let mut relays = Vec::new();
        let mut protected = Vec::new();
        let mut intermediate = Vec::new();
        for (i, b) in self.branches.iter().enumerate() {
            if matches!(b.element, Element::Relay { .. }) {
                relays.push(i);
            }
            if let Some((body, _)) = b.element.thermal_node()
                && let Some(trip) = body.trip_kelvin
            {
                protected.push((i, body, trip - body.ambient_kelvin));
            }
        }
        for p in &plan.feedback {
            let i = p.branch;
            let (v, amps) = readings[i];
            let point = &state.operating_point.branches[i];
            match self.branches[i].element {
                Element::Mosfet(_) | Element::Bipolar(_) | Element::BatteryContact { .. } => {
                    let ev = self.branches[i]
                        .element
                        .evaluate(&point.local_values, start)?;
                    q[p.index] = amps - ev.residual[2];
                    if matches!(self.branches[i].element, Element::Bipolar(_)) {
                        q[p.index + 1] = point.local_values[4] - ev.residual[4];
                    }
                }
                Element::FieldAcShaft { .. } => q[p.index] = v,
                Element::ThermalResistor(m) => {
                    q[p.index] = amps * m.ambient_ohms * m.coefficient_per_kelvin * rise[i]
                }
                Element::Insulation(_) | Element::Rectifier(_) => q[p.index] = amps - p.shunt * v,
                _ => {}
            }
        }
        if relays.is_empty() {
            q.fill(0.);
        }
        let mut dissipation = 0.;
        let mut supplied = 0.;
        let mut absorbed = 0.;
        let mut damping = 0.;
        // Dyadic intervals preserve a repeatable factor cache across commutations.
        const LEVELS: usize = 32;
        let mut plans = vec![None; LEVELS + 1];
        plans[0] = Some(plan);
        let width = 1_usize << LEVELS;
        let mut index = 0;
        let mut level = if radio {
            0
        } else if magnetic_edge {
            // Start below the leakage time of a winding supported by a
            // high-impedance probe. Grow only on aligned dyadic boundaries.
            28
        } else if regulator {
            // Capture a possible fast electrical transient before growing
            // back to the slower excitation grid.
            if self.solve_budget.update_at == Some(start) {
                6
            } else {
                0
            }
        } else if !relays.is_empty() {
            21
        } else if !self.layout.game_observations.magnetic_bridge {
            12
        } else {
            0
        };
        // A memoryless converter driven by synchronous sources repeats
        // exactly after one electrical period. Cache electrical stages only.
        // Every pass still advances temperatures, probes and protection.
        let mut period = 0usize;
        if power_grid
            && storage.is_empty()
            && relays.is_empty()
            && plan_is_piecewise_linear(self)
            && self.layout.game_observations.has_rectifier
            && let Some(&(_, _, omega)) = clocks.first()
            && omega != 0.
            && clocks.iter().all(|&(_, _, w)| w.abs() == omega.abs())
        {
            let bins = std::f64::consts::TAU / (omega.abs() * base_h);
            if (bins - bins.round()).abs() < 1e-9
                && bins >= 2.
                && bins < steps as f64
                && bins * stages.len() as f64 <= 131072.
            {
                period = bins.round() as usize;
            }
        }
        let mut cycle: Vec<Option<Box<[f64]>>> = vec![None; period];
        let mut repeated = 0usize;
        let mut step = 0;
        let mut rejected = 0;
        let mut seed = q.clone();
        let mut controls = vec![Control::default(); q.len()];
        let mut delta = Vec::new();
        let mut factors = (!radio && (regulator || plan_is_piecewise_linear(self)))
            .then(crate::solver::linear::SegmentFactors::default);
        while index < steps * width {
            if step > steps * 20 + LEVELS * 2 || rejected > steps * 10 + LEVELS {
                return decline("Switching interval did not contract");
            }
            let h = base_h / (1_usize << level) as f64;
            if plans[level].is_none() {
                checkpoint().await;
                let grain = if relays.is_empty() || regulator {
                    12
                } else {
                    8
                };
                let base = level / grain * grain;
                if level != base && plans[base].is_none() {
                    plans[base] =
                        Some(Response::compile(self, base_h / (1usize << base) as f64).await?);
                }
                let reduced = plans[base]
                    .as_ref()
                    .filter(|_| level != base)
                    .and_then(|p| p.retime(n, (1usize << (level - base)) as f64).ok());
                plans[level] = Some(match reduced {
                    Some(plan) => plan,
                    None => Response::compile(self, h).await?,
                });
            }
            let plan = plans[level].as_ref().unwrap();
            let stride = width >> level;
            let elapsed = base_h * (index as f64 / width as f64);
            if step % 4 == 0 {
                checkpoint().await;
            }
            let last = index + stride == steps * width;
            let gauss = radio && !last;
            let plan = if radio && last {
                tail.as_ref().unwrap()
            } else {
                plan
            };
            let h = if gauss {
                half
            } else if radio {
                half / 8.
            } else {
                h
            };
            let elapsed = if radio { step as f64 * half } else { elapsed };
            let times = if gauss {
                [elapsed + (0.5 - d) * h, elapsed + (0.5 + d) * h]
            } else {
                [elapsed + h / 3., elapsed + h]
            };
            for &(i, angle, omega) in &clocks {
                phases[i] = angle + omega * times[0];
            }
            let slot = (period != 0 && level == 0).then(|| (index / width) % period);
            seed.copy_from_slice(&q);
            let solution = if let Some(values) = slot.and_then(|i| cycle[i].as_deref()) {
                stages.copy_from_slice(values);
                repeated += 1;
                Ok(())
            } else {
                stages.fill(0.);
                for d in plan.drives.iter() {
                    let b = &self.branches[d.branch];
                    let u = match &b.element {
                        Element::Capacitor { .. } | Element::Diode { .. }
                            if d.history.len() == 2 && d.history[0].1 == -d.history[1].1 =>
                        {
                            let (a, w) = d.history[0];
                            w * (old[a] - old[d.history[1].0]) * plan.scale
                        }
                        Element::DcVoltageSource { volts } => *volts,
                        Element::ShaftBoundary {
                            newton_metres_per_ampere: k,
                            radians_per_second: w,
                        } => k * w,
                        Element::Audio(a) => a.voltage(start + times[d.stage]),
                        Element::AcShaft { .. } | Element::SineVoltageSource { .. } => {
                            let freq = b.element.source_clock().unwrap().0;
                            b.element
                                .source_voltage(
                                    phases[d.branch]
                                        + std::f64::consts::TAU
                                            * freq
                                            * (times[d.stage] - times[0]),
                                )
                                .unwrap()
                        }
                        _ => d.history.iter().map(|&(j, k)| k * old[j]).sum::<f64>() * plan.scale,
                    };
                    if u != 0. {
                        for &(j, v) in &d.column {
                            stages[j] += u * v;
                        }
                    }
                }
                plan.correct(&mut stages)?;
                let dt = h;
                let solve = if q.len() <= 10 {
                    Response::solve::<10>
                } else if q.len() <= 20 {
                    Response::solve::<20>
                } else {
                    Response::solve::<MAX>
                };
                let solution = solve(
                    plan,
                    self,
                    &mut stages,
                    &mut q,
                    &phases,
                    &rise,
                    &old,
                    dt,
                    gauss,
                    times,
                    &mut controls,
                    &mut factors,
                    &mut delta,
                );
                if let Some(i) = slot
                    && solution.is_ok()
                {
                    cycle[i] = Some(stages.clone().into_boxed_slice());
                }
                solution
            };
            if !radio
                && level
                    < if magnetic_edge && elapsed < 1e-8 {
                        LEVELS
                    } else if relays.is_empty() && !self.layout.game_observations.magnetic_bridge {
                        24
                    } else if !relays.is_empty() && elapsed < 1e-6 {
                        20
                    } else {
                        14
                    }
                && (solution.is_err()
                    || power_grid && self.layout.game_observations.magnetic_bridge
                        && level < 3
                        && storage.iter().any(|&i| {
                            // Compare the internal Radau current to the straight
                            // line joining the endpoints, on both winding ports.
                            let map = &self.layout.mappings[i];
                            let curved = |k: usize| {
                                map[k].is_some_and(|r| {
                                    let (a, b, c) = (old[r], stages[r], stages[n + r]);
                                    (3. * b - 2. * a - c).abs()
                                        > 1e-5 + 0.015 * a.abs().max(b.abs()).max(c.abs())
                                })
                            };
                            curved(2)
                                || matches!(self.branches[i].element, Element::Windings(_))
                                    && curved(4)
                        })
                    || plan.feedback.iter().take_while(|p| p.stage == 0).any(|p| {
                        let i = p.branch;
                        let element = &self.branches[i].element;
                        if !matches!(element, Element::Rectifier(_) | Element::Insulation(_)) {
                            return false;
                        }
                        let v0 = readings[i].0;
                        let v1 = p.inputs[0].read(&stages);
                        let v2 = p.inputs[0].read(&stages[n..]);
                        let delta = (3. * v1 - 2. * v0 - v2).abs();
                        let scale = v1.abs().max(v2.abs()).max(v0.abs());
                        let edge =
                            |v: f64| match *element {
                                Element::Rectifier(law) if v <= -law.breakdown() => -1,
                                Element::Rectifier(_) if v >= 0.7 => 1,
                                Element::Insulation(law) if v.abs() > law.withstand_volts => {
                                    if v > 0. { 1 } else { -1 }
                                }
                                _ => 0,
                            };
                        // A peak between the stages may cross a knee or a
                        // surge threshold even when both stages are safe.
                        let initial = edge(v0);
                        let switching = initial != edge(v1) || initial != edge(v2);
                        if !switching && h > 2e-6 && delta > 0.002 {
                            let curvature = 1.5 * ((v2 - v0) - 3. * (v1 - v0));
                            let slope = v2 - v0 - curvature;
                            if slope * (slope + 2. * curvature) < 0. {
                                let peak = v0 - slope * slope / (4. * curvature);
                                if edge(peak) != initial
                                    || element
                                        .junction_current(peak)
                                        .and_then(|(amps, _)| element.surge_margin(peak, amps))
                                        .is_some_and(|margin| margin >= 0.)
                                {
                                    return true;
                                }
                            }
                        }
                        if matches!(element, Element::Insulation(_)) {
                            return switching && h > 2e-6;
                        }
                        // An off junction has no storage. A change of bias
                        // entirely within its leakage segment cannot set the
                        // time scale of a regulator or a disconnected phase.
                        if !switching && initial == 0 && matches!(element,
                            Element::Rectifier(law) if law.knee_volts != 120. || v0.max(v1).max(v2) < 0.) {
                            return false;
                        }
                        delta
                            > (if self.layout.game_observations.magnetic_bridge
                                || !relays.is_empty()
                            {
                                0.06 + 0.025 * scale
                            } else {
                                0.012 + 0.005 * scale
                            })
                            || (switching
                                && (delta > 0.002
                                    || h > 2e-6 && !self.layout.game_observations.magnetic_bridge))
                    }))
            {
                if diagnostics && step == 0 && let Err(ref error) = solution {
                    eprintln!("port initial level {level} failure {}", error.diagnostic().reason);
                }
                if relays.is_empty() {
                    q.fill(0.);
                } else {
                    q.copy_from_slice(&seed);
                }
                level += 1;
                rejected += 1;
                continue;
            }
            solution?;
            // Refine only the interval containing the earliest relay or
            // thermal crossing. A complete pre-event state is supplied to
            // the transaction's independent protection validation.
            let crossing = !radio
                && (relays.iter().any(|&i| {
                    let map = &self.layout.mappings[i];
                    stages.chunks_exact(n).any(|z| {
                        let read = |r: Option<usize>| r.map_or(0., |j| z[j]);
                        self.branches[i]
                            .element
                            .relay_transition(read(map[0]) - read(map[1]))
                            .is_some()
                    })
                }) || protected.iter().any(|&(i, body, limit)| {
                    let map = &self.layout.mappings[i];
                    // Ignoring cooling gives an upper bound. Most branches
                    // cannot trip in this interval and need no second
                    // exponential temperature integration.
                    let mut possible_rise = rise[i];
                    let mut power = [0.; 2];
                    let surge = stages.chunks_exact(n).enumerate().any(|(k, z)| {
                        let dt = h * [0.75, 0.25][k];
                        let read = |r: Option<usize>| r.map_or(0., |j| z[j]);
                        let mut watts = (read(map[0]) - read(map[1])) * read(map[2]);
                        if let Element::TappedWire(w) = self.branches[i].element {
                            for port in 2..w.ports {
                                watts +=
                                    (read(map[2 * port - 1]) - read(map[1])) * read(map[2 * port]);
                            }
                        }
                        power[k] = watts.max(0.);
                        possible_rise += power[k] * dt / body.heat_capacity_joules_per_kelvin;
                        self.branches[i]
                            .element
                            .surge_margin(read(map[0]) - read(map[1]), read(map[2]))
                            .is_some_and(|margin| margin >= 0.0)
                    });
                    if surge || possible_rise < limit * (1. - 1e-12) {
                        return surge;
                    }
                    let mid = rise[i] + temperature_change(body, rise[i], power[0], 0.75 * h);
                    mid >= limit || mid + temperature_change(body, mid, power[1], 0.25 * h) >= limit
                }));
            if crossing {
                // Before handing off to detailed protection localization,
                // narrow a coarse power interval to the original resolution.
                if power_grid && level < 2 {
                    q.copy_from_slice(&seed);
                    level += 1;
                    rejected += 1;
                    continue;
                }
                // Power converters retain the local Radau bracket through
                // the edge, including both sides of a surge. Detailed device
                // models hand off their valid prefix before the transition.
                if !power_grid && relays.is_empty() && step > 0 {
                    end = start + elapsed;
                    break;
                }
                if level < LEVELS && h > 9e-11 {
                    if relays.is_empty() {
                        q.fill(0.);
                    } else {
                        q.copy_from_slice(&seed);
                    }
                    level += 1;
                    rejected += 1;
                    continue;
                }
                if step > 0 {
                    intermediate.push(
                        self.finish_port(
                            state.clone(),
                            start + elapsed,
                            &mut x,
                            &rise,
                            dissipation,
                            supplied,
                            absorbed,
                            damping,
                        )
                        .await?,
                    );
                }
                end = start + times[1];
            }
            step += 1;
            index += stride;
            if level > 0 && index % (stride * 2) == 0 {
                level -= 1;
            }

            for (stage, values) in stages.chunks_exact(n).enumerate() {
                x.copy_from_slice(values);
                let t = times[stage];
                let dt = if gauss {
                    0.5 * h
                } else {
                    [0.75, 0.25][stage] * h
                };
                if stage == 1 {
                    for &(i, angle, omega) in &clocks {
                        phases[i] = angle + omega * t;
                    }
                }
                let read = |r: Option<usize>| r.map_or(0., |k| x[k]);
                for (i, b) in self.branches.iter().enumerate() {
                    let map = &self.layout.mappings[i];
                    let v = read(map[0]) - read(map[1]);
                    let amps = read(map[2]);
                    let mut watts = v * amps;
                    let mut loss = 0.;
                    let mut external = 0.;
                    let m = &mut state.measurements.branches[i];
                    match b.element {
                        Element::DcVoltageSource { .. } | Element::SineVoltageSource { .. } => {
                            external = watts
                        }
                        Element::AcShaft { k, phase, .. } => {
                            external = watts;
                            m.torque_seconds += dt * k * (phases[i] + phase).sin() * amps;
                        }
                        Element::ShaftBoundary {
                            newton_metres_per_ampere: k,
                            ..
                        } => {
                            external = watts;
                            m.torque_seconds += dt * k * amps;
                        }
                        Element::FieldAcShaft { k, phase, .. } => {
                            external = watts;
                            m.torque_seconds +=
                                dt * k * (phases[i] + phase).sin() * amps * read(map[4]);
                        }
                        Element::Relay { .. } => {
                            if !crossing && b.element.relay_transition(v).is_some() {
                                return decline("Relay changes state");
                            }
                            watts += (read(map[3]) - read(map[5])) * read(map[4]);
                            loss = watts.max(0.);
                        }
                        Element::Bipolar(_)
                        | Element::Mosfet(_)
                        | Element::BatteryContact { .. } => {
                            let u = read(map[3]) - read(map[1]);
                            watts += u * read(map[4]);
                            loss = b
                                .element
                                .evaluate(&[v, 0., amps, u, read(map[4])], 0.)?
                                .dissipated_watts;
                        }
                        Element::Audio(ref a) => {
                            loss = a.ohms * amps * amps;
                            external = watts - loss;
                        }
                        Element::Resistor { ohms } | Element::Meter { ohms } => {
                            loss = ohms * amps * amps
                        }
                        Element::Windings(w) => {
                            let j = read(map[4]);
                            watts += (read(map[3]) - read(map[5])) * j;
                            loss = w.primary_ohms * amps * amps + w.secondary_ohms * j * j;
                        }
                        Element::IdealTransformer { .. }
                        | Element::Mixer { .. }
                        | Element::ControlledGain { .. }
                        | Element::AntennaPair { .. } => {
                            watts += (read(map[3]) - read(map[5])) * read(map[4]);
                            if matches!(b.element, Element::AntennaPair { .. }) {
                                loss = watts.max(0.);
                            }
                        }
                        Element::Rectifier(_)
                        | Element::Insulation(_)
                        | Element::ThermalResistor(_)
                        | Element::TappedWire(_) => {
                            if let Element::TappedWire(w) = b.element {
                                for port in 2..w.ports {
                                    watts += (read(map[2 * port - 1]) - read(map[1]))
                                        * read(map[2 * port]);
                                }
                            }
                            let (body, _) = b.element.thermal_node().unwrap();
                            let capacity = body.heat_capacity_joules_per_kelvin;
                            let power = watts.max(0.);
                            let delta = temperature_change(body, rise[i], power, dt);
                            rise[i] += delta;
                            loss = (power - delta * capacity / dt).max(0.);
                            if !rise[i].is_finite()
                                || rise[i] < 0.
                                || !crossing
                                    && (body
                                        .trip_kelvin
                                        .is_some_and(|trip| body.ambient_kelvin + rise[i] >= trip)
                                        || b.element
                                            .surge_margin(read(map[0]) - read(map[1]), read(map[2]))
                                            .is_some_and(|margin| margin >= 0.0))
                            {
                                return decline("Port trajectory needs protection localization");
                            }
                        }
                        Element::Diode {
                            saturation_amperes,
                            thermal_volts,
                            ..
                        } => {
                            loss = v
                                * saturation_amperes
                                * crate::model::catalog::junction_exponent(v / thermal_volts).0;
                        }
                        _ => {}
                    }
                    if !watts.is_finite() || !loss.is_finite() {
                        return decline("Nonfinite port work");
                    }
                    m.periodicity.integrate(readings[i].0, v, dt)?;
                    if let Some([time, cosine, sine]) = &mut m.pilot_quadrature {
                        *time += dt;
                        if *time > 0.01 {
                            let (s, c) = (std::f64::consts::TAU * 50. * *time).sin_cos();
                            let weight = dt.min(*time - 0.01) * v;
                            *cosine += weight * c;
                            *sine += weight * s;
                        }
                    }
                    m.voltage_seconds += dt * v;
                    m.current_seconds += dt * amps;
                    m.voltage_squared_seconds += dt * v * v;
                    m.current_squared_seconds += dt * amps * amps;
                    m.peak_voltage = m.peak_voltage.max(readings[i].0.abs()).max(v.abs());
                    m.peak_current = m.peak_current.max(readings[i].1.abs()).max(amps.abs());
                    readings[i] = (v, amps);
                    let positive = dt * watts.max(0.);
                    let negative = dt * (-watts).max(0.);
                    m.absorbed_joules += positive;
                    m.returned_joules += negative;
                    m.dissipated_joules += dt * loss;
                    m.total_returned_joules += negative;
                    m.total_absorbed_joules += positive;
                    m.total_dissipated_joules += dt * loss;
                    dissipation += dt * loss;
                    supplied += dt * (-external).max(0.);
                    absorbed += dt * external.max(0.);
                }
                if !probes.is_empty() && (radio || stage == 1) {
                    // The Radau stages are at 1/3 and 1. Integrate the
                    // collocation polynomial once at the actual sample times.
                    for (curve, &(a, b)) in curves.iter_mut().zip(&probes) {
                        let voltage = |values: &[f64]| {
                            a.map_or(0., |k| values[k]) - b.map_or(0., |k| values[k])
                        };
                        let v = if radio {
                            voltage(&previous)
                        } else {
                            voltage(&old)
                        };
                        let change = read(a) - read(b) - v;
                        let curvature = if radio {
                            0.
                        } else {
                            1.5 * (change - 3. * (voltage(&stages) - v))
                        };
                        *curve = (v, change, curvature);
                    }
                    let next = if (last || crossing) && stage == 1 {
                        end
                    } else {
                        start + t
                    };
                    state
                        .sampler
                        .polynomial_interval(previous_time, next, &curves)
                        .await?;
                    previous_time = next;
                    if radio {
                        previous.copy_from_slice(&x);
                    }
                }
            }
            if !radio || last {
                for &i in &storage {
                    let map = &self.layout.mappings[i];
                    // For Radau the positive algebraic damping equals the
                    // quadratic storage of h*(k1-k2)/4.
                    let delta =
                        |k: usize| map[k].map_or(0., |r| 1.5 * stages[r] - 0.5 * x[r] - old[r]);
                    damping += match self.branches[i].element {
                        Element::Capacitor { farads }
                        | Element::Diode {
                            junction_farads: farads,
                            ..
                        } => 0.5 * farads * (delta(0) - delta(1)).powi(2),
                        Element::Inductor { henries } => 0.5 * henries * delta(2).powi(2),
                        Element::Bipolar(_) | Element::Mosfet(_) => {
                            let (a, b) = self.branches[i].element.control_capacitances().unwrap();
                            0.5 * (a * (delta(3) - delta(1)).powi(2)
                                + b * (delta(3) - delta(0)).powi(2))
                        }
                        Element::Windings(w) => w.energy(delta(2), delta(4)),
                        _ => 0.,
                    }
                }
                old.copy_from_slice(&x);
            } else {
                for ((o, &left), &right) in old.iter_mut().zip(&stages).zip(&x) {
                    *o += (right - left) / (2. * d);
                }
            }
            if crossing {
                break;
            }
        }
        if crate::solver::experiment::options().diagnostics {
            eprintln!(
                "port grid {step} retries {rejected} repeated {repeated} segment_hits {} split_solves {}",
                factors.as_ref().map_or(0, |f| f.hits),
                factors.as_ref().map_or(0, |f| f.split_solves)
            );
        }
        let state = self
            .finish_port(
                state,
                end,
                &mut x,
                &rise,
                dissipation,
                supplied,
                absorbed,
                damping,
            )
            .await?;
        if !intermediate.is_empty()
            && !state
                .operating_point
                .branches
                .iter()
                .enumerate()
                .any(|(i, p)| self.protection_triggered(i, p))
        {
            return decline("Transient protection pulse needs detailed validation");
        }
        let mut result = Trial::single(state, 0.);
        result.intermediate = intermediate;
        Ok(result)
    }

    async fn finish_port(
        &self,
        mut state: AcceptedState,
        end: f64,
        x: &mut [f64],
        rise: &[f64],
        dissipation: f64,
        supplied: f64,
        absorbed: f64,
        damping: f64,
    ) -> Result<AcceptedState> {
        let start = self.accepted.time_seconds;
        for (i, b) in self.branches.iter().enumerate() {
            if let Some((_, k)) = b.element.thermal_node() {
                x[self.layout.mappings[i][k].unwrap()] = rise[i];
            }
        }
        let point = dc::point(&self.branches, end, &self.layout, &x).await?;
        let energy = &mut state.energy;
        let delta = energy.balance_residual_joules();
        energy.stored_joules = point.branches.iter().map(|b| b.stored_joules).sum();
        energy.dissipated_joules += dissipation;
        if damping < -1e-10 {
            return decline("Non-passive reduced integration");
        }
        energy.numerical_damping_joules += damping.max(0.);
        energy.source_supplied_joules += supplied;
        energy.source_absorbed_joules += absorbed;
        // Include rounding of the lifetime ledger when extracting a
        // short interval at a large world time. Keep the physical budget.
        let roundoff = 4.
            * f64::EPSILON
            * (energy.source_supplied_joules.abs()
                + energy.source_absorbed_joules.abs()
                + energy.dissipated_joules.abs());
        if !energy.is_finite()
            || (energy.balance_residual_joules() - delta).abs()
                > roundoff
                    + Accuracy::GAME_ENERGY_JOULES
                    + 2e-9 * (supplied + absorbed + dissipation)
        {
            if crate::solver::experiment::options().diagnostics {
                eprintln!(
                    "energy change={} external={}",
                    energy.balance_residual_joules() - delta,
                    supplied + absorbed + dissipation
                );
            }
            return decline("Reduced window violates energy balance");
        }
        state.operating_point = Arc::new(point);
        state.time_seconds = end;
        state.source_phases = self.phases_after(&self.accepted, end - start).await?;
        Ok(state)
    }
}

fn temperature_change(
    body: crate::model::thermal::ThermalResistor,
    prev: f64,
    power: f64,
    dt: f64,
) -> f64 {
    let g = body.conductance_watts_per_kelvin;
    let capacity = body.heat_capacity_joules_per_kelvin;
    if body.coefficient_per_kelvin == 0. && g > 0. {
        (power / g - prev) * -(-dt * g / capacity).exp_m1()
    } else {
        dt * (power - g * prev) / (capacity + dt * g)
    }
}
