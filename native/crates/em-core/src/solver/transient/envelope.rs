//! Polyphase envelope of a single wired AM link. Seven cycles at matching carrier
//! phases predict the slow change in each voltage and current. Extrapolated stages
//! must satisfy the original detector, filter, and storage equations at the
//! physical phase. A failed prediction uses the ordinary collocation solver.
use super::*;
use crate::solver::experiment as stats;
use crate::solver::{SolveError, cooperative::checkpoint, progress};
use std::collections::VecDeque;

type StageValues = [Vec<f64>; 2];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EnvelopeHistory {
    carrier: f64,
    modulation: f64,
    end: f64,
    next_slot: usize,
    phases: Vec<VecDeque<std::sync::Arc<StageValues>>>,
}

/// At a fixed RF phase the carrier is constant and the two first
/// sidebands rotate by opposite modulation angles per cycle. Fit their
/// in-phase and quadrature components around the middle of three cycles.
/// Keep the nonlinear detector on the longer, multi-harmonic history.
struct Sidebands {
    cos_scale: f64,
    sin_scale: f64,
    rotations: Vec<(f64, f64)>,
}

impl Sidebands {
    fn compile(carrier_hz: f64, modulation_hz: f64, horizon: usize) -> Option<Self> {
        let angle = std::f64::consts::TAU * modulation_hz / carrier_hz;
        if !(1e-4..=std::f64::consts::FRAC_PI_2).contains(&angle) {
            return None;
        }
        Some(Self {
            cos_scale: -0.25 / (0.5 * angle).sin().powi(2),
            sin_scale: 0.5 / angle.sin(),
            rotations: (2..=horizon + 1)
                .map(|k| (angle * k as f64).sin_cos())
                .collect(),
        })
    }

    fn predict(&self, [latest, center, oldest]: [f64; 3], cycle: usize) -> f64 {
        let re = ((latest - center) + (oldest - center)) * self.cos_scale;
        let im = (latest - oldest) * self.sin_scale;
        let (sin, cos) = self.rotations[cycle];
        center + re * (cos - 1.) + im * sin
    }
}

// The recurrence reproduces DC and three modulation sidebands at the same RF phase.
// Nonlinear detector distortion outside this band is checked against the original equations.
fn sideband_weights(modulation_hz: f64, carrier_hz: f64) -> Vec<f64> {
    if modulation_hz == 0. {
        // A constant drive has no sidebands. A two-point predictor retains
        // linear drift during warm-up and is still subject to the DAE check.
        return vec![2., -1.];
    }
    let mut polynomial = vec![1.0, -1.0];
    for harmonic in 1..=3 {
        let angle = std::f64::consts::TAU * harmonic as f64 * modulation_hz / carrier_hz;
        let mut next = vec![0.0; polynomial.len() + 2];
        for (i, &v) in polynomial.iter().enumerate() {
            next[i] += v;
            next[i + 1] -= 2.0 * angle.cos() * v;
            next[i + 2] += v;
        }
        polynomial = next;
    }
    polynomial.into_iter().skip(1).map(|v| -v).collect()
}

// Express each future carrier cycle in the coordinates of the same envelope history.
fn forecast_weights(weights: &[f64], cycles: usize) -> Vec<Vec<f64>> {
    let n = weights.len();
    let mut basis: VecDeque<Vec<f64>> = (0..n)
        .map(|i| (0..n).map(|j| if i == j { 1.0 } else { 0.0 }).collect())
        .collect();
    let mut forecasts = Vec::with_capacity(cycles);
    for _ in 0..cycles {
        let next: Vec<f64> = (0..n)
            .map(|j| weights.iter().zip(&basis).map(|(w, row)| w * row[j]).sum())
            .collect();
        basis.pop_back();
        basis.push_front(next.clone());
        forecasts.push(next);
    }
    forecasts
}

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug)]
pub(super) enum Rejection {
    Size,
    Stage,
    ThermalProtection,
    Bandwidth,
    MultipleTones,
    Unsupported,
    MissingMixer,
    Link,
    Detector,
    Dc,
    Separation,
    GainPins,
    Supply,
    Feedback,
    Modulator,
}

const REASONS: usize = Rejection::Modulator as usize + 1;
static REJECTIONS: [AtomicU64; REASONS] = [const { AtomicU64::new(0) }; REASONS];

fn reject(reason: Rejection) -> Option<f64> {
    if crate::solver::experiment::options().diagnostics {
        REJECTIONS[reason as usize].fetch_add(1, Ordering::Relaxed);
    }
    None
}

