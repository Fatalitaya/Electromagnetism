//! Accepted phase intervals for a periodically driven rectifier domain. Integrals
//! are measured between phase boundaries on the transient trajectory.
use super::*;
use crate::observation::BranchMoments;
use crate::solver::experiment::{self, count};
use crate::solver::{SolveError, cooperative::checkpoint};
use std::sync::{Arc, OnceLock};
mod endpoint;

fn diagnose(reason: &str) {
    if experiment::options().diagnostics {
        eprintln!("cycle reason={reason}");
    }
}

const BINS: usize = 512;
// An unloaded six-pulse bridge has no DC load current to resolve. Record
// 16 bins per commutation sector. Adaptive trials may still subdivide a bin.
const OPEN_BRIDGE_BINS: usize = 96;

#[derive(Clone, Default)]
pub(super) struct History {
    examined: bool,
    recording: Option<Recording>,
}

#[derive(Clone)]
struct Recording {
    origin: f64,
    tick_bins: bool,
    bins: usize,
    step: f64,
    index: u64,
    consecutive: u8,
    verify_prefix: bool,
    verified: bool,
    // Two independently measured responses bound the thermal secant.
    older: Arc<Vec<Arc<Bin>>>,
    thermal_decay: Option<f64>,
    replay_origin: u64,
    // Number of periods between the two measured responses and the
    // maximum validated age before an independent recalibration.
    measurement_gap: u64,
    replay_span: u64,
    correction: Arc<OnceLock<Option<endpoint::Correction>>>,
    previous: Arc<Vec<Arc<Bin>>>,
    current: Arc<Vec<Arc<Bin>>>,
    sums: Arc<Vec<Moments>>,
    qualified_residual: f64,
    pending_damping_joules: f64,
    work_roundoff: crate::state::WorkRoundoff,
}

#[derive(Clone, Default)]
struct Moments {
    volts: f64,
    amps: f64,
    square_volts: f64,
    square_amps: f64,
    peak_volts: f64,
    peak_amps: f64,
    absorbed: f64,
    returned: f64,
    dissipated: f64,
    torque: f64,
    periodicity: crate::observation::periodicity::Periodicity,
    junction_regions: u8,
    last_region: u8,
    transitions: u32,
    commutations: u64,
}

impl Moments {
    fn observe_junction(&mut self, element: &Element, voltage: f64) {
        // Record which parts of the original junction law the accepted trajectory
        // visits. Nearly equal averages can hide a different commutation pattern.
        let region = match element {
            Element::Rectifier(m) => m.region(voltage),
            Element::Insulation(m) if voltage < -m.withstand_volts => 1,
            Element::Insulation(m) if voltage > m.withstand_volts => 4,
            Element::Insulation(_) => 2,
            Element::Diode { .. } if voltage > 0.0 => 2,
            Element::Diode { .. } => 1,
            _ => return,
        };
        if self.last_region != 0 && self.last_region != region {
            self.transitions += 1;
        }
        self.last_region = region;
        self.junction_regions |= region;
    }

    fn append(&mut self, m: &BranchMoments) {
        self.periodicity = m.periodicity;
        if m.commutations != 0 {
            self.commutations = if self.commutations == 0 {
                m.commutations
            } else {
                u64::MAX
            };
        }
        self.volts += m.voltage_seconds;
        self.amps += m.current_seconds;
        self.square_volts += m.voltage_squared_seconds;
        self.square_amps += m.current_squared_seconds;
        self.peak_volts = self.peak_volts.max(m.peak_voltage);
        self.peak_amps = self.peak_amps.max(m.peak_current);
        self.absorbed += m.absorbed_joules;
        self.returned += m.returned_joules;
        self.dissipated += m.dissipated_joules;
        self.torque += m.torque_seconds;
    }

