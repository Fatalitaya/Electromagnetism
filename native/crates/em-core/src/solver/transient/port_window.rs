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

mod feedback;
mod response;
use feedback::Control;
mod refinement;
mod settlement;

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
    characteristic: feedback::Characteristic,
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
    // Only exact zeros can be omitted. Retiming can add couplings.
    support: u64,
}

impl Signal {
    fn index_columns(&mut self) {
        self.support = self
            .sensitivity
            .iter()
            .enumerate()
            .fold(
                0,
                |mask, (j, &x)| {
                    if x == 0. { mask } else { mask | (1u64 << j) }
                },
            );
    }

    fn read(&self, x: &[f64]) -> f64 {
        self.nodes[0].map_or(0., |j| x[j]) - self.nodes[1].map_or(0., |j| x[j])
    }
}

struct Response {
    // Static terms of driven equations, ordered as drives then feedback.
    offsets: Arc<Vec<Vec<(usize, f64)>>>,
    drives: Arc<Vec<Drive>>,
    feedback: Vec<Feedback>,
    columns: Arc<Vec<Vec<(usize, f64)>>>,
    scale: f64,
    correction: Option<crate::solver::linear::PortSystem>,
    projection: std::sync::OnceLock<response::Projection>,
    refinements: Mutex<Vec<(f64, Arc<Response>)>>,
}

// Move buffers out before the first suspension. Nested probes and other
// trajectories on this worker must never see an in-flight trial's vectors.
#[derive(Default)]
struct Workspace {
    phases: Vec<f64>,
    rise: Vec<f64>,
    old: Vec<f64>,
    readings: Vec<(f64, f64)>,
    storage: Vec<usize>,
    stages: Vec<f64>,
    x: Vec<f64>,
    q: Vec<f64>,
    seed: Vec<f64>,
    controls: Vec<Control>,
    delta: Vec<f64>,
}

thread_local! {
    static SCRATCH: std::cell::Cell<Workspace> = std::cell::Cell::default();
}