pub(crate) fn report() {
    use Rejection::*;
    for reason in [
        Size,
        Stage,
        ThermalProtection,
        Bandwidth,
        MultipleTones,
        Unsupported,
        MissingMixer,
        Link,
        Detector,
        Dc,
        Separation,
        GainPins,
        Supply,
        Feedback,
        Modulator,
    ] {
        let count = REJECTIONS[reason as usize].load(Ordering::Relaxed);
        if count > 0 {
            eprintln!("envelope_rejection={reason:?} checks={count}");
        }
    }
}

impl TransientCircuit {
    pub(crate) fn envelope_frequency(&self) -> Option<f64> {
        if !self.layout.game_observations.has_mixer {
            return None;
        }
        if self.layout.size > 256 {
            return reject(Rejection::Size);
        }
        if !self.supports_game_stage() {
            return reject(Rejection::Stage);
        }
        let routes = self
            .broadcast
            .get_or_init(|| broadcast::Routes::compile(&self.branches));
        let carrier = match *routes.carrier.get_or_init(|| self.compile_envelope()) {
            Ok(hz) => hz,
            Err(
                Rejection::ThermalProtection
                | Rejection::Unsupported
                | Rejection::Supply
                | Rejection::Dc,
            ) if stats::options().wired_envelope
                && self.solve_budget.path == game::SolvePath::Carrier
                && !radau::reference_replay() =>
            {
                // Thermal loads need no pre-existing carrier factorization.
                // Verify the original equations after recovering their heat.
                match self.compile_wired_carrier() {
                    Ok(hz) => hz,
                    Err(reason) => return reject(reason),
                }
            }
            Err(reason) => return reject(reason),
        };
        if !self.accepted.sampler.channels.is_empty()
            && self.accepted.sampler.bandwidth_hertz >= carrier * 0.5
        {
            return reject(Rejection::Bandwidth);
        }
        Some(carrier)
    }

    fn compile_wired_carrier(&self) -> Result<f64, Rejection> {
        let mut carrier = None;
        let mut modulation = None;
        let mut links = 0;
        let mut detectors = 0;
        for b in self.branches.iter() {
            match b.element {
                Element::Mixer { hertz, .. } if carrier.is_none() => carrier = Some(hertz.abs()),
                Element::SineVoltageSource { hertz, .. } if modulation.is_none() => {
                    modulation = Some(hertz.abs())
                }
                Element::AntennaPair { .. } => links += 1,
                Element::Diode { .. } => detectors += 1,
                Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0. => {}
                Element::Resistor { .. }
                | Element::Capacitor { .. }
                | Element::Inductor { .. }
                | Element::ControlledGain { .. }
                | Element::DcVoltageSource { .. }
                | Element::Rectifier(_) => {}
                _ => return Err(Rejection::Unsupported),
            }
        }
        let hz = carrier.ok_or(Rejection::MissingMixer)?;
        if links != 1 || detectors != 1 {
            return Err(Rejection::Link);
        }
        if hz <= 0. || hz < 16. * modulation.unwrap_or(0.) {
            return Err(Rejection::Separation);
        }
        Ok(hz)
    }

    pub(crate) fn trying_wired_carrier(&self) -> bool {
        stats::options().wired_envelope
            && self.solve_budget.path == game::SolvePath::Carrier
            && self
                .broadcast
                .get()
                .and_then(|routes| routes.carrier.get())
                .is_some_and(Result::is_err)
    }

    fn guard_carrier_endpoint(&self, trial: &Trial) -> Result<(), SolveError> {
        // Re-enter ordinary localization from the original accepted prefix.
        // An envelope must never consume a protection boundary internally.
        if stats::options().wired_envelope
            && trial
                .intermediate
                .iter()
                .chain(std::iter::once(&trial.end))
                .any(|state| {
                    state
                        .operating_point
                        .branches
                        .iter()
                        .enumerate()
                        .any(|(i, p)| self.protection_triggered(i, p))
                })
        {
            return Err(SolveError::Subdivide(rejected(
                "Locate protected carrier crossing",
            )));
        }
        Ok(())
    }