    fn agrees(&self, old: &Self, h: f64, thermal: bool) -> bool {
        self.commutations != u64::MAX
            && self.commutations == old.commutations
            && self.junction_regions == old.junction_regions
            && self.last_region == old.last_region
            && self.transitions == old.transitions
            && close(self.volts, old.volts, 0.002 * h)
            && close(self.amps, old.amps, 2e-7 * h)
            && close(
                self.square_volts.sqrt(),
                old.square_volts.sqrt(),
                0.002 * h.sqrt(),
            )
            && close(
                self.square_amps.sqrt(),
                old.square_amps.sqrt(),
                2e-7 * h.sqrt(),
            )
            // A narrow inductor spike can fall on opposite sides of a
            // refinement boundary. Bound its height independently from RMS.
            && (self.peak_volts - old.peak_volts).abs() <= 0.01 + 0.01 * old.peak_volts
            && (self.peak_amps - old.peak_amps).abs() <= 1e-6 + 0.01 * old.peak_amps
            && close(self.absorbed, old.absorbed, 1e-9)
            && close(self.returned, old.returned, 1e-9)
            && close(self.absorbed - self.returned, old.absorbed - old.returned, 1e-5 * h)
            && (thermal || close(self.dissipated, old.dissipated, 2e-10))
            && close(self.torque, old.torque, 1e-6 * h)
    }
}

fn close(a: f64, b: f64, floor: f64) -> bool {
    (a - b).abs() <= floor + 0.004 * a.abs().max(b.abs())
}

// The voltage/current means and their AC components evolve separately.
// Extrapolating the central moment keeps RMS >= |mean| for near-DC loads.
impl Moments {
    fn forecast(&self, old: &Self, scale: f64, h: f64) -> Option<Self> {
        let fit = |a: f64, b: f64| a + scale * (a - b);
        let signal = |sum: f64, sq: f64, peak: f64, prev: f64, prev_sq: f64, prev_peak: f64| {
            let ac = |s: f64, q: f64| (q - s * s / h).max(0.).sqrt();
            let next = fit(sum, prev);
            let ripple = fit(ac(sum, sq), ac(prev, prev_sq)).max(0.);
            let square = next * next / h + ripple * ripple;
            (next, square, fit(peak, prev_peak).max((square / h).sqrt()))
        };
        let (volts, square_volts, peak_volts) = signal(
            self.volts,
            self.square_volts,
            self.peak_volts,
            old.volts,
            old.square_volts,
            old.peak_volts,
        );
        let (amps, square_amps, peak_amps) = signal(
            self.amps,
            self.square_amps,
            self.peak_amps,
            old.amps,
            old.square_amps,
            old.peak_amps,
        );
        let mut absorbed = fit(self.absorbed, old.absorbed);
        let mut returned = fit(self.returned, old.returned);
        // Near a window edge, a moving zero of power clips a triangular
        // counterflow pulse. Its duration varies to first order in drift
        // and its work varies quadratically. Fit the square root of that
        // small area only when both measured windows contain the pulse.
        // Keep the independently extrapolated signed work invariant.
        let net = absorbed - returned;
        let pulse = |a: f64, b: f64, major: f64, previous_major: f64| {
            if a > 0. && b > 0. && a < 0.01 * major && b < 0.01 * previous_major {
                let root = fit(a.sqrt(), b.sqrt());
                return (root > 0.).then_some(root * root);
            }
            None
        };
        if net > 0.
            && returned >= 0.
            && let Some(work) = pulse(self.returned, old.returned, self.absorbed, old.absorbed)
        {
            returned = work;
            absorbed = net + returned;
        } else if net < 0.
            && absorbed >= 0.
            && let Some(work) = pulse(self.absorbed, old.absorbed, self.returned, old.returned)
        {
            absorbed = work;
            returned = absorbed - net;
        }
        let dissipated = fit(self.dissipated, old.dissipated);
        let torque = fit(self.torque, old.torque);
        if [
            volts,
            amps,
            square_volts,
            square_amps,
            peak_volts,
            peak_amps,
            absorbed,
            returned,
            dissipated,
            torque,
        ]
        .iter()
        .any(|v| !v.is_finite())
            || absorbed < -1e-12
            || returned < -1e-12
            || dissipated < -1e-12
            || self.commutations != old.commutations
            || self.commutations == u64::MAX
            || self.transitions != old.transitions
            || self.junction_regions != old.junction_regions
            || self.last_region != old.last_region
        {
            return None;
        }
        Some(Self {
            volts,
            amps,
            square_volts,
            square_amps,
            peak_volts,
            peak_amps,
            absorbed: absorbed.max(0.),
            returned: returned.max(0.),
            dissipated: dissipated.max(0.),
            torque,
            ..self.clone()
        })
    }
}

struct Bin {
    seconds: f64,
    damping_joules: f64,
    endpoint: Vec<f64>,
    moments: Arc<Vec<Moments>>,
    storage: Vec<f64>,
}

