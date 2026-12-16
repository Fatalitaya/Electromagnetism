//! Finalize an embedded collocation trial without modifying the accepted trajectory.
use super::*;
use crate::state::{BranchBudget, RadioPrediction, WindowBudget};
use em_protocol::contract::Id;

mod branch;
mod settlement;

struct Samples<'a> {
    a: &'a dc::DcOperatingPoint,
    b: &'a dc::DcOperatingPoint,
    phases: &'a [Phases; 2],
    game_windows: bool,
    records: Option<&'a [Option<bridge::Record>]>,
    carrier: &'a Carrier<'a>,
    step: Step,
    probes: Option<&'a crate::state::ProbeMap>,
    curves: Option<&'a [[f64; 2]]>,
    magnetic: Option<&'a magnetic::Step>,
    ripple: Option<&'a bridge::Ripple>,
    bridge: Option<&'a bridge::Binding>,
    driven: Option<&'a choke_mode::Propagation>,
    #[cfg(not(feature = "window-observations"))]
    moments: Option<bridge::Moments>,
}

#[derive(Clone, Copy)]
struct Step {
    start: f64,
    end: f64,
    h: f64,
    rule: Collocation,
    radau: bool,
    accuracy: Accuracy,
}

struct Carrier<'a> {
    prior: Option<&'a RadioPrediction>,
    envelope: Option<&'a RadioPrediction>,
    tracking: bool,
    electrical: f64,
    scale_carrier: bool,
    polarity_change: bool,
    carrier_hz: f64,
}

#[derive(Default)]
struct Estimates {
    directional: smallvec::SmallVec<[(usize, [f64; 2]); 8]>,
    #[cfg(not(feature = "window-observations"))]
    current_squares: smallvec::SmallVec<[(usize, f64); 4]>,
    #[cfg(not(feature = "window-observations"))]
    ripple_readings: Vec<(usize, usize, f64, f64)>,
    #[cfg(feature = "window-observations")]
    squared_readings: Vec<[f64; 2]>,
    storage_defect_joules: f64,
    storage_retry: Option<(f64, f64)>,
}