    fn compile_envelope(&self) -> Result<f64, Rejection> {
        let mut tx = None;
        let mut modulation = 0.0_f64;
        let mut links = 0;
        let mut detectors = 0;
        for b in self.branches.iter() {
            match b.element {
                Element::Mixer { hertz, .. } if tx.is_none() => tx = Some((b, hertz.abs())),
                Element::SineVoltageSource { hertz, .. } => {
                    if modulation != 0.0 && modulation != hertz.abs() {
                        return Err(Rejection::MultipleTones);
                    }
                    modulation = hertz.abs()
                }
                Element::AntennaPair { .. } => links += 1,
                Element::Diode { .. } => detectors += 1,
                Element::Resistor { .. }
                | Element::Capacitor { .. }
                | Element::Inductor { .. }
                | Element::DcVoltageSource { .. }
                | Element::ControlledGain { .. } => {}
                Element::ThermalResistor(m) if m.trip_kelvin.is_some() => {
                    return Err(Rejection::ThermalProtection);
                }
                _ => return Err(Rejection::Unsupported),
            }
        }
        let (mixer, carrier) = tx.ok_or(Rejection::MissingMixer)?;
        if links == 0 {
            return Err(Rejection::Link);
        }
        if detectors != links {
            return Err(Rejection::Detector);
        }
        if modulation == 0.0 {
            return Err(Rejection::Dc);
        }
        if carrier < 16.0 * modulation {
            return Err(Rejection::Separation);
        }
        let drives = |b: &DcBranch, a, z| b.positive == a && b.negative == z;
        // Only admit an AM modulator with stiff supply and independent control.
        // Further controlled gains must have a separate supply and a passive
        // receive filter. Reject a conductive return path from output to sense.
        let mut modulator = false;
        for b in self
            .branches
            .iter()
            .filter(|b| matches!(b.element, Element::ControlledGain { .. }))
        {
            let [out, ret, sense, reference] = b.additional_ports.as_slice() else {
                return Err(Rejection::GainPins);
            };
            if !self.branches.iter().any(|s| {
                matches!(s.element, Element::DcVoltageSource { .. })
                    && drives(s, b.positive, b.negative)
            }) {
                return Err(Rejection::Supply);
            }
            if *out == mixer.positive && *ret == mixer.negative {
                modulator = self.branches.iter().any(|s| {
                    matches!(s.element, Element::SineVoltageSource { .. })
                        && drives(s, *sense, *reference)
                });
            } else {
                let mut visited = std::collections::HashSet::from([*out]);
                let mut todo = vec![*out];
                while let Some(node) = todo.pop() {
                    if node == *sense {
                        return Err(Rejection::Feedback);
                    }
                    for passive in self.branches.iter().filter(|s| {
                        matches!(
                            s.element,
                            Element::Capacitor { .. }
                                | Element::Resistor { .. }
                                | Element::Inductor { .. }
                                | Element::Diode { .. }
                        )
                    }) {
                        let next = if passive.positive == node {
                            passive.negative
                        } else if passive.negative == node {
                            passive.positive
                        } else {
                            continue;
                        };
                        if next != *ret && next != *reference && visited.insert(next) {
                            todo.push(next);
                        }
                    }
                }
            }
        }
        modulator.then_some(carrier).ok_or(Rejection::Modulator)
    }

    fn coordinates_of(&self, p: &dc::DcOperatingPoint) -> Vec<f64> {
        let mut x = vec![0.0; self.layout.size];
        for (map, b) in self.layout.mappings.iter().zip(&p.branches) {
            for (row, &v) in map.iter().zip(&b.local_values) {
                if let Some(row) = row {
                    x[*row] = v;
                }
            }
        }
        x
    }