impl Bin {
    fn forecast(&self, old: &Self, scale: f64) -> Option<Self> {
        let fit = |a: f64, b: f64| a + scale * (a - b);
        let coordinates = |a: &[f64], b: &[f64]| {
            a.iter()
                .zip(b)
                .map(|(&x, &y)| fit(x, y))
                .collect::<Vec<_>>()
        };
        let damping_joules = fit(self.damping_joules, old.damping_joules);
        if damping_joules < 0. || !damping_joules.is_finite() {
            return None;
        }
        Some(Self {
            seconds: self.seconds,
            damping_joules,
            endpoint: coordinates(&self.endpoint, &old.endpoint),
            storage: coordinates(&self.storage, &old.storage),
            moments: Arc::new(
                self.moments
                    .iter()
                    .zip(old.moments.iter())
                    .map(|(a, b)| a.forecast(b, scale, self.seconds))
                    .collect::<Option<Vec<_>>>()?,
            ),
        })
    }
}

impl Recording {
    // For thermal coordinates converging as a + b*d^t, the next change
    // divided by the measured change across g periods is
    // d^g * (1-d^age) / (1-d^g). Short geometric sums avoid cancellation
    // for large thermal masses, including d rounded to one.
    fn thermal_scale(&self, age: u64) -> Option<f64> {
        let d = self.thermal_decay?;
        let sum = |n| (0..n).fold(0., |s, _| 1. + d * s);
        Some(d.powi(self.measurement_gap as i32) * sum(age) / sum(self.measurement_gap))
    }

    fn recalibration_index(&self) -> u64 {
        self.replay_origin + self.replay_span * self.bins as u64
    }

    fn boundary(&self, index: u64) -> f64 {
        self.origin + index as f64 * self.step
    }

    // World ticks and the source clock can round the same boundary
    // differently. Keep the requested time and only align the bin index.
    fn at_boundary(&self, index: u64, time: f64) -> bool {
        let grid = self.boundary(index);
        // World ticks may be advanced by repeated addition, whereas this
        // grid is computed by multiplication. Bound accumulated rounding
        // independently of the controller's physical step tolerance.
        let ulps = if self.tick_bins {
            4. + index as f64
        } else {
            4.
        };
        (grid - time).abs() <= (ulps * (grid.next_up() - grid)).min(self.step * 1e-6)
    }

    fn last_bin(&self, t: f64) -> u64 {
        let index = ((t - self.origin) / self.step).floor() as u64;
        if self.at_boundary(index + 1, t) {
            index + 1
        } else if self.at_boundary(index, t) {
            index
        } else if self.boundary(index) > t {
            index.saturating_sub(1)
        } else if self.boundary(index + 1) <= t {
            index + 1
        } else {
            index
        }
    }
}

impl TransientCircuit {
    pub(crate) fn cycle_ready(&self) -> bool {
        self.qualification
            .bridge
            .recording
            .as_ref()
            .is_some_and(|r| r.verified)
    }

    pub(crate) fn discard_cycle(&mut self) {
        if self.cycle_ready() {
            count(&experiment::CYCLE_RETRIES);
            self.qualification.bridge = Default::default();
        }
    }

    /// Align accepted step proposals to the phase grid on a sine-fed bridge.
    /// A plain binary second often leaves a short tail in every phase bin.
    pub(crate) fn grid_step(&self, proposed: f64) -> f64 {
        if self.layout.game_observations.sine_rectifier
            && let Some(r) = &self.qualification.bridge.recording
            && proposed >= r.step
        {
            return r.step;
        }
        let lower = 2.0_f64.powi(proposed.log2().floor() as i32);
        // When available energy can reach a bridge trip, thermal drift can
        // hold a binary step below the controller proposal for many trials.
        // Keep a repeatable intermediate interval without exceeding the proposal.
        if 1.5 * lower <= proposed
            && let Some(binding) = self.plans.get().and_then(|p| p.bridge.as_ref())
            && binding.loaded()
            && !binding.below_trip_energy(self, &self.accepted, proposed)
        {
            return 1.5 * lower;
        }
        lower
    }