impl TransientCircuit {
    // A disconnected receiver still rings at its LC frequency even though
    // the transmitter clock has left this island. Bound the fastest tank
    // with the smallest positive L and C before applying the fitted rule.
    pub(super) fn receiver_hertz(&self) -> Option<f64> {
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

    pub(crate) async fn port_window(&self, end: f64) -> Result<Trial> {
        let start = self.accepted.time_seconds;
        let mut end = end;
        let span = end - start;
        let mut rate = 0_f64;
        let mut clocks = Vec::new();
        let count = self.branches.len();
        let Workspace {
            mut phases,
            mut rise,
            mut old,
            mut readings,
            mut storage,
            mut stages,
            mut x,
            mut q,
            mut seed,
            mut controls,
            mut delta,
        } = SCRATCH.take();
        phases.clear();
        phases.resize(count, 0.);
        rise.clear();
        rise.resize(count, 0.);
        old.clear();
        old.resize(self.layout.size, 0.);
        storage.clear();
        readings.clear();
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
        let region = self.region_plan();
        let power_grid = !radio && region.power_grid;
        let reconciled = self.solve_budget.reconciled_at == Some(start);
        let magnetic_edge = self.layout.game_observations.magnetic_bridge
            && (reconciled && power_grid
                || start < self.solve_budget.boundary_until
                || readings.iter().any(|&(v, _)| v.abs() > 1e5));
        if magnetic_edge && !power_grid {
            return decline("Resolve mixed magnetic boundary on the detailed grid");
        }
        let excitation = !radio && region.excitation_feedback;
        rate = rate.max(receiver.unwrap_or(0.));
        let fitting_omega = std::f64::consts::TAU * rate;
        let rate = if radio {
            (rate * 4.5).max(24000.)
        } else if excitation {
            (rate * 96.).max(800.)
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
        stages.resize(2 * n, 0.);
        x.clone_from(&old);
        q.clear();
        q.resize(plan.columns.len(), 0.);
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
        if !relays.is_empty() {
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
                    Element::Insulation(_) | Element::Rectifier(_) => {
                        q[p.index] = amps - p.shunt * v
                    }
                    _ => {}
                }
            }
        }
        let mut work = settlement::PortWork::default();
        // Dyadic intervals preserve a repeatable factor cache across commutations.
        const LEVELS: usize = 32;
        let mut plans = vec![None; LEVELS + 1];
        plans[0] = Some(plan);
        let width = 1_usize << LEVELS;
        let mut index = 0;
        // Only a boundary discontinuity or a residual error calls for a fine
        // startup grid. A continuous magnetic trajectory starts at the base
        // step and can still refine at each commutation.
        let edited = self.solve_budget.update_at == Some(start);
        let mut level = if radio {
            0
        } else if power_grid && magnetic_edge {
            // Weak leakage paths can equilibrate in picoseconds. Keep the
            // integration clock local until the world timestamp advances.
            (base_h / 3e-13).log2().ceil().clamp(0., LEVELS as f64) as usize
        } else if excitation
            && (reconciled || edited || start == 0. || readings.iter().any(|&(v, _)| v.abs() > 1e5))
        {
            (base_h / 2e-11).log2().ceil().clamp(0., LEVELS as f64) as usize
        } else if !edited
            && !reconciled
            && self.solve_budget.accepted_steps > 0
            && self.opening_pulses.is_empty()
        {
            // Start from the last accepted electrical state. Gate curvature,
            // voltage excursions and relay crossings still bisect this step.
            0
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
            && region.piecewise_linear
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
        // A relay crossing gives a time estimate, never a committed
        // state. Reintegrate the predicted prefix and recheck every guard.
        let mut predicted_stride = None;
        let mut step = 0;
        let mut rejected = 0;
        seed.resize(q.len(), 0.);
        controls.clear();
        controls.resize(q.len(), Control::default());
        delta.clear();
        let mut factors = (!radio && (excitation || region.piecewise_linear))
            .then(crate::solver::linear::SegmentFactors::default);
        while index < steps * width {
            if step > steps * 20 + LEVELS * 2 || rejected > steps * 10 + LEVELS {
                return decline("Switching interval did not contract");
            }
            let normal_stride = width >> level;
            let stride = predicted_stride.take().unwrap_or(normal_stride);
            let h = base_h * (stride as f64 / width as f64);
            let grain = if excitation || relays.is_empty() {
                17
            } else {
                8
            };
            let base = level / grain * grain;
            if plans[base].is_none() {
                checkpoint().await;
                plans[base] =
                    Some(Response::compile(self, base_h / (1usize << base) as f64).await?);
            }
            let predicted;
            let plan = if stride != normal_stride || plans[level].is_none() {
                checkpoint().await;
                let scale = (width >> base) as f64 / stride as f64;
                let response = match plans[base].as_ref().unwrap().retime(n, scale) {
                    Ok(response) => response,
                    Err(_) => Response::compile(self, h).await?,
                };
                if stride != normal_stride {
                    predicted = response;
                    &predicted
                } else {
                    plans[level].insert(response)
                }
            } else {
                plans[level].as_ref().unwrap()
            };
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
                // Subtract the last algebraic solution before assembling stiff
                // stages. Q*x_old/h cancels analytically from both sides, so
                // picosecond steps need not subtract two huge flux terms.
                let incremental = !radio && h < 1e-6;
                let bias = |row: usize| {
                    plan.offsets[row]
                        .iter()
                        .map(|&(j, coefficient)| coefficient * old[j])
                        .sum::<f64>()
                };
                for (row, d) in plan.drives.iter().enumerate() {
                    let b = &self.branches[d.branch];
                    let mut u = match &b.element {
                        _ if incremental && !d.history.is_empty() => 0.,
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
                    if incremental {
                        u -= bias(row);
                    }
                    if u != 0. {
                        for &(j, v) in &d.column {
                            stages[j] += u * v;
                        }
                    }
                }
                if incremental {
                    for (k, col) in plan.columns.iter().enumerate() {
                        let weight = bias(plan.drives.len() + k);
                        if weight != 0. {
                            for &(r, v) in col {
                                stages[r] -= weight * v;
                            }
                        }
                    }
                }
                plan.correct(&mut stages)?;
                if incremental {
                    for stage in stages.chunks_exact_mut(n) {
                        for (x, &v) in stage.iter_mut().zip(&old) {
                            *x += v;
                        }
                    }
                }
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
                    } else if power_grid && self.layout.game_observations.magnetic_bridge {
                        25
                    } else {
                        14
                    }
                && (solution.is_err()
                    || self.refine_relay(&old, &stages, &relays, h)
                    || self.port_needs_refinement(
                        plan,
                        &old,
                        &stages,
                        &readings,
                        &storage,
                        power_grid,
                        !relays.is_empty(),
                        level,
                        h,
                    ))
            {
                if diagnostics
                    && step == 0
                    && let Err(ref error) = solution
                {
                    eprintln!(
                        "port initial level {level} failure {}",
                        error.diagnostic().reason
                    );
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
            let crossing = !radio && self.port_crossing(&stages, &relays, &protected, &rise, h);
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
                    if excitation && stride == normal_stride && stride >= 16 {
                        let fraction = relays
                            .iter()
                            .filter_map(|&i| {
                                let map = &self.layout.mappings[i];
                                let voltage = |z: &[f64]| {
                                    map[0].map_or(0., |r| z[r]) - map[1].map_or(0., |r| z[r])
                                };
                                let relay = &self.branches[i].element;
                                let left = relay.relay_margin(voltage(&old))?;
                                if left >= 0. {
                                    return None;
                                }
                                stages
                                    .chunks_exact(n)
                                    .zip([1. / 3., 1.])
                                    .find_map(|(z, t)| {
                                        let right = relay.relay_margin(voltage(z))?;
                                        (right >= 0.).then(|| t * (-left / (right - left)))
                                    })
                            })
                            .min_by(f64::total_cmp);
                        if let Some(f) = fraction {
                            let proposed = (stride as f64 * f).floor() as usize;
                            // Limit the scale change for a stable low-rank update.
                            let grain = normal_stride / 16;
                            let next = (proposed / grain).clamp(1, 14) * grain;
                            predicted_stride = Some(next);
                            level = (width / next).ilog2() as usize;
                            q.copy_from_slice(&seed);
                            rejected += 1;
                            continue;
                        }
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
                if step > 0 {
                    intermediate.push(
                        self.finish_port(state.clone(), start + elapsed, &mut x, &rise, &work)
                            .await?,
                    );
                }
                end = start + times[1];
            }
            step += 1;
            index += stride;
            if stride != normal_stride {
                // The next trial starts at the nearest aligned boundary
                // reachable without crossing the end of the original grid.
                level = LEVELS.saturating_sub(index.trailing_zeros() as usize);
            } else if level > 0 && index % (stride * 2) == 0 && !(step < 6 && h < 4e-12) {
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
                let physical_seconds = if gauss {
                    dt
                } else {
                    [h / 3., 2. * h / 3.][stage]
                };
                work.integrate(
                    self,
                    &mut state,
                    &mut readings,
                    &mut rise,
                    &phases,
                    &x,
                    crossing,
                    dt,
                    physical_seconds,
                    (!radio).then_some(settlement::RadauStep {
                        start: &old,
                        first: &stages[..n],
                        seconds: h,
                        complete: stage == 1,
                    }),
                )?;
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
                work.integrate_damping(self, &storage, &old, &stages, &x);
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
        let state = self.finish_port(state, end, &mut x, &rise, &work).await?;
        SCRATCH.set(Workspace {
            phases,
            rise,
            old,
            readings,
            storage,
            stages,
            x,
            q,
            seed,
            controls,
            delta,
        });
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
}
