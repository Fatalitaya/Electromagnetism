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

// Add a*[1,-1]^T*[1,-1] to the two-stage tableau for junction charge.
// This preserves the row sums and halves the stiff-limit amplification
// (d^2-a)/(d^2+a). Its energy loss is booked as numerical damping.
fn junction_weight(d: f64) -> f64 {
    d * d / 3.
}

mod feedback;
mod link;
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

// Long response columns benefit from contiguous vector operations.
// Keep sparse columns for isolated ports and weakly coupled islands.
enum Column {
    Dense(Vec<f64>),
    Sparse(Vec<(usize, f64)>),
}

impl Column {
    fn new(values: Vec<f64>) -> Self {
        let count = values.iter().filter(|&&v| v != 0.).count();
        if count * 4 >= values.len() {
            Self::Dense(values)
        } else {
            let mut entries = Vec::with_capacity(count);
            entries.extend(values.into_iter().enumerate().filter(|&(_, v)| v != 0.));
            Self::Sparse(entries)
        }
    }

    #[inline]
    fn add(&self, target: &mut [f64], weight: f64) {
        match self {
            Self::Dense(values) => {
                add_dense(target, values, weight);
            }
            Self::Sparse(entries) => {
                for &(j, v) in entries {
                    target[j] += weight * v;
                }
            }
        }
    }
}

// Dispatch only the arithmetic kernels. The generic implementation remains
// available on hosts without AVX2, including in the packaged JNI library.
#[multiversion::multiversion(targets("x86_64+avx2"))]
fn add_dense(target: &mut [f64], values: &[f64], weight: f64) {
    for (x, &v) in target.iter_mut().zip(values) {
        *x += weight * v;
    }
}

struct Drive {
    stage: usize,
    branch: usize,
    row: usize,
    history: Vec<(usize, f64)>,
    column: Column,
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
    sensitivity: std::borrow::Cow<'static, [f64]>,
    // Only exact zeros can be omitted. Retiming can add couplings.
    support: u64,
}