struct Limit {
    error: f64,
    limiter: (Option<Id>, &'static str),
    physical: Option<(f64, f64, f64, f64)>,
    oscillatory: bool,
}

type Crossing = (Id, &'static str, bool, f64, f64, f64, f64);

struct Crossings {
    interpolate: bool,
    earliest: Option<f64>,
    crossings: Vec<Crossing>,
}

impl TransientCircuit {
    pub(super) async fn finish_collocation(
        &self,
        end: f64,
        accuracy: Accuracy,
        points: [dc::DcOperatingPoint; 2],
        phases: [Phases; 2],
        radau: bool,
        rule: Collocation,
        ripple: Option<&bridge::Ripple>,
        magnetic: Option<&magnetic::Step>,
        fitted: Option<&choke_mode::FittedStep>,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let h = end - start;
        let [a, b] = points;

        let step = Step {
            start,
            end,
            h,
            radau,
            rule,
            accuracy,
        };
        let carrier = self.carrier_scale(step, &a, &b);
        let mut budget = self.accepted.integration_budget.clone();
        budget.magnetic = magnetic::History::advance(self, end, rule, accuracy, magnetic);
        let observations = &self.layout.game_observations;
        let bridge = self
            .plans
            .get()
            .filter(|_| self.accepted.sampler.channels.is_empty() && accuracy.gameplay())
            .and_then(|plans| plans.bridge.as_deref());
        let open_bridge = bridge.is_some_and(|binding| !binding.loaded());
        let probes = crate::state::ProbeMap::resolve(
            budget.probes.as_ref(),
            &self.branches,
            &self.accepted.sampler,
        );
        let lobatto = radau && rule == Collocation::Lobatto;
        #[cfg(not(feature = "window-observations"))]
        let moments = ripple
            .filter(|r| r.theta > 0.02 && r.theta <= bridge::SHORT_ANGLE)
            .map(|r| bridge::Moments::new(r.theta));
        let prediction = self.radio_coefficients(step, &a, &b);
        let reconstruction = bridge
            .zip(ripple)
            .filter(|(_, r)| r.theta > bridge::SHORT_ANGLE)
            .map(|(binding, r)| binding.reconstruct(r, self, &a, &b, h))
            .or_else(|| {
                magnetic.map(|s| {
                    bridge::reconstruct(
                        s.theta,
                        s.decay,
                        None,
                        self,
                        &a,
                        &b,
                        h,
                        &s.waves,
                        Some(&s.secondary),
                    )
                })
            });
        let curves = bridge
            .zip(ripple)
            .map(|(b, r)| b.ripple_curvature(r, self.branches.len()));
        let driven = if lobatto
            && accuracy.gameplay()
            && !radau::reference_replay()
            && crate::solver::experiment::options().predictors
            && !cfg!(feature = "window-observations")
            && let [mode] = self.layout.chokes.modes.as_slice()
            && (fitted.is_some()
                || probes
                    .as_ref()
                    .is_none_or(|p| !p.sampled(mode.inductor) && !p.sampled(mode.capacitor)))
        {
            let step = choke_mode::propagate(self, mode, &a, &b, h);
            use crate::solver::experiment as stats;
            stats::count(if step.is_some() {
                &stats::DRIVEN
            } else {
                &stats::DRIVE_RETRY
            });
            step
        } else {
            None
        };
        if fitted.is_some() && driven.is_none() {
            return Err(SolveError::Subdivide(rejected(
                "Refine coupled choke drive",
            )));
        }
        // Standalone qualification uses the same accumulator as the refined replay.
        // Keep instrumented branches and analytically reconstructed waves independent.
        let game_windows = crate::solver::experiment::options().game_windows
            && accuracy.gameplay()
            && !radau::reference_replay()
            // The carrier estimator tracks phase and its own decaying envelope.
            // A signed AC prefix can lose its mean allowance at every zero crossing.
            && !observations.has_mixer
            && ripple.is_none()
            && magnetic.is_none();
        let credits = budget.branch_credits(self.branches.len());
        let mut peaks = self.layout.stage_assembly.take_peaks();

        let mut estimates = Estimates {
            #[cfg(feature = "window-observations")]
            squared_readings: Vec::with_capacity(self.branches.len()),
            ..Estimates::default()
        };
        let mut limit = self.choke_limits(step, &a, &b, credits, fitted, driven.as_ref());
        let samples = Samples {
            a: &a,
            b: &b,
            phases: &phases,
            game_windows,
            records: reconstruction.as_deref(),
            carrier: &carrier,
            step,
            probes: probes.as_deref(),
            curves: curves.as_deref(),
            magnetic,
            ripple,
            bridge,
            driven: driven.as_ref(),
            #[cfg(not(feature = "window-observations"))]
            moments,
        };
        for i in 0..self.branches.len() {
            checkpoint().await;
            self.estimate_branch(
                &samples,
                i,
                &mut credits[i],
                &mut peaks,
                &mut estimates,
                &mut limit,
            )?;
        }
        let mut sampler = self.accepted.sampler.candidate();
        let wave_error = sampler
            .collocation_interval(
                start,
                end,
                [&self.accepted.operating_point, &a, &b],
                rule,
                &self.layout,
            )
            .await?;

        let crossings = self.scan_crossings(step, &a, &b);
        let mut storage_defect_joules = estimates.storage_defect_joules;
        // Radau damping measures the work of the interpolating polynomial.
        // Remove the extra derivative times its conjugate voltage or current
        // to obtain the signed defect of the physical storage equations.
        let ripple_work = ripple.map_or(0.0, |r| {
            r.storage
                .iter()
                .map(|item| {
                    let i = item.branch;
                    let d = item.derivative;
                    let x = |p: &dc::DcOperatingPoint| {
                        if matches!(self.branches[i].element, Element::Inductor { .. }) {
                            p.branches[i].current
                        } else {
                            p.branches[i].voltage
                        }
                    };
                    h * (0.75 * d[0] * x(&a) + 0.25 * d[1] * x(&b))
                })
                .sum::<f64>()
        });
        let ripple_work = ripple_work + magnetic.map_or(0.0, |s| s.work(self, &a, &b, h));
        if let Some(step) = fitted {
            storage_defect_joules -= step.work(&a, &b, h);
        }
        let [pa, pb] = phases;
        let (_, mut point) = self
            .settle_radau(
                &self.accepted,
                end,
                h,
                a,
                b,
                pa,
                pb,
                None,
                true,
                radau,
                rule,
            )
            .await?;

        let (work, defect) = self.settle_work(
            &mut point,
            &mut budget,
            step,
            bridge,
            ripple,
            magnetic,
            ripple_work,
            storage_defect_joules,
            &estimates.directional,
            reconstruction,
        )?;
        let storage_retry = estimates.storage_retry;
        self.publish_readings(&mut point, &mut estimates, driven, &peaks)?;
        self.publish_peaks(&mut budget, step, carrier, prediction, peaks);
        budget.probes = probes;
        point.integration_budget = budget;
        point.sampler = sampler;
        let energy_error = defect / (accuracy.energy + 0.01 * work);

        limit.finish(
            step,
            point,
            crossings,
            storage_retry,
            open_bridge,
            wave_error,
            energy_error,
        )
    }

    fn radio_coefficients(
        &self,
        step: Step,
        a: &dc::DcOperatingPoint,
        b: &dc::DcOperatingPoint,
    ) -> Option<Vec<[f64; 2]>> {
        if step.radau
            && step.rule == Collocation::Lobatto
            && step.accuracy.gameplay()
            && !self.layout.game_observations.mixer_drives.is_empty()
            && !radau::reference_replay()
        {
            // For the quadratic through 0, 1/2 and 1, store its slope at 1
            // and its quadratic coefficient in units of this trial step.
            let mut coefficients = vec![[0.0; 2]; self.layout.size];
            for (i, map) in self.layout.mappings.iter().enumerate() {
                let old = &self.accepted.operating_point.branches[i].local_values;
                for (k, row) in map.iter().enumerate() {
                    if let Some(r) = row {
                        let m = a.branches[i].local_values[k] - old[k];
                        let d = b.branches[i].local_values[k] - old[k];
                        coefficients[*r] = [3.0 * d - 4.0 * m, 2.0 * d - 4.0 * m];
                    }
                }
            }
            Some(coefficients)
        } else {
            None
        }
    }

    fn publish_peaks(
        &self,
        budget: &mut WindowBudget,
        step: Step,
        carrier: Carrier<'_>,
        prediction: Option<Vec<[f64; 2]>>,
        mut peaks: Vec<(f64, f64)>,
    ) {
        let Step { h, end, .. } = step;
        let Carrier {
            prior,
            carrier_hz,
            scale_carrier,
            polarity_change,
            ..
        } = carrier;
        // The caller may still compare or truncate this candidate at the window end.
        // The session clears its budget when it accepts the final prefix.
        // Reuse the candidate peak buffer only after publishing its true
        // maxima to the candidate measurements. Rejected trials discard it.
        if prediction.is_none() {
            self.layout
                .stage_assembly
                .recycle_peaks(std::mem::take(&mut peaks));
        }
        budget.radio_prediction = prediction.map(|coefficients| {
            if let Some(p) = prior {
                let decay = (-h * carrier_hz).exp();
                for ((v, i), &(old_v, old_i)) in peaks.iter_mut().zip(&p.envelope) {
                    *v = v.max(old_v * decay);
                    *i = i.max(old_i * decay);
                }
            }
            std::sync::Arc::new(crate::state::RadioPrediction {
                end,
                step: h,
                coefficients,
                carrier_angle: if self.solve_budget.path == SolvePath::Carrier
                    && scale_carrier
                    && !polarity_change
                    && crate::solver::experiment::options().predictors
                {
                    std::f64::consts::TAU * h * carrier_hz
                } else {
                    0.
                },
                envelope: peaks,
                smooth: scale_carrier && !polarity_change,
            })
        });
    }

    fn carrier_scale(
        &self,
        step: Step,
        a: &dc::DcOperatingPoint,
        b: &dc::DcOperatingPoint,
    ) -> Carrier<'_> {
        let Step {
            start,
            end,
            h,
            rule,
            accuracy,
            ..
        } = step;
        // Lobatto's midpoint resolves a smooth carrier better than its
        // embedded trapezoid. Restrict the wider estimator band to short
        // steps on a continuing trajectory. Tighten it for the last two
        // periods because the delivered endpoint has no cycle averaging.
        let mixers = &self.layout.game_observations.mixer_drives;
        let prior = self
            .accepted
            .integration_budget
            .radio_prediction
            .as_deref()
            .filter(|p| {
                p.end == start && p.envelope.len() == self.branches.len() && h <= 2. * p.step
            });
        let tracking = rule == Collocation::Lobatto
            && !mixers.is_empty()
            && accuracy.gameplay()
            && prior.is_some();
        let remaining = self.accepted.integration_budget.end_seconds - end;
        let frequencies = mixers
            .values()
            .filter_map(|&j| match self.branches[j].element {
                Element::Mixer { hertz, .. } if hertz != 0. => Some(hertz.abs()),
                _ => None,
            });
        let closing = tracking && frequencies.clone().any(|hz| remaining * hz < 2.);
        let carrier = tracking && !closing;
        let factor = if carrier {
            4
        } else {
            crate::solver::experiment::options().electrical
        };
        let mut polarity_change = false;
        let mut scale_carrier = false;
        let mut electrical = if closing { 0.25 } else { 1.0 };
        if factor > 1 && accuracy.gameplay() {
            use crate::solver::experiment as stats;
            // Guard the entire domain. A remote port can change the current
            // seen by a protected component. Never relax the first trial.
            // trial_seed resets measurement windows on every attempt. Credits
            // survive only accepted game stages in the same physical window.
            let safe = self
                .accepted
                .integration_budget
                .credits()
                .first()
                .is_some_and(|c| c.initialized)
                && self.branches.iter().enumerate().all(|(i, branch)| {
                    let old = &self.accepted.operating_point.branches[i];
                    let first = &a.branches[i];
                    let last = &b.branches[i];
                    if carrier && !smooth_carrier_branch(&branch.element, h, old, first, last) {
                        return false;
                    }
                    match branch.element {
                        Element::Relay { .. } | Element::Arc(_) | Element::Impulse { .. } => {
                            return false;
                        }
                        Element::Diode { .. } if !carrier => return false,
                        Element::Insulation(model) => {
                            let (lo, hi) =
                                dense_bounds_with(rule, old.voltage, first.voltage, last.voltage);
                            let margin = f64::from(factor) * accuracy.voltage + (hi - lo).abs();
                            if lo.abs().max(hi.abs()) + margin >= model.withstand_volts {
                                return false;
                            }
                        }
                        Element::Rectifier(model) => {
                            let (lo, hi) =
                                dense_bounds_with(rule, old.voltage, first.voltage, last.voltage);
                            let margin = f64::from(factor) * accuracy.voltage + (hi - lo).abs();
                            let reverse = -model.breakdown();
                            if lo - margin <= reverse && reverse <= hi + margin {
                                return false;
                            }
                            if lo <= margin && hi >= -margin {
                                if !carrier {
                                    return false;
                                }
                                polarity_change = true;
                            }
                        }
                        _ => {}
                    }
                    if let Some((model, row)) = branch.element.thermal_node()
                        && let Some(trip) = model.trip_kelvin
                    {
                        let (lo, hi) = dense_bounds_with(
                            rule,
                            old.local_values[row],
                            first.local_values[row],
                            last.local_values[row],
                        );
                        return hi
                            + 2.0 * (hi - lo).abs()
                            + f64::from(factor) * accuracy.energy
                                / model.heat_capacity_joules_per_kelvin
                            < trip - model.ambient_kelvin;
                    }
                    true
                });
            scale_carrier = safe && carrier;
            if safe && !polarity_change {
                electrical = f64::from(factor);
                stats::count(&stats::RELAXED);
            } else {
                stats::count(&stats::GUARDED);
            }
        }
        // Near zero, the instantaneous mean and stored charge can be
        // arbitrarily small even for a well resolved periodic signal.
        // Use only previously accepted peaks, decayed over a carrier period.
        // Keep the peak, waveform, energy and event tests independent.
        let carrier_hz = frequencies.fold(0.0_f64, f64::max);
        let envelope = prior.filter(|_| scale_carrier && carrier_hz > 0.);

        Carrier {
            prior,
            envelope,
            tracking,
            electrical,
            scale_carrier,
            polarity_change,
            carrier_hz,
        }
    }

    fn choke_limits(
        &self,
        step: Step,
        a: &dc::DcOperatingPoint,
        b: &dc::DcOperatingPoint,
        credits: &mut [BranchBudget],
        fitted: Option<&choke_mode::FittedStep>,
        driven: Option<&choke_mode::Propagation>,
    ) -> Limit {
        let Step {
            start,
            h,
            rule,
            accuracy,
            radau,
            ..
        } = step;
        let mut error = 0.0_f64;
        // Compare collocation quadrature with the embedded endpoint trapezoid.
        let mut limiter = (None, "none");
        let mut physical = None;
        let mut oscillatory = false;
        if radau {
            for mode in &self.layout.chokes.modes {
                if !self.underdamped_choke(mode) {
                    continue;
                }
                oscillatory = true;
                let i = mode.inductor;
                let old = self.accepted.operating_point.branches[i].voltage;
                let last = b.branches[i].voltage;
                let Some((swing, theta)) =
                    self.choke_swing(mode, rule, h, [old, a.branches[i].voltage, last])
                else {
                    continue;
                };
                let terminal = self.choke_terminal(mode);
                let adaptive = accuracy.gameplay() && !radau::reference_replay();
                choke_mode::observe(self, mode, rule, h, theta, swing, adaptive, a, b);
                if crate::solver::experiment::options().predictors {
                    let credit = credits[i].choke_mut(terminal);
                    credit.fit_allowed = fitted.is_some()
                        || (swing > 0.05
                            && driven.is_some_and(|d| {
                                d.voltage_error
                                    < (0.01 + 0.01 * swing) * h
                                        / (self.accepted.integration_budget.end_seconds - start)
                                            .max(h)
                            }));
                }
                if let Some((defect, allowance)) = self.choke_propagation_error(
                    rule,
                    h,
                    theta,
                    swing,
                    credits[i].choke_mut(terminal),
                    adaptive,
                    fitted.and_then(|_| driven.map(|d| d.voltage_error)),
                ) {
                    let score = defect / allowance;
                    if score > error {
                        error = score;
                        limiter = (Some(self.branches[i].id), "oscillatory voltage (V)");
                        physical = Some((defect, allowance, old, last));
                    }
                }
            }
        }

        Limit {
            error,
            limiter,
            physical,
            oscillatory,
        }
    }

    fn scan_crossings(
        &self,
        step: Step,
        a: &dc::DcOperatingPoint,
        b: &dc::DcOperatingPoint,
    ) -> Crossings {
        let Step {
            start,
            end,
            h,
            rule,
            ..
        } = step;
        // The piecewise law is continuous in current. Comparison replays
        // can additionally interpolate its principal conduction boundaries.
        let interpolate = interpolate_smooth_crossings();
        let trace = crate::solver::progress::tracing_trial_limits();
        let mut earliest: Option<f64> = None;
        let mut crossings = Vec::new();
        if interpolate || trace {
            use crate::solver::replay_profile::{Section, Timer};
            let _scan = Timer::start(Section::Crossing);
            for (i, branch) in self.branches.iter().enumerate() {
                let Element::Rectifier(model) = branch.element else {
                    continue;
                };
                let old = self.accepted.operating_point.branches[i].voltage;
                let stage = a.branches[i].voltage;
                let last = b.branches[i].voltage;
                for (kind, boundary) in model.boundaries() {
                    for (left, right, v0, v1) in [
                        (0.0, rule.node(), old, stage),
                        (rule.node(), 1.0, stage, last),
                    ] {
                        let fraction = (boundary - v0) / (v1 - v0);
                        if (0.0..1.0).contains(&fraction) {
                            let offset = h * (left + (right - left) * fraction);
                            let time = start + offset;
                            if trace {
                                crossings.push((
                                    branch.id,
                                    kind,
                                    v1 > v0,
                                    h * left,
                                    h * right,
                                    offset,
                                    time,
                                ));
                            }
                            if time > start && time < end {
                                earliest =
                                    Some(earliest.map_or(time, |previous| previous.min(time)));
                            }
                        }
                    }
                }
            }
        }

        Crossings {
            interpolate,
            earliest,
            crossings,
        }
    }
}

impl Limit {
    fn finish(
        self,
        step: Step,
        point: AcceptedState,
        crossings: Crossings,
        storage_retry: Option<(f64, f64)>,
        open_bridge: bool,
        wave_error: f64,
        energy_error: f64,
    ) -> Result<Trial, SolveError> {
        let Step {
            start,
            end,
            h,
            rule,
            accuracy,
            radau,
        } = step;
        let Limit {
            mut error,
            mut limiter,
            mut physical,
            oscillatory,
        } = self;
        let Crossings {
            interpolate,
            earliest,
            crossings,
        } = crossings;
        if wave_error > error {
            error = wave_error;
            limiter = (None, "waveform");
            physical = None;
        }
        if energy_error > error {
            error = energy_error;
            limiter = (None, "energy (J)");
            physical = None;
        }
        crate::solver::progress::physical_error(
            if rule == Collocation::Lobatto {
                "Lobatto collocation"
            } else if radau {
                "Radau collocation"
            } else {
                "BDF observations"
            },
            start,
            h,
            limiter.0,
            limiter.1,
            error,
            physical,
        );
        crate::solver::replay_profile::collocation_limit(limiter.1, error);
        let mut trial = Trial::single(point, error);
        if interpolate && let Some(time) = earliest {
            trial.retry_boundary = Some(RetryBoundary::SmoothRectifier(time));
        } else if let Some((score, fraction)) = storage_retry
            && score == error
            && score.is_finite()
        {
            let time = start + h * fraction;
            if time - start >= accuracy.minimum_step && time < end {
                trial.retry_boundary = Some(RetryBoundary::StorageExtremum(time));
            }
        }
        // Newton solved both stages. Prefer shrinking the interval on a
        // finite trajectory error. The controller can shrink by 5x, then
        // round down to a binary interval. Reserve at least two clock
        // increments for the interior stage and endpoint on that retry.
        let retry_floor = 10.0 * accuracy.minimum_step.max(start.next_up() - start);
        let can_refine = radau && h > retry_floor && accuracy.gameplay();
        if error > 1.0
            && trial.retry_boundary.is_none()
            && (oscillatory || error.is_finite() && (open_bridge || can_refine))
        {
            trial.retry_boundary = Some(RetryBoundary::CollocationError);
        }
        if error > 1.0 {
            for (id, kind, rising, low, high, offset, time) in crossings {
                eprintln!(
                    "smooth_boundary branch={:?} kind={kind} rising={rising} anchor_s={start:.17e} bracket_offset_s=[{low:.17e},{high:.17e}] candidate_offset_s={offset:.17e} candidate_s={time:.17e} limiter={limiter:?} normalized_error={error:.9e}",
                    id.0
                );
            }
        }
        Ok(trial)
    }
}