    pub(super) async fn envelope_window(
        mut self,
        end: f64,
        carrier: f64,
        accuracy: Accuracy,
        policy: &mut GameStepPolicy,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;

        let modulation = self
            .branches
            .iter()
            .find_map(|b| match b.element {
                Element::SineVoltageSource { hertz, .. } => Some(hertz.abs()),
                _ => None,
            })
            .unwrap_or(0.);
        let bandwidth = if self.accepted.sampler.channels.is_empty() {
            modulation
        } else {
            self.accepted.sampler.bandwidth_hertz.max(modulation)
        };
        let slots =
            if stats::options().wired_envelope && self.layout.stage_assembly.feed_forward(&self) {
                // Preserve at least 24 samples for every period of the top
                // retained sideband. Rejected phase intervals subdivide locally.
                (24. * (1. + 3. * bandwidth / carrier)).ceil() as usize
            } else {
                64
            };
        let step = 1.0 / (carrier * slots as f64);
        let weights = sideband_weights(modulation, carrier);
        let prior = self.accepted.envelope.take().filter(|p| {
            p.carrier == carrier
                && p.modulation == modulation
                && p.end == start
                && p.phases.len() == slots
        });
        let (mut histories, first_slot) = match prior {
            Some(p) => {
                let p = std::sync::Arc::unwrap_or_clone(p);
                (p.phases, p.next_slot)
            }
            None => (vec![VecDeque::new(); slots], 0),
        };
        let horizon = (carrier / (8.0 * bandwidth)).floor().clamp(1.0, 8.0) as usize;
        let forecasts = forecast_weights(&weights, horizon);
        // Carrier and modulator source rows have a linear complex envelope.
        // Detector rows retain all three sidebands. Every reconstructed
        // pair of stages must still pass the original circuit residual.
        let bands = Sidebands::compile(carrier, modulation, horizon);
        let mut carrier_rows = vec![false; self.layout.size];
        if bands.is_some() {
            for (i, branch) in self.branches.iter().enumerate() {
                if matches!(
                    branch.element,
                    Element::Mixer { .. } | Element::SineVoltageSource { .. }
                ) {
                    for &row in self.layout.mappings[i].iter().flatten() {
                        carrier_rows[row] = true;
                    }
                }
            }
        }
        let mut anchors = Vec::new();
        let mut batch_start = 0;
        let mut batch_end = 0;
        let mut batch_error = 0.0_f64;
        let mut batch_cycles = 1;
        let mut worst = 0.0_f64;
        let mut index = 0_usize;
        let mut consecutive_misses = 0;
        let mut forecast_verified = false;
        let mut thermal_stages = Vec::new();
        let wired = self.trying_wired_carrier();
        let bounded_prediction = wired || self.port_window_ready();
        while self.accepted.time_seconds < end {
            checkpoint().await;
            let t = self.accepted.time_seconds;
            // A corrected cycle can invalidate the history. If we cannot
            // lock within two extra cycles, do not warm up for an entire tick.
            if bounded_prediction
                && !forecast_verified
                && (index >= slots * (weights.len() + 2)
                    || (index >= slots
                        && index % slots == 0
                        && histories.iter().all(VecDeque::is_empty)))
            {
                return Err(SolveError::Subdivide(rejected(
                    "Carrier history did not lock",
                )));
            }
            let right = start + (index + 1) as f64 * step;
            let next = end.min(right);
            let h = next - t;
            let times = [t + h / 3.0, next];
            if !(t < times[0] && times[0] < next) {
                return Err(SolveError::Subdivide(rejected(
                    "Unrepresentable envelope stage",
                )));
            }
            let phases = [
                self.phases_after(&self.accepted, h / 3.0).await?,
                self.phases_after(&self.accepted, h).await?,
            ];
            if index >= batch_end {
                let locked = histories
                    .iter()
                    .all(|history| history.len() == weights.len());
                batch_cycles = if locked && batch_error < 0.25 {
                    (2 * batch_cycles).min(horizon)
                } else {
                    1
                };
                batch_start = index;
                batch_end = index + slots * batch_cycles;
                batch_error = 0.0;
                anchors = if locked {
                    progress::envelope_batch();
                    histories.clone()
                } else {
                    Vec::new()
                };
            }
            let slot = (first_slot + index) % slots;
            let mut reconstructed = None;
            let history = &mut histories[slot];
            // A detector knee can repeatedly split one phase bin. Other
            // bins with uninterrupted histories remain independently useful.
            let forecast =
                right <= end && (!anchors.is_empty() || (wired && history.len() == weights.len()));
            if forecast {
                let anchor_history = anchors.get(slot).unwrap_or(history);
                let last = anchor_history.front().unwrap();
                let cycle = if anchors.is_empty() {
                    0
                } else {
                    (index - batch_start) / slots
                };
                let prediction = &forecasts[cycle];
                let mut x: StageValues = std::array::from_fn(|s| {
                    last[s]
                        .iter()
                        .enumerate()
                        .map(|(j, &anchor)| {
                            if let Some(response) = &bands
                                && carrier_rows[j]
                            {
                                return response.predict(
                                    [anchor, anchor_history[1][s][j], anchor_history[2][s][j]],
                                    cycle,
                                );
                            }
                            anchor
                                + anchor_history
                                    .iter()
                                    .zip(prediction)
                                    .map(|(cycle, w)| w * (cycle[s][j] - anchor))
                                    .sum::<f64>()
                        })
                        .collect()
                });
                let validation = progress::timer();
                let thermal_ok = if wired {
                    let n = self.layout.size;
                    thermal_stages.clear();
                    thermal_stages.extend_from_slice(&x[0]);
                    thermal_stages.extend_from_slice(&x[1]);
                    let ok = self
                        .recover_collocation_heat(
                            &self.accepted,
                            h,
                            &mut thermal_stages,
                            Collocation::Radau,
                            |_, _| {},
                        )
                        .is_ok();
                    x[0].copy_from_slice(&thermal_stages[..n]);
                    x[1].copy_from_slice(&thermal_stages[n..]);
                    ok
                } else {
                    true
                };
                let verified = thermal_ok
                    && self
                        .verify_stage_residual(
                            &self.accepted,
                            [&x[0], &x[1]],
                            times,
                            &phases,
                            h,
                            0.1,
                        )
                        .await
                        .unwrap_or(false);
                progress::envelope_validation(validation);
                if verified {
                    let a = dc::point(&self.branches, times[0], &self.layout, &x[0]).await;
                    let b = dc::point(&self.branches, next, &self.layout, &x[1]).await;
                    if let (Ok(a), Ok(b)) = (a, b) {
                        reconstructed = Some([a, b]);
                    }
                }
            }
            if reconstructed.is_some() {
                consecutive_misses = 0;
                stats::count(&stats::RF_HITS);
                progress::carrier_step(true);
            }
            if reconstructed.is_none() && forecast {
                stats::count(&stats::RF_RETRIES);
                consecutive_misses += 1;
                if consecutive_misses >= 3 && bounded_prediction {
                    return Err(SolveError::Subdivide(rejected(
                        "Carrier forecast did not stabilize",
                    )));
                }
                batch_end = index + 1;
                batch_error = 1.0;
            }
            let solved_stages = reconstructed.is_none();
            let attempt = async {
                let points = match reconstructed {
                    Some(points) => points,
                    None => {
                        self.full_radau_stages(&self.accepted, h, times, &phases)
                            .await?
                    }
                };
                let values = points.each_ref().map(|p| self.coordinates_of(p));
                let mut trial = self
                    .finish_game_stage(
                        next,
                        accuracy,
                        points,
                        phases,
                        true,
                        super::Collocation::Radau,
                    )
                    .await?;
                trial.game_stage = solved_stages;
                Ok::<_, SolveError>((values, trial))
            }
            .await;
            let restart = policy.retry_end(t, next, attempt.as_ref().map(|(_, trial)| trial));
            match attempt {
                Ok((values, trial)) if trial.error <= 1.0 => {
                    if history.len() == weights.len() {
                        history.pop_back();
                    }
                    history.push_front(std::sync::Arc::new(values));
                    batch_error = batch_error.max(trial.error);
                    worst = worst.max(trial.error);
                    self.guard_carrier_endpoint(&trial)?;
                    forecast_verified |= !solved_stages;
                    self.commit_owned_candidate(trial.end);
                }
                Err(e) if !e.retryable() => return Err(e),
                _ => {
                    history.clear();
                    batch_end = index + 1;
                    batch_error = 1.0;
                    let mut limit = restart.map_or(h * 0.5, |retry| retry - t);
                    loop {
                        let boundary = next;
                        if self.accepted.time_seconds >= boundary {
                            break;
                        }
                        checkpoint().await;
                        let origin = self.accepted.time_seconds;
                        let target = if policy.backward_euler() {
                            (origin + limit.min(step))
                                .min(boundary)
                                .min(self.accepted.sampler.next_time())
                        } else {
                            (origin + limit).min(boundary)
                        };
                        if target <= origin {
                            return Err(rejected("Unrepresentable carrier recovery").into());
                        }
                        let seed = self.trial_seed(None);
                        let trial = if policy.backward_euler() {
                            seed.backward_euler_trial(target, accuracy, false).await
                        } else {
                            seed.game_stage(target, accuracy).await
                        };
                        if let Some(retry) = policy.retry_end(origin, target, trial.as_ref()) {
                            limit = retry - origin;
                            continue;
                        }
                        match trial {
                            Ok(mut trial) if trial.error <= 1.0 => {
                                trial
                                    .end
                                    .measurements
                                    .prepend_window(&self.accepted.measurements)?;
                                worst = worst.max(trial.error);
                                self.guard_carrier_endpoint(&trial)?;
                                self.commit_owned_candidate(trial.end);
                                limit = (target - origin) * 1.5;
                            }
                            Err(e) if !e.retryable() => return Err(e),
                            _ if target - origin > accuracy.minimum_step => {
                                limit = (0.5 * (target - origin)).max(accuracy.minimum_step);
                            }
                            _ => {
                                return Err(SolveError::Subdivide(rejected(
                                    "Carrier envelope recovery reached minimum step",
                                )));
                            }
                        }
                    }
                }
            }
            index += 1;
        }
        let grid_end = start + index as f64 * step;
        if !policy.backward_euler() && grid_end.to_bits().abs_diff(end.to_bits()) <= 2 {
            self.accepted.envelope = Some(std::sync::Arc::new(EnvelopeHistory {
                carrier,
                modulation,
                end,
                next_slot: (first_slot + index) % slots,
                phases: histories,
            }));
        }
        Ok(Trial::single(self.accepted, worst))
    }
}