    pub(crate) fn cycle_boundary(&self, end: f64) -> f64 {
        let Some(r) = &self.qualification.bridge.recording else {
            return end;
        };
        if !r.verified || !r.at_boundary(r.index, self.accepted.time_seconds) {
            let next = r.boundary(r.index + 1);
            if next <= self.accepted.time_seconds || r.at_boundary(r.index + 1, end) {
                return end;
            }
            return end.min(next);
        }
        let index = r.last_bin(end);
        if r.thermal_decay.is_some() && index > r.recalibration_index() {
            return r.boundary(r.recalibration_index());
        }
        if r.at_boundary(index, end) {
            return end;
        }
        let last = r.boundary(index);
        if last > self.accepted.time_seconds {
            last
        } else {
            end
        }
    }

    pub(super) fn whole_cycle_bins(&self, end: f64) -> bool {
        self.qualification
            .bridge
            .recording
            .as_ref()
            .is_some_and(|r| {
                r.verified
                    && r.at_boundary(r.index, self.accepted.time_seconds)
                    && r.last_bin(end) > r.index
                    && r.at_boundary(r.last_bin(end), end)
            })
    }

    /// Begin recording at an accepted physical boundary. The caller clips the
    /// first transient trial to the first phase bin, including after a restart.
    pub(crate) fn prepare_cycle_history(&mut self, ports: bool) {
        let history = &mut self.qualification.bridge;
        // A tick boundary can split a phase bin. Its leading transient
        // fragment must use the same carry as the complete bins that follow.
        if let Some(r) = history.recording.as_ref().filter(|r| r.verified) {
            self.accepted.integration_budget.work_roundoff = r.work_roundoff;
        }
        if !history.examined {
            history.examined = true;
            // Bin moments certify meter readings. A newly subscribed waveform
            // needs the full transient path to verify samples between bins.
            if !self.accepted.sampler.channels.is_empty() {
                return;
            }
            let mut clock = None;
            let mut junction = false;
            let mut thermal_rate = None;
            let mut common_rate = true;
            for b in self.branches.iter() {
                if let Element::ThermalResistor(m) = b.element
                    && m.coefficient_per_kelvin > 0.
                {
                    let rate = m.conductance_watts_per_kelvin / m.heat_capacity_joules_per_kelvin;
                    common_rate &= thermal_rate.is_none_or(|previous| previous == rate);
                    thermal_rate = Some(rate);
                }
                match b.element {
                    Element::Rectifier(_) | Element::Diode { .. } => junction = true,
                    Element::AcShaft { .. } | Element::SineVoltageSource { .. } => {
                        let hz = b.element.source_clock().unwrap().0.abs();
                        // Independent sine generators retain their own phase clocks.
                        // Equal frequency makes every phase offset periodic on this grid.
                        if hz == 0.0 || clock.is_some_and(|c| c != hz) {
                            return;
                        }
                        clock = Some(hz);
                    }
                    Element::Resistor { .. }
                    | Element::Insulation(_)
                    | Element::ThermalResistor(_)
                    | Element::Windings(_)
                    | Element::Capacitor { .. }
                    | Element::Inductor { .. }
                    | Element::Meter { .. } => {}
                    _ => return,
                }
            }
            let Some(hz) = clock else { return };
            if !junction || self.layout.size > 512 {
                return;
            }
            // With a port integrator the accepted prefix already contains
            // sub-cycle quadrature. Record its moments on the delivery grid.
            // Limit memory to 128 ticks; never round an incommensurate clock.
            let period = (1..=128usize).find(|&k| {
                let turns = k as f64 * 0.05 * hz;
                turns.round() >= 1. && (turns - turns.round()).abs() <= 1e-11
            });
            if ports && period.is_none() {
                diagnose("incommensurate-clock");
                return;
            }
            let bins = if ports {
                period.unwrap()
            } else if self.layout.game_observations.sine_rectifier {
                64
            } else if super::radau::is_open_bridge(&self.branches) {
                OPEN_BRIDGE_BINS
            } else {
                BINS
            };
            let step = if ports {
                0.05
            } else {
                1.0 / (hz * bins as f64)
            };
            let origin = self.accepted.time_seconds;
            if !step.is_finite() || origin + step <= origin {
                return;
            }
            history.recording = Some(Recording {
                origin,
                tick_bins: ports,
                bins,
                step,
                index: 0,
                consecutive: 0,
                verify_prefix: false,
                verified: false,
                older: Default::default(),
                thermal_decay: thermal_rate
                    .filter(|_| ports && common_rate)
                    .map(|rate| (-rate * step * bins as f64).exp()),
                replay_origin: 0,
                measurement_gap: 1,
                replay_span: 3,
                correction: Default::default(),
                previous: Default::default(),
                current: Default::default(),
                sums: Arc::new(vec![Default::default(); self.branches.len()]),
                qualified_residual: 0.0,
                pending_damping_joules: 0.0,
                work_roundoff: Default::default(),
            });
        }
    }