impl Signal {
    fn index_columns(&mut self) {
        if self.nodes == [None, None] {
            self.support = 0;
            return;
        }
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

#[derive(Clone, Copy, PartialEq)]
enum PortBasis {
    Normal,
    Conducting,
    OpenInsulation,
}

struct Response {
    // Full row to reduced slot and sign. The zero slot follows the
    // reduced vector in the zero-filled full-size accumulation buffer.
    expansion: Arc<Vec<(usize, f64)>>,
    // Static terms of driven equations, ordered as drives then feedback.
    offsets: Arc<Vec<Vec<(usize, f64)>>>,
    drives: Arc<Vec<Drive>>,
    feedback: Vec<Feedback>,
    columns: Arc<Vec<Column>>,
    storage_rows: Arc<Vec<usize>>,
    // Per-stage analytical temperature rise in K/W for a fixed step.
    heat: Vec<[f64; 2]>,
    feedback_weights: Vec<f64>,
    scale: f64,
    correction: Option<crate::solver::linear::PortSystem>,
    projection: std::sync::OnceLock<response::Projection>,
    refinements: Mutex<Vec<([f64; 2], Arc<Response>)>>,
}

#[derive(Default)]
struct PortTiming {
    compile: u128,
    assembly: u128,
    feedback: u128,
    linear: u128,
    recovery: u128,
    checks: u128,
    settlement: u128,
    retime_hits: usize,
    retime_misses: usize,
    nonlinear_retries: usize,
    refinement_retries: usize,
}

impl PortTiming {
    fn add(timer: Option<std::time::Instant>, ns: &mut u128) {
        if let Some(start) = timer {
            *ns += start.elapsed().as_nanos();
        }
    }
}

// Move buffers out before the first suspension. Nested probes and other
// trajectories on this worker must never see an in-flight trial's vectors.
#[derive(Default)]
struct Workspace {
    relays: Vec<usize>,
    protected: Vec<(usize, crate::model::thermal::ThermalResistor, f64)>,
    clocks: Vec<(usize, f64, f64)>,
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
        // An intact dielectric has identically zero current. Omit its two
        // Newton unknowns only while the complete voltage arc stays inside
        // the open band. Keep thermal state and all protection observations.
        let mut gaps = Vec::new();
        if self.region_plan().excitation_feedback
            && !self.layout.game_observations.has_mixer
            && self.receiver_hertz().is_none()
        {
            for (i, b) in self.branches.iter().enumerate() {
                if let Element::Insulation(law) = b.element {
                    let initial = self.accepted.operating_point.branches[i].voltage;
                    if initial.abs() >= law.withstand_volts {
                        gaps.clear();
                        break;
                    }
                    gaps.push((i, law.withstand_volts));
                }
            }
        }
        // A rising coil need not pay for the dropout grid. If the dense
        // trajectory contradicts this prediction, discard the entire trial
        // and restart at the accepted boundary before locating any event.
        let mut predict_rise = true;
        loop {
            match self.solve_ports(end, &gaps, predict_rise).await {
                Ok(Some(trial)) => return Ok(trial),
                Ok(None) if predict_rise => predict_rise = false,
                Ok(None) => return decline("Unresolved relay trajectory"),
                Err(e) if e.retryable() && !gaps.is_empty() => {
                    gaps.clear();
                    predict_rise = false;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn solve_ports(
        &self,
        end: f64,
        gaps: &[(usize, f64)],
        predict_rise: bool,
    ) -> Result<Option<Trial>> {
        let start = self.accepted.time_seconds;
        let mut end = end;
        let span = end - start;
        let mut rate = 0_f64;

        let count = self.branches.len();
        let Workspace {
            mut clocks,
            mut relays,
            mut protected,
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
        clocks.clear();
        relays.clear();
        protected.clear();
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
            // The predictor can zero an open gap's residual current. Keep
            // the actual accepted endpoint in the dense peak envelope.
            if !radio {
                let m = &mut state.measurements.branches[i];
                m.peak_voltage = m.peak_voltage.max(p.voltage.abs());
                m.peak_current = m.peak_current.max(p.current.abs());
            }
            readings.push((p.voltage, p.current));
        }
        // The current of an open gap is algebraic. Remove roundoff from
        // the incremental predictor, never from the accepted observations.
        for &(i, _) in gaps {
            old[self.layout.mappings[i][2].unwrap()] = 0.;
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
        for &i in &region.protection_branches {
            let b = &self.branches[i];
            if matches!(b.element, Element::Relay { .. }) {
                relays.push(i);
            }
            if let Some((body, _)) = b.element.thermal_node()
                && let Some(trip) = body.trip_kelvin
            {
                protected.push((i, body, trip - body.ambient_kelvin));
            }
        }
        let power_grid = !radio && region.power_grid;
        let nonlinear_restart = self.solve_budget.nonlinear_restart_at == Some(start);
        let magnetic_edge = self.layout.game_observations.magnetic_bridge
            && (nonlinear_restart && power_grid
                || start < self.solve_budget.boundary_until
                || readings.iter().any(|&(v, _)| v.abs() > 1e5));
        if magnetic_edge && !power_grid {
            return decline("Resolve mixed magnetic boundary on the detailed grid");
        }
        let excitation = !radio && region.excitation_feedback;
        // A field relay can drop out within the window even if its coil
        // starts above pickup. Limit accumulated phase error before the
        // independent event locator narrows its final bracket.
        let dropout = excitation
            && relays.iter().any(|&i| {
                matches!(
                    self.branches[i].element,
                    Element::Relay { active: true, pickup_volts, .. }
                        if readings[i].0.abs() <= 2. * pickup_volts
                )
            });
        let rising = if predict_rise && dropout && relays.len() == 1 {
            let i = relays[0];
            let initial = readings[i].0;
            match self.branches[i].element {
                Element::Relay {
                    pickup_volts,
                    dropout_volts,
                    ..
                } if initial.abs() >= pickup_volts && pickup_volts > dropout_volts => {
                    // Predict current growth from a connected winding charging
                    // at the coil current. This only selects a trial grid.
                    let coil = &self.layout.mappings[i];
                    let charging = storage.iter().any(|&j| {
                        let (volts, amps) = readings[j];
                        matches!(self.branches[j].element, Element::Inductor { .. })
                            && volts * amps > 0.
                            && (amps.abs() - readings[i].1.abs()).abs() <= 1e-6 * amps.abs()
                            && self.layout.mappings[j][..2]
                                .iter()
                                .any(|node| node.is_some() && coil[..2].contains(node))
                    });
                    // Allow only a small pickup tolerance, retaining at least
                    // half the physical hysteresis above the release threshold.
                    let slack = (1e-6 * pickup_volts).min(0.5 * (pickup_volts - dropout_volts));
                    (charging || initial.abs() <= pickup_volts + slack).then_some((
                        i,
                        initial.signum(),
                        initial.abs() - slack,
                    ))
                }
                _ => None,
            }
        } else {
            None
        };
        let opened = excitation
            && relays.iter().any(|&i| {
                matches!(
                    self.branches[i].element,
                    Element::Relay { active: false, dropout_volts, .. }
                        if (readings[i].0.abs() - dropout_volts).abs() <= 1e-6 * dropout_volts
                )
            });
        // A rotor zero in the first four source steps can commutate the
        // field while its coil is still discharging. Resolve the rebound
        // before testing for a second pickup in this same window.
        let early_reversal = opened
            && clocks.iter().any(|&(i, angle, omega)| {
                let Element::FieldAcShaft { phase, .. } = self.branches[i].element else {
                    return false;
                };
                let start_phase = angle + phase;
                let sweep = omega * (4. / 480.);
                sweep.abs() >= std::f64::consts::PI
                    || start_phase.sin() * (start_phase + sweep).sin() <= 0.
            });
        let bridge = power_grid && self.layout.game_observations.magnetic_bridge && !excitation;
        let limits = refinement::Limits::new(excitation, opened, bridge);
        // A coil held above twice pickup can coast on the source grid.
        // Keep the high rate for a possible dropout and the normal rate
        // for pickup. All three still check the dense coil trajectory.
        let energized = excitation
            && !dropout
            && relays.iter().any(|&i| {
                matches!(
                    self.branches[i].element,
                    Element::Relay { active: true, .. }
                )
            });
        rate = rate.max(receiver.unwrap_or(0.));
        let fitting_omega = std::f64::consts::TAU * rate;
        let detector = radio
            && storage
                .iter()
                .any(|&i| matches!(self.branches[i].element, Element::Diode { .. }));
        const DETECTOR_STEPS_PER_CYCLE: usize = 9;
        let rate = if radio {
            if detector {
                (rate * DETECTOR_STEPS_PER_CYCLE as f64).max(24000.)
            } else {
                (rate * 4.5).max(24000.)
            }
        } else if excitation {
            (rate * 96.).max(if dropout && rising.is_none() {
                6400.
            } else if early_reversal {
                1440.
            } else if opened {
                // The released coil has to traverse the pickup hysteresis.
                // The charge pulse still starts on the picosecond grid.
                480.
            } else if energized {
                400.
            } else {
                800.
            })
        } else if bridge {
            (rate * 60.).max(600.)
        } else {
            (rate * 240.).max(2400.)
        };
        // A protection event splits a tick at an arbitrary instant. Use
        // the same full-step coefficients on either side of the split as
        // on uninterrupted ticks. Only the final partial step needs its
        // own storage response. Keep very short windows on a uniform grid.
        let tick_step = 0.05 / (0.05 * rate - 1e-6).ceil().max(2.);
        let tick_steps = (span / tick_step).ceil().max(2.);
        let remainder = span - tick_step * (tick_steps - 1.);
        let partial = excitation
            && span < 0.05
            && start + 0.05 != end
            && span >= 2. * tick_step
            && remainder >= 1e-9;
        let steps = if partial {
            tick_steps as usize
        } else {
            (span * rate - 1e-6).ceil().max(2.) as usize
        };
        if steps > 12000 || span <= 1e-9 {
            return decline("Unsupported window duration");
        }
        // Identical tick intervals can differ by one ULP when subtracted
        // from a large world clock. Canonicalize only if adding the interval
        // back yields exactly the requested endpoint.
        let base_h = if partial {
            tick_step
        } else if !radio && span > 0.049 && span < 0.051 && start + 0.05 == end {
            0.05 / steps as f64
        } else {
            span / steps as f64
        };
        let tail_start = base_h * (steps - 1) as f64;
        let tail_h = span - tail_start;
        // Gauss-Legendre preserves quadratic LC energy without midpoint
        // detuning. A short stiffly accurate tail restores algebraic currents.
        // Resolve the last few detector cycles at quarter steps before
        // sampling terminal currents. Keep the total substep budget fixed.
        let fine = if detector {
            (8 * DETECTOR_STEPS_PER_CYCLE * 4).min(steps / 4)
        } else {
            0
        };
        let subdivision = if fine > 0 { 4. } else { 1. };
        let split = steps - 1 - fine;
        let half = if radio {
            span / (split as f64 + (fine as f64 + 0.125) / subdivision)
        } else {
            base_h
        };
        let mut basis = if gaps.is_empty() {
            PortBasis::Normal
        } else {
            PortBasis::OpenInsulation
        };
        let tail = if radio {
            Some(Response::compile(self, half / (8. * subdivision), basis).await?)
        } else {
            None
        };
        let diagnostics = crate::solver::experiment::options().diagnostics;
        let compilation = diagnostics.then(std::time::Instant::now);
        let d = carrier_node(half * fitting_omega);
        // Junction charge uses a damped tableau, while the surrounding LC
        // follows Gauss. Store the voltage difference between these histories
        // separately since a detector and tuning capacitor can share nodes.
        let mut shifts = if detector {
            vec![0.; count]
        } else {
            Vec::new()
        };
        let fine_node = if fine > 0 {
            carrier_node(half * fitting_omega / subdivision)
        } else {
            d
        };
        let small = if radio && fine > 0 {
            Some(Response::collocation(self, half / 4., Some(fine_node), basis).await?)
        } else {
            None
        };
        let plan = Response::collocation(self, half, radio.then_some(d), basis).await?;
        if let Some(timer) = compilation {
            eprintln!(
                "port compile_us={} width={} drives={} rows={} rate_hz={rate}",
                timer.elapsed().as_micros(),
                plan.columns.len(),
                plan.drives.len(),
                self.layout.size
            );
            for &i in &relays {
                eprintln!(
                    "port relay {i} coil_volts={} margin_volts={:?}",
                    readings[i].0,
                    self.branches[i].element.relay_margin(readings[i].0)
                );
            }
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

        let mut intermediate = Vec::new();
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
                    Element::IdealTransformer { gain } => {
                        q[p.index] = (gain - 1.) * v;
                        q[p.index + 1] = -(gain - 1.) * point.local_values[4];
                    }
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
        } else if opened {
            // An opened contact can release a fast junction charge pulse.
            // Resolve its peak even when the previous window was smooth.
            (base_h / 5e-12).log2().ceil().clamp(0., LEVELS as f64) as usize
        } else if excitation
            && (nonlinear_restart
                || edited
                || start == 0.
                || readings.iter().any(|&(v, _)| v.abs() > 1e5))
        {
            (base_h / 2e-11).log2().ceil().clamp(0., LEVELS as f64) as usize
        } else if excitation && self.solve_budget.motor_start_at == Some(start) {
            // Back EMF appearing at rest can drive a sub-nanosecond gate
            // charging pulse through the low-resistance end of a tap.
            (base_h / 1e-10).log2().ceil().clamp(21., LEVELS as f64) as usize
        } else if !edited
            && !nonlinear_restart
            && (self.solve_budget.accepted_steps > 0
                || excitation && self.solve_budget.motor_input_at == Some(start))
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
        let mut timing = PortTiming::default();
        let timer = || diagnostics.then(std::time::Instant::now);
        let mut last_refinement = [None; LEVELS + 1];
        let mut consecutive = [0usize; LEVELS + 1];
        let mut hold_until = [0usize; LEVELS + 1];
        seed.resize(q.len(), 0.);
        controls.clear();
        controls.resize(q.len(), Control::default());
        delta.clear();
        let mut factors = (!radio && (excitation || region.piecewise_linear))
            .then(crate::solver::linear::SegmentFactors::default);
        // Each subdivision halves the interval. Limit curvature-only
        // retries on smooth tails to about 3 us on the 600 Hz bridge
        // grid and 2.5 us on the 800 Hz startup grid. Dropout and release
        // use two additional subdivisions. Protection has its own bracket.
        let max_level = if energized {
            12
        } else if bridge || excitation && !(dropout || opened || energized) {
            9
        } else {
            11
        };

        // Consecutive full steps use the same port coordinates and spacing.
        // Cubic extrapolation only seeds Newton. A split invalidates the
        // history, and a rejected trial restores the unextrapolated seed.
        let mut trail = [[0.; MAX]; 4];
        let mut samples = 0;
        while index < steps * width {
            if step > steps * 20 + LEVELS * 2 || rejected > steps * 10 + LEVELS {
                return decline("Switching interval did not contract");
            }
            let compile = timer();
            let normal_stride = width >> level;
            let stride = predicted_stride.take().unwrap_or(normal_stride);
            // A rejected prediction must return to an aligned interval
            // or subsequent doubling can miss every grid boundary.
            let finer = if stride != normal_stride {
                (level + 1).max(LEVELS.saturating_sub(index.trailing_zeros() as usize))
            } else {
                level + 1
            };
            let in_tail = partial && index >= (steps - 1) * width;
            let dt = if in_tail { tail_h } else { base_h };
            let h = dt * (stride as f64 / width as f64);
            // Keep one projection for excitation startup. A failed
            // storage correction still recompiles at the actual step.
            let grain = if excitation {
                LEVELS + 1
            } else if relays.is_empty() {
                17
            } else {
                8
            };
            let base = level / grain * grain;
            if plans[base].is_none() {
                checkpoint().await;
                plans[base] =
                    Some(Response::compile(self, base_h / (1usize << base) as f64, basis).await?);
            }
            let predicted;
            let irregular = in_tail || stride != normal_stride;
            let plan = if irregular || plans[level].is_none() {
                checkpoint().await;
                let scale = if in_tail {
                    base_h / h
                } else {
                    (width >> base) as f64 / stride as f64
                };
                let response = match plans[base].as_ref().unwrap().retime(
                    self,
                    h,
                    scale,
                    diagnostics.then_some(&mut timing),
                ) {
                    Ok(response) => response,
                    Err(_) => Response::compile(self, h, basis).await?,
                };
                if irregular {
                    predicted = response;
                    &predicted
                } else {
                    plans[level].insert(response)
                }
            } else {
                plans[level].as_ref().unwrap()
            };
            PortTiming::add(compile, &mut timing.compile);
            let elapsed = if in_tail {
                tail_start + tail_h * ((index % width) as f64 / width as f64)
            } else {
                base_h * (index as f64 / width as f64)
            };
            if step % 4 == 0 {
                checkpoint().await;
            }
            let last = index + stride == steps * width;
            let gauss = radio && !last;
            let sub = gauss && step >= split;
            let d = if sub { fine_node } else { d };

            let plan = if sub {
                small.as_ref().unwrap()
            } else if radio && last {
                tail.as_ref().unwrap()
            } else {
                plan
            };
            let h = if sub {
                half / 4.
            } else if gauss {
                half
            } else if radio {
                half / (8. * subdivision)
            } else {
                h
            };
            let elapsed = if radio {
                step.min(split) as f64 * half + step.saturating_sub(split) as f64 * half / 4.
            } else {
                elapsed
            };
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
            let uniform = (dropout || energized) && level == 0 && !irregular;
            let mut extrapolate = uniform && samples >= 4;
            if extrapolate {
                for (j, v) in q.iter_mut().enumerate() {
                    *v = 4. * (trail[0][j] + trail[2][j]) - 6. * trail[1][j] - trail[3][j];
                }
                if q.iter().any(|v| !v.is_finite()) {
                    q.copy_from_slice(&seed);
                    extrapolate = false;
                }
            }
            let solution = if let Some(values) = slot.and_then(|i| cycle[i].as_deref()) {
                stages.copy_from_slice(values);
                repeated += 1;
                Ok(())
            } else {
                let assembly = timer();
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
                    if detector && matches!(b.element, Element::Diode { .. }) {
                        u += shifts[d.branch]
                            * d.history[0].1
                            * if self.layout.mappings[d.branch][0] == Some(d.history[0].0) {
                                1.
                            } else {
                                -1.
                            };
                    }
                    if incremental {
                        u -= bias(row);
                    }
                    if u != 0. {
                        d.column.add(&mut stages, u);
                    }
                }
                if incremental {
                    for (k, col) in plan.columns.iter().enumerate() {
                        let weight = bias(plan.drives.len() + k);
                        if weight != 0. {
                            col.add(&mut stages, -weight);
                        }
                    }
                }
                plan.correct(&mut stages)?;
                if !plan.expansion.is_empty() {
                    delta.resize(stages.len(), 0.);
                    for (v, &(j, s)) in delta.iter_mut().zip(plan.expansion.iter()) {
                        *v = stages[j] * s;
                    }
                    std::mem::swap(&mut stages, &mut delta);
                }
                if incremental {
                    for stage in stages.chunks_exact_mut(n) {
                        for (x, &v) in stage.iter_mut().zip(&old) {
                            *x += v;
                        }
                    }
                }

                let solve = if q.len() <= 10 {
                    Response::solve::<10>
                } else if q.len() <= 20 {
                    Response::solve::<20>
                } else {
                    Response::solve::<MAX>
                };
                PortTiming::add(assembly, &mut timing.assembly);
                let feedback = timer();
                let solution = solve(
                    plan,
                    self,
                    &mut stages,
                    &mut q,
                    &phases,
                    &rise,
                    &old,
                    gauss,
                    extrapolate,
                    times,
                    &mut controls,
                    &mut factors,
                    &mut delta,
                    diagnostics.then_some(&mut timing),
                );
                PortTiming::add(feedback, &mut timing.feedback);
                if let Some(i) = slot
                    && solution.is_ok()
                {
                    cycle[i] = Some(stages.clone().into_boxed_slice());
                }
                solution
            };
            let checks = timer();
            if !radio
                && level
                    < if magnetic_edge && elapsed < 1e-8 {
                        LEVELS
                    } else if relays.is_empty() && !self.layout.game_observations.magnetic_bridge {
                        24
                    } else if !relays.is_empty() && elapsed < 1e-6 {
                        20
                    } else if power_grid && self.layout.game_observations.magnetic_bridge {
                        // Preserve the fast winding discharge at the boundary.
                        // Keep the original 13 ns resolution near a new
                        // inductive voltage peak. A failed solve can still
                        // refine beyond either curvature limit.
                        if bridge && solution.is_ok() && elapsed >= 1e-7 {
                            if level >= max_level
                                && storage.iter().any(|&i| {
                                    if !matches!(self.branches[i].element, Element::Inductor { .. })
                                    {
                                        return false;
                                    }
                                    let map = &self.layout.mappings[i];
                                    let v = |x: &[f64]| {
                                        (map[0].map_or(0., |j| x[j]) - map[1].map_or(0., |j| x[j]))
                                            .abs()
                                    };
                                    v(&stages).max(v(&stages[n..]))
                                        > state.measurements.branches[i].peak_voltage * 0.9
                                })
                            {
                                17
                            } else {
                                max_level
                            }
                        } else {
                            25
                        }
                    } else if excitation && solution.is_ok() {
                        max_level
                    } else {
                        14
                    }
                && (solution.is_err()
                    || self.refine_relay(&old, &stages, &relays, h, limits.relay)
                    || self.port_needs_refinement(
                        plan,
                        &old,
                        &stages,
                        &readings,
                        &storage,
                        power_grid,
                        !relays.is_empty(),
                        &limits,
                        level,
                        h,
                    ))
            {
                PortTiming::add(checks, &mut timing.checks);
                if solution.is_err() {
                    timing.nonlinear_retries += 1;
                } else {
                    timing.refinement_retries += 1;
                    // A repeated curvature failure at this resolution
                    // predicts another rejection on the adjacent interval.
                    // Only delay growth, never bypass the acceptance gates.
                    if excitation && stride == normal_stride {
                        consecutive[level] =
                            if index >= stride && last_refinement[level] == Some(index - stride) {
                                consecutive[level] + 1
                            } else {
                                1
                            };
                        if consecutive[level] >= 3 {
                            hold_until[level] = index + stride * 2;
                        }
                        last_refinement[level] = Some(index);
                    }
                }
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
                level = finer;
                // A discontinuity at the initial magnetic boundary can
                // reject several consecutive scales. Probe a shorter step
                // directly, retaining the same curvature and work checks.
                if bridge
                    && level > 3
                    && level < 24
                    && index == 0
                    && !magnetic_edge
                    && solution.is_ok()
                {
                    level = (level + 5).min(25);
                }
                rejected += 1;
                continue;
            }
            // At open load, Newton can alternate between forward and reverse
            // conduction even at the finest step. Before any state advances,
            // retry with the conducting slope in the linear network and the
            // same slope subtracted in feedback. Discard both factor caches.
            if solution.is_err() && bridge && step == 0 && basis == PortBasis::Normal {
                basis = PortBasis::Conducting;
                plans.fill(None);
                factors = factors.map(|_| Default::default());
                q.fill(0.);
                rejected += 1;
                continue;
            }
            solution?;
            for &(i, limit) in gaps {
                let map = &self.layout.mappings[i];
                let voltage = |x: &[f64]| map[0].map_or(0., |r| x[r]) - map[1].map_or(0., |r| x[r]);
                let (lo, hi) =
                    game::dense_bounds(readings[i].0, voltage(&stages), voltage(&stages[n..]));
                if !(lo > -limit && hi < limit) {
                    return decline("Insulation voltage requires the full clamp law");
                }
            }
            // Refine only the interval containing the earliest relay or
            // thermal crossing. A complete pre-event state is supplied to
            // the transaction's independent protection validation.
            let crossing = !radio && self.port_crossing(&stages, &relays, &protected, &rise, h);
            if let Some((i, sign, floor)) = rising {
                let map = &self.layout.mappings[i];
                let volts =
                    |x: &[f64]| sign * (map[0].map_or(0., |j| x[j]) - map[1].map_or(0., |j| x[j]));
                let (lo, _) =
                    game::dense_bounds(sign * readings[i].0, volts(&stages), volts(&stages[n..]));
                if crossing || !lo.is_finite() || lo < floor {
                    if diagnostics {
                        eprintln!("port falling coil steps={step} start_s={start}");
                    }
                    return Ok(None);
                }
            }
            PortTiming::add(checks, &mut timing.checks);
            if crossing {
                // Before handing off to detailed protection localization,
                // narrow a coarse power interval to the original resolution.
                if power_grid && level < 2 {
                    q.copy_from_slice(&seed);
                    level = finer;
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
                    level = finer;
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
            if uniform {
                trail.rotate_right(1);
                trail[0][..q.len()].copy_from_slice(&q);
                samples += 1;
            } else {
                samples = 0;
            }
            step += 1;
            index += stride;
            if stride != normal_stride {
                // The next trial starts at the nearest aligned boundary
                // reachable without crossing the end of the original grid.
                level = LEVELS.saturating_sub(index.trailing_zeros() as usize);
            } else if level > 0
                && index >= hold_until[level - 1]
                && index % (stride * 2) == 0
                && !(step < 6 && h < 4e-12)
            {
                level -= 1;
            }

            // After resolving the initial microsecond on a closed field
            // circuit, try the rest of the first source interval directly.
            // A failed prediction resumes aligned subdivision. Never skip
            // through a release pulse or relax the acceptance checks.
            if excitation && level > 0 && index.is_power_of_two() && index < width && step >= 2 {
                let settled = (energized || dropout)
                    && !opened
                    && rejected == 0
                    && base_h * (index as f64 / width as f64) >= 1e-6;
                if settled || index < width >> 9 {
                    let next = if settled {
                        width - index
                    } else {
                        // Both pickup and release can induce short current
                        // peaks. Grow to the next factor of four on these
                        // edges, retaining the intervening Radau sample.
                        index * if opened || rising.is_some() { 3 } else { 7 }
                    };
                    level = (width / next).ilog2() as usize;
                    predicted_stride = Some(next);
                }
            }
            // Probe the next power-of-sixteen boundary after the initial
            // winding discharge. On rejection the normal aligned bisection
            // above resumes from the last accepted charge and flux.
            if bridge && level > 0 && index.is_power_of_two() && index < width >> 8 && step >= 5 {
                let next = index * 15;
                level = (width / next).ilog2() as usize;
                predicted_stride = Some(next);
            }
            let settlement = timer();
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
                    &plan.heat,
                    stage,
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
                work.integrate_damping(self, &storage, &old, &stages, &x, &shifts);
                old.copy_from_slice(&x);
            } else {
                if detector {
                    let a = junction_weight(d);
                    for &i in &storage {
                        if let Element::Diode {
                            junction_farads: c, ..
                        } = self.branches[i].element
                        {
                            let m = &self.layout.mappings[i];
                            let v =
                                |x: &[f64]| m[0].map_or(0., |j| x[j]) - m[1].map_or(0., |j| x[j]);
                            // delta = h*(k1-k2) for the junction voltage.
                            // b^T A^{-1} gives the endpoint correction a/d*delta.
                            let delta = ((0.5 + d) * v(&stages) + (d - 0.5) * v(&x)
                                - 2. * d * (v(&old) + shifts[i]))
                                / (d * d + a);
                            shifts[i] += a / d * delta;
                            work.damping += 0.5 * c * a * delta * delta;
                        }
                    }
                }
                for ((o, &left), &right) in old.iter_mut().zip(&stages).zip(&x) {
                    *o += (right - left) / (2. * d);
                }
            }
            PortTiming::add(settlement, &mut timing.settlement);
            if crossing {
                break;
            }
        }
        if diagnostics {
            eprintln!(
                "port retime_us={} assembly_us={} feedback_us={} linear_us={} recovery_us={} checks_us={} settlement_us={} nonlinear_retries={} refinement_retries={} protection_retries={} rows={} rate_hz={rate} steps={step} retime_hits={} retime_misses={} start_s={start}",
                timing.compile / 1000,
                timing.assembly / 1000,
                timing
                    .feedback
                    .saturating_sub(timing.linear + timing.recovery)
                    / 1000,
                timing.linear / 1000,
                timing.recovery / 1000,
                timing.checks / 1000,
                timing.settlement / 1000,
                timing.nonlinear_retries,
                timing.refinement_retries,
                rejected - timing.refinement_retries - timing.nonlinear_retries,
                self.layout.size,
                timing.retime_hits,
                timing.retime_misses
            );
            eprintln!(
                "port grid {step} retries {rejected} repeated {repeated} segment_hits {} split_solves {}",
                factors.as_ref().map_or(0, |f| f.hits),
                factors.as_ref().map_or(0, |f| f.split_solves)
            );
        }
        let state = self.finish_port(state, end, &mut x, &rise, &work).await?;
        SCRATCH.set(Workspace {
            clocks,
            relays,
            protected,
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
        Ok(Some(result))
    }
}