    pub(crate) fn record_cycle_step(&mut self, next: &AcceptedState) {
        let history = &mut self.qualification.bridge;
        let Some(r) = &mut history.recording else {
            return;
        };
        // Carry compensation across consecutive replays. A rejected trial
        // never reaches this point and cannot change the next window's sum.
        r.work_roundoff = next.integration_budget.work_roundoff;
        if r.verified && r.at_boundary(r.index, self.accepted.time_seconds) {
            let last = r.last_bin(next.time_seconds);
            if last > r.index && r.at_boundary(last, next.time_seconds) {
                r.index = last;
                count(&experiment::CYCLE_HITS);
                // Retain both measured anchors for independent validation
                // over one complete new period. Never train on a replay or
                // on the single qualification prefix still in current.
                if r.thermal_decay.is_some() && last >= r.recalibration_index() {
                    diagnose("recalibrate");
                    r.verified = false;
                    r.verify_prefix = false;
                    r.current = Default::default();
                }
                return;
            }
        }
        // Store only the damping measured by the accepted integrator.
        // Never infer dissipation from a balance error during replay.
        if r.tick_bins || self.layout.game_observations.sine_rectifier {
            r.pending_damping_joules += next.energy.numerical_damping_joules
                - self.accepted.energy.numerical_damping_joules;
        }
        for (i, (sum, m)) in Arc::make_mut(&mut r.sums)
            .iter_mut()
            .zip(&next.measurements.branches)
            .enumerate()
        {
            sum.append(m);
            let element = &self.branches[i].element;
            sum.observe_junction(element, self.accepted.operating_point.branches[i].voltage);
            sum.observe_junction(element, next.operating_point.branches[i].voltage);
        }
        if !r.at_boundary(r.index + 1, next.time_seconds) {
            if next.time_seconds < r.boundary(r.index + 1) {
                return;
            }
            diagnose("missed-boundary");
            history.recording = None;
            history.examined = false;
            return;
        }
        let mut endpoint = vec![0.0; self.layout.size];
        let mut storage = Vec::with_capacity(self.branches.len());
        for (i, b) in next.operating_point.branches.iter().enumerate() {
            for (&row, &v) in self.layout.mappings[i].iter().zip(&b.local_values) {
                if let Some(row) = row {
                    endpoint[row] = v;
                }
            }
            storage.push(b.stored_joules);
        }
        let moments = std::mem::replace(
            &mut r.sums,
            Arc::new(vec![Default::default(); self.branches.len()]),
        );
        let seconds = if r.tick_bins {
            r.step
        } else {
            next.time_seconds - (r.origin + r.index as f64 * r.step)
        };
        let bin = Arc::new(Bin {
            seconds,
            damping_joules: std::mem::take(&mut r.pending_damping_joules),
            endpoint,
            moments,
            storage,
        });
        let slot = r.index as usize % r.bins;
        r.index += 1;
        let agrees = |a: &Bin, b: &Bin| {
            a.endpoint
                .iter()
                .zip(&b.endpoint)
                .zip(&self.layout.unknown_units)
                .all(|((&x, &y), u)| match u {
                    crate::model::UnknownUnit::Ampere => close(x, y, 2e-7),
                    crate::model::UnknownUnit::Volt => close(x, y, 0.002),
                    crate::model::UnknownUnit::Kelvin => true,
                    _ => false,
                }) && self.branches.iter().enumerate().all(|(i, branch)| {
                let thermal = branch.element.thermal_node().is_some();
                let valid = (thermal || close(a.storage[i], b.storage[i], 2e-10))
                    && a.moments[i].agrees(&b.moments[i], r.step, thermal);
                if !valid && experiment::options().diagnostics {
                    eprintln!(
                        "cycle mismatch branch={i} commutations={:x}/{:x} storage={}/{} work={}/{} returned={}/{} peaks={}/{} amps={}/{} mean={}/{}",
                        a.moments[i].commutations,
                        b.moments[i].commutations,
                        a.storage[i],
                        b.storage[i],
                        a.moments[i].absorbed,
                        b.moments[i].absorbed,
                        a.moments[i].returned,
                        b.moments[i].returned,
                        a.moments[i].peak_volts,
                        b.moments[i].peak_volts,
                        a.moments[i].peak_amps,
                        b.moments[i].peak_amps,
                        a.moments[i].amps,
                        b.moments[i].amps
                    );
                }
                valid
            })
        };
        if r.verified {
            // Both parts of this bin came from accepted transient steps, possibly
            // in separate requests. Check their combined trajectory before replay resumes.
            if !agrees(&bin, &r.previous[slot]) {
                *history = History::default();
            }
            return;
        }
        Arc::make_mut(&mut r.current).push(bin);
        // Always solve an independent phase bin before enabling replay.
        if !r.verify_prefix && r.current.len() != r.bins {
            return;
        }
        // The prefix belongs to the next period even for a single-bin clock.
        let age = (r.index - 1 - r.replay_origin) / r.bins as u64 + 1;
        let scale = r.thermal_scale(age);
        let passed = r
            .current
            .iter()
            .zip(r.previous.iter())
            .enumerate()
            .all(|(slot, (a, b))| {
                if let Some(scale) = scale {
                    r.older
                        .get(slot)
                        .and_then(|old| b.forecast(old, scale))
                        .is_some_and(|predicted| agrees(a, &predicted))
                } else {
                    agrees(a, b)
                }
            });
        if !passed {
            count(&experiment::CYCLE_MISSES);
            diagnose("phase-response");
        }
        if r.verify_prefix {
            if passed {
                r.verified = true;
                r.qualified_residual = next.energy.balance_residual_joules();
            } else {
                *history = History::default();
            }
            return;
        }
        r.consecutive = if !r.previous.is_empty() && passed {
            r.consecutive.saturating_add(1)
        } else {
            0
        };
        // For fixed resistances and a single sine frequency, the only electrical
        // memory in this topology is capacitor charge. If a whole period
        // returns to the same electrical state within the absolute Newton
        // floors, its trajectory can be checked against the next prefix.
        // Temperature is downstream and is advanced separately in cycle_trial.
        let closes_period = || {
            use crate::model::UnknownUnit;
            if !self.layout.game_observations.sine_rectifier || r.previous.is_empty() {
                return false;
            }
            let first = &r.previous[r.bins - 1];
            let last = &r.current[r.bins - 1];
            let same_endpoint = first
                .endpoint
                .iter()
                .zip(&last.endpoint)
                .zip(&self.layout.unknown_units)
                .all(|((&x, &y), unit)| match unit {
                    UnknownUnit::Ampere | UnknownUnit::Volt => {
                        (x - y).abs() <= unit.absolute_tolerance()
                    }
                    UnknownUnit::Kelvin => true,
                    _ => false,
                });
            same_endpoint
                && self.branches.iter().enumerate().all(|(i, b)| {
                    if let Element::Capacitor { farads } = b.element {
                        let pins = &self.layout.mappings[i];
                        let change = |pin: usize| {
                            pins[pin].map_or(0.0, |row| last.endpoint[row] - first.endpoint[row])
                        };
                        // Also check charge for large capacitors, where the voltage
                        // floor alone may allow significant stored energy to drift.
                        farads * (change(0) - change(1)).abs() <= 1e-15
                            && (last.storage[i] - first.storage[i]).abs()
                                <= Accuracy::GAME_ENERGY_JOULES
                    } else {
                        b.element
                            .thermal_node()
                            .is_none_or(|(m, _)| m.coefficient_per_kelvin == 0.0)
                    }
                })
        };
        r.verify_prefix = r.consecutive >= 3 || (!r.tick_bins && closes_period());
        if r.thermal_decay.is_some() {
            // Advance the horizon only to an age actually checked by a
            // fresh detailed solve. A missed response requires two new
            // consecutive matches before replay can resume.
            if !passed {
                r.replay_span = 3;
            } else if age > 1 {
                r.replay_span = age.min(16);
                diagnose("recalibration-confirmed");
            }
            r.measurement_gap = age;
            r.verify_prefix = r.consecutive >= 2;
            r.older = std::mem::take(&mut r.previous);
        }
        r.replay_origin = r.index;
        r.previous = std::mem::take(&mut r.current);
        r.qualified_residual = next.energy.balance_residual_joules();
    }

    pub(super) async fn cycle_trial(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let r = self.qualification.bridge.recording.as_ref().unwrap();
        let fallback =
            || SolveError::Subdivide(rejected("Periodic bridge requires transient integration"));
        let old = &self.accepted;
        // Peaks and directional energy are recorded for complete bins. Neither is
        // recoverable for a partial interval from those totals and two endpoints.
        if !self.whole_cycle_bins(end) {
            return Err(fallback());
        }
        if !old.sampler.channels.is_empty() {
            return Err(fallback());
        }
        let mut out = old.clone();
        let mut time = old.time_seconds;
        let mut transfers = crate::observation::EnergyLedger::default();
        let mut x = vec![0.0; self.layout.size];
        let mut temperatures: Vec<_> = self
            .branches
            .iter()
            .zip(&old.operating_point.branches)
            .map(|(b, p)| {
                b.element
                    .thermal_node()
                    .map_or(0.0, |(_, j)| p.local_values[j])
            })
            .collect();
        let phases = self.phases_after(old, end - time).await?;
        let mut index = r.index;
        while time < end {
            checkpoint().await;
            let next = if r.at_boundary(index + 1, end) {
                end
            } else {
                r.boundary(index + 1)
            };
            let h = next - time;
            if !r.at_boundary(index, time) || next > end || h <= 0.0 {
                return Err(fallback());
            }
            let slot = index as usize % r.bins;
            let predicted;
            let bin = if r.thermal_decay.is_some() {
                let periods = 1 + (index - r.replay_origin) / r.bins as u64;
                if periods > r.replay_span {
                    return Err(fallback());
                }
                let scale = r.thermal_scale(periods).ok_or_else(fallback)?;
                predicted = r.previous[slot]
                    .forecast(&r.older[slot], scale)
                    .ok_or_else(fallback)?;
                &predicted
            } else {
                &r.previous[slot]
            };
            transfers.numerical_damping_joules += bin.damping_joules * (h / bin.seconds);
            let before = &r.previous[(slot + r.bins - 1) % r.bins].endpoint;
            let after = &bin.endpoint;
            let coordinate = |row: Option<usize>, fraction: f64| {
                row.map_or(0.0, |j| before[j] + fraction * (after[j] - before[j]))
            };
            for (i, (branch, sum)) in self.branches.iter().zip(bin.moments.iter()).enumerate() {
                let map = &self.layout.mappings[i];
                let voltage = |f| coordinate(map[0], f) - coordinate(map[1], f);
                let weight = h / bin.seconds;
                let m = &mut out.measurements.branches[i];
                m.voltage_seconds += sum.volts * weight;
                m.current_seconds += sum.amps * weight;
                m.voltage_squared_seconds += sum.square_volts * weight;
                m.current_squared_seconds += sum.square_amps * weight;
                m.peak_voltage = m.peak_voltage.max(sum.peak_volts);
                m.peak_current = m.peak_current.max(sum.peak_amps);
                if r.tick_bins && sum.periodicity.reading(h).is_some() {
                    // Retain qualified intra-tick zero crossings at this phase.
                    m.periodicity = sum.periodicity;
                } else {
                    m.periodicity.integrate(voltage(0.0), voltage(1.0), h)?;
                }
                m.torque_seconds += sum.torque * weight;
                let (abs, ret) = (sum.absorbed * weight, sum.returned * weight);
                let mut loss = sum.dissipated * weight;
                if let Some((model, row)) = branch.element.thermal_node() {
                    if branch
                        .element
                        .surge_margin(sum.peak_volts, sum.peak_amps)
                        .is_some_and(|margin| margin >= -0.05)
                    {
                        diagnose("surge-margin");
                        return Err(fallback());
                    }
                    let theta = temperatures[i];
                    let capacity = model.heat_capacity_joules_per_kelvin;
                    let cooling = model.conductance_watts_per_kelvin;
                    let upper = theta + h * sum.peak_volts * sum.peak_amps / capacity;
                    if model
                        .trip_kelvin
                        .is_some_and(|t| model.ambient_kelvin + upper >= t)
                    {
                        diagnose("trip-margin");
                        return Err(fallback());
                    }
                    let net = (abs - ret) / h;
                    let change = model.temperature_change(theta, net, h);
                    temperatures[i] += change;
                    loss = (abs - ret - capacity * change).max(0.0);
                    // Positive absorbed power bounds heating from above. Free cooling
                    // bounds the temperature from below throughout this interval.
                    let lower = theta * (-h * cooling / capacity).exp();
                    let reference = [coordinate(map[row], 0.0), coordinate(map[row], 1.0)];
                    // For a thermal forecast the previous measured endpoint
                    // still belongs to the training period. Compare the hot
                    // operating point with this tick's predicted endpoint.
                    let reference = if r.thermal_decay.is_some() {
                        [reference[1]; 2]
                    } else {
                        reference
                    };
                    let drift = (upper - reference[0].min(reference[1]))
                        .abs()
                        .max((lower - reference[0].max(reference[1])).abs());
                    if !temperatures[i].is_finite()
                        || temperatures[i] < 0.0
                        || !drift.is_finite()
                        || model.coefficient_per_kelvin * drift > 0.002
                        || (r.tick_bins
                            && model.coefficient_per_kelvin > 0.
                            && (temperatures[i] - reference[1]).abs() > 0.1)
                    {
                        diagnose("thermal-drift");
                        return Err(fallback());
                    }
                }
                m.record_work(abs, ret, loss);
                transfers.dissipated_joules += loss;
                if matches!(
                    branch.element,
                    Element::AcShaft { .. } | Element::SineVoltageSource { .. }
                ) {
                    transfers.record_external_work(abs, ret);
                }
            }
            if next == end {
                for (j, v) in x.iter_mut().enumerate() {
                    *v = after[j];
                }
            }
            time = next;
            index += 1;
        }
        // Sum the short interval separately from the lifetime counters,
        // just as on the transient path.
        out.integration_budget
            .work_roundoff
            .add_transfers(&mut out.energy, &transfers);
        // Restore the algebraic endpoint from the predicted charge and flux. This also
        // applies the actual hot resistances before a subsequent topology edit.
        for (i, branch) in self.branches.iter().enumerate() {
            if let Some((_, row)) = branch.element.thermal_node() {
                x[self.layout.mappings[i][row].unwrap()] = temperatures[i];
            }
        }
        let correction = r
            .correction
            .get_or_init(|| endpoint::Correction::compile(self, &x));
        let point = if let Some(y) = correction
            .as_ref()
            .and_then(|plan| plan.correct(self, &x, &phases))
        {
            Arc::new(dc::point(&self.branches, end, &self.layout, &y).await?)
        } else {
            diagnose("full-boundary");
            let mut storage = InitialConditions::new();
            for (i, branch) in self.branches.iter().enumerate() {
                let values = self.layout.local(i, &x);
                if let Some((state, _, _)) = branch.element.transfer_storage(
                    Some((&branch.element, &values)),
                    false,
                    None,
                )? {
                    storage.insert(branch.id, state);
                }
            }
            let initialized = Self::initialize_at(
                self.branches.as_ref().clone(),
                Some(&storage),
                end,
                &phases,
                None,
                Some(self.layout.clone()),
            )
            .map_err(|_| fallback())?;
            initialized.accepted.operating_point
        };
        for (i, p) in point.branches.iter().enumerate() {
            let values = self.layout.local(i, &x);
            if !close(p.voltage, values[0] - values[1], 0.005) || !close(p.current, values[2], 5e-7)
            {
                diagnose("boundary-reconstruction");
                return Err(fallback());
            }
        }
        out.energy.stored_joules = point.branches.iter().map(|p| p.stored_joules).sum();
        let electrical: f64 = self
            .branches
            .iter()
            .zip(&point.branches)
            .filter(|(b, _)| b.element.thermal_node().is_none())
            .map(|(_, p)| p.stored_joules)
            .sum();
        // The lifetime balance must also be restorable by the snapshot
        // reader. Never repair a forecast with synthetic heat or work.
        let ledger = &out.energy;
        let scale = ledger.initial_stored_joules
            + ledger.stored_joules
            + ledger.source_supplied_joules
            + ledger.source_absorbed_joules
            + ledger.dissipated_joules
            + ledger.numerical_damping_joules
            + ledger.removed_joules
            + ledger.parameter_work_joules.abs();
        if !out.energy.is_finite()
            || ledger.balance_residual_joules().abs() > Accuracy::GAME_ENERGY_JOULES + 1e-8 * scale
            || (out.energy.balance_residual_joules() - r.qualified_residual).abs()
                > accuracy.energy + accuracy.relative * electrical
        {
            diagnose("energy-ledger");
            return Err(fallback());
        }
        out.operating_point = point.into();
        out.source_phases = phases;
        out.time_seconds = end;
        Ok(Trial::single(out, 0.0))
    }
}
