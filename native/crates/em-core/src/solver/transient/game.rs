//! Player-visible error estimates and continuous output of a game collocation step.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint};

#[derive(Clone, Copy)]
pub(crate) enum RetryBoundary {
    CollocationError,
    ProtectionPrefix(f64),
    SmoothRectifier(f64),
    StorageExtremum(f64),
}

fn interpolate_smooth_crossings() -> bool {
    static INTERPOLATE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INTERPOLATE.get_or_init(|| {
        std::env::var("EM_REPLAY_SMOOTH_CROSSINGS").as_deref() == Ok("interpolate")
    })
}

/// Adaptive choice for one domain and input window. Only a completed trial changes it.
#[derive(Clone, Copy, Default)]
pub(crate) enum GameStepPolicy {
    #[default]
    Radau,
    FirstRejection { anchor: f64, end: f64 },
    BackwardEuler { retry_end: f64 },
}

impl GameStepPolicy {
    pub(crate) fn backward_euler(&self) -> bool {
        matches!(self, Self::BackwardEuler { .. })
    }

    pub(crate) fn retry_end(&mut self, anchor: f64, end: f64, result: Result<&Trial, &SolveError>) -> Option<f64> {
        super::super::progress::rejection(if self.backward_euler() { "backward Euler" } else { "adaptive collocation" },
            anchor, end, result);
        if let Self::BackwardEuler { retry_end } = *self {
            // Resume collocation once the BE controller can grow its step (0.9 / sqrt(error) > 1),
            // or when the original retry interval or a DC input jump has settled.
            if result.is_ok_and(|trial| trial.error <= 1.0
                    && (end >= retry_end || trial.end.source_phases.is_empty() || trial.error < 0.81)) {
                *self = Self::Radau;
            }
            return None;
        }
        let previous = match *self {
            Self::FirstRejection { anchor: start, end } if start == anchor => Some(end),
            _ => None,
        };
        if let Ok(trial) = result && trial.error > 1.0 && let Some(boundary) = trial.retry_boundary {
            // First try the ordinary adaptive controller. On a repeated rejection
            // the stored-energy extremum separates returned and absorbed work.
            if matches!(boundary, RetryBoundary::StorageExtremum(_)) && previous.is_none() {
                *self = Self::FirstRejection { anchor, end };
                return None;
            }
            *self = Self::Radau;
            let split = match boundary {
                RetryBoundary::CollocationError => return None,
                RetryBoundary::ProtectionPrefix(time) | RetryBoundary::SmoothRectifier(time)
                    | RetryBoundary::StorageExtremum(time) => time,
            };
            if split > anchor && split < end {
                if matches!(boundary, RetryBoundary::SmoothRectifier(_)) {
                    crate::solver::replay_profile::crossing_retry();
                }
                return Some(split);
            }
            return None;
        }
        match result {
            Err(SolveError::RadauNewton(_)) => {}
            Ok(trial) if trial.game_stage && trial.error > 1.0 => {
                if previous.is_none() {
                    *self = Self::FirstRejection { anchor, end };
                    return None;
                }
            }
            _ => {
                *self = Self::Radau;
                return None;
            }
        }
        *self = Self::BackwardEuler { retry_end: previous.unwrap_or(end) };
        super::super::progress::radau_fallback();
        Some(previous.unwrap_or(end))
    }
}

pub(super) fn dense_bounds(v: f64, u: f64, w: f64) -> (f64, f64) {
    dense_bounds_with(Collocation::Radau, v, u, w)
}

pub(super) fn dense_bounds_with(rule: Collocation, v: f64, u: f64, w: f64) -> (f64, f64) {
    let quadratic = rule.curvature(v, u, w);
    let linear = w - v - quadratic;
    let vertex = -0.5 * linear / quadratic;
    let mut low = v.min(u).min(w);
    let mut high = v.max(u).max(w);
    if (0.0..1.0).contains(&vertex) {
        let extremum = v + vertex * (linear + vertex * quadratic);
        low = low.min(extremum);
        high = high.max(extremum);
    }
    (low, high)
}

impl TransientCircuit {
    pub(crate) fn supports_game_stage(&self) -> bool {
        self.layout.size <= 4 * em_protocol::contract::MAX_BRANCHES
            && self.branches.iter().all(|b| {
                !matches!(
                    b.element,
                    Element::Broadcast(_)
                        | Element::Impulse { .. }
                        | Element::Audio(_)
                        | Element::RadioTransmitter { .. }
                )
            })
    }

    pub(super) async fn game_stage(
        self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let mut coarse = self.collocation_trial(end, accuracy).await?;
        coarse.game_stage = true;
        if !cfg!(feature = "refined-window-observations") || coarse.error > 1.0 {
            return Ok(coarse);
        }

        // Quadrature measures the interpolant. Independent endpoints also
        // constrain its phase and numerical damping after a discontinuity.
        let middle = start + (end - start) * 0.5;
        if middle <= start || middle >= end {
            return Err(SolveError::Subdivide(rejected("No representable midpoint for independent trajectory verification")));
        }
        let first = self.collocation_trial(middle, accuracy).await?;
        if first.end.operating_point.branches.iter().enumerate()
            .any(|(i, point)| self.protection_triggered(i, point))
        {
            // Rerun the first half with its own independent trajectory check.
            // Its quadrature estimate alone cannot certify an event prefix.
            coarse.error = coarse.error.max(2.0);
            coarse.retry_boundary = Some(RetryBoundary::ProtectionPrefix(middle));
            return Ok(coarse);
        }
        let mut second = self.trial_seed(Some(&first.end)).collocation_trial(end, accuracy).await?;
        second.error = second.error.max(first.error);
        for (point, fine) in coarse.end.operating_point.branches.iter().zip(&second.end.operating_point.branches) {
            // Half-step differences estimate integration error in the reading.
            // Reserve three quarters of its published allowance for accumulated
            // trajectory error. Stage residual and storage checks still use
            // the circuit's electrical tolerances.
            for (quantity, value, reference, floor) in [
                ("endpoint voltage (V)", point.voltage, fine.voltage, 0.01),
                ("endpoint current (A)", point.current, fine.current, 1e-6),
            ] {
                let tolerance = 0.25 * (floor + 0.01 * reference.abs());
                let error = (value - reference).abs() / tolerance;
                if error > second.error {
                    second.error = error;
                    super::super::progress::physical_error("collocation endpoints", start, end-start,
                        Some(point.id), quantity, error, Some((value-reference, tolerance, point.voltage, point.current)));
                }
            }
        }
        second.end.measurements.prepend_window(&first.end.measurements)?;
        // A full step and two half steps may agree at their endpoint yet
        // disagree about the interior crest or the resulting junction heat.
        for (i, branch) in self.branches.iter().enumerate() {
            let full = &coarse.end.measurements.branches[i];
            let fine = &second.end.measurements.branches[i];
            let mut compare = |quantity, a: f64, b: f64, allowance: f64| {
                let difference = (a - b).abs();
                let ratio = difference / allowance;
                if ratio > second.error {
                    second.error = ratio;
                    super::super::progress::physical_error("collocation half steps", start, end - start,
                        Some(branch.id), quantity, ratio, Some((a - b, allowance, a, b)));
                }
            };
            compare("peak voltage (V)", full.peak_voltage, fine.peak_voltage, 0.01 + 0.05 * fine.peak_voltage);
            compare("peak current (A)", full.peak_current, fine.peak_current, 1e-6 + 0.05 * fine.peak_current);
            if let Some((thermal, row)) = branch.element.thermal_node() {
                let a = coarse.end.operating_point.branches[i].local_values[row];
                let b = second.end.operating_point.branches[i].local_values[row];
                compare("temperature (K)", a, b, 0.01 + 1e-5 * (thermal.ambient_kelvin + b).abs());
            }
        }
        #[cfg(feature = "refined-window-observations")]
        for (i, ((credit, coarse), fine)) in second.end.integration_budget.branch_credits(self.branches.len())
            .iter_mut().zip(&coarse.end.measurements.branches).zip(&second.end.measurements.branches)
            .enumerate()
        {
            // The two fine intervals already earned their work allowance.
            // Charge the independent trajectory difference once, after joining
            // the prefix. Retrying starts from the accepted seed's balance.
            for (slot, (a, b)) in [
                (coarse.absorbed_joules, fine.absorbed_joules),
                (coarse.returned_joules, fine.returned_joules),
                (coarse.dissipated_joules, fine.dissipated_joules),
                (coarse.torque_seconds, fine.torque_seconds),
            ].into_iter().enumerate() {
                let difference = (a - b).abs();
                let allowance = credit.work[slot];
                let ratio = difference / allowance.max(f64::MIN_POSITIVE);
                let error = if ratio.is_finite() { ratio } else { f64::INFINITY };
                if error > second.error {
                    second.error = error;
                    let quantity = ["absorbed work (J)", "returned work (J)", "dissipation (J)", "torque impulse (N m s)"][slot];
                    super::super::progress::physical_error("collocation half steps", start, end - start,
                        Some(self.branches[i].id), quantity, error, Some((a - b, allowance, a, b)));
                }
                credit.work[slot] = (allowance - difference).max(0.0);
            }
            for (channel, (mean, square, floor)) in [
                (fine.voltage_seconds - coarse.voltage_seconds,
                 fine.voltage_squared_seconds - coarse.voltage_squared_seconds, 0.01),
                (fine.current_seconds - coarse.current_seconds,
                 fine.current_squared_seconds - coarse.current_squared_seconds, 1e-6),
            ].into_iter().enumerate() {
                let error = credit.moments[channel].trajectory_error(credit.seconds, mean, square, floor, 0.03);
                if error > second.error {
                    second.error = error;
                    let quantity = ["window voltage moments", "window current moments"][channel];
                    super::super::progress::physical_error("collocation half steps", start, end - start,
                        Some(self.branches[i].id), quantity, error, None);
                }
            }
        }
        second.game_stage = true;
        second.retry_boundary = first.retry_boundary.or(second.retry_boundary);
        let middle_state = first.end;
        let mut prefix_samples = middle_state.sampler.clone();
        second.end.sampler.commit_samples(&mut prefix_samples);
        // Only the independently verified endpoint can seed event localization.
        Ok(second)
    }

    async fn collocation_trial(&self, end: f64, accuracy: Accuracy) -> Result<Trial, SolveError> {
        super::choke_mode::begin_trial(self);
        let start = self.accepted.time_seconds;
        let h = end - start;
        if !radau::reference_replay() && super::linear_storage::tr_bdf2::enabled()
            && let Some(plan) = self.linear_storage_plan().await?
        {
            match plan.relaxation_trial(self, end, accuracy).await {
                Ok(Some(trial)) => return Ok(trial),
                Ok(None) => {}
                Err(error) if error.retryable() => {}
                Err(error) => return Err(error),
            }
        }
        if !cfg!(feature = "bdf-window-observations") && self.use_lobatto(h) {
            let phases = [self.phases_after(&self.accepted,h*0.5).await?, self.phases_after(&self.accepted,h).await?];
            let times = [start+h*0.5,end];
            if start < times[0] && times[0] < end {
                let result = self.lobatto_stages(&self.accepted,h,times,&phases).await;
                match result {
                    Ok(points) => return self.finish_game_stage(end,accuracy,points,phases,true,Collocation::Lobatto).await,
                    Err(error) if error.retryable() => super::choke_mode::lobatto_fallback(self),
                    Err(error) => return Err(error),
                }
            }
        }
        let stage_time = start + h / 3.0;
        if stage_time <= start || stage_time >= end {
            return Err(SolveError::Subdivide(rejected("Unrepresentable game stage")));
        }
        let phases = [
            self.phases_after(&self.accepted, h / 3.0).await?,
            self.phases_after(&self.accepted, h).await?,
        ];
        #[cfg(feature = "bdf-window-observations")]
        if !radau::reference_replay() {
            return self.bdf_trial([stage_time, end], phases, accuracy).await;
        }
        let points = self.full_radau_stages(&self.accepted, h, [stage_time, end], &phases).await?;
        self.finish_game_stage(end, accuracy, points, phases, true, Collocation::Radau).await
    }

    // A gigaohm meter return can discharge a winding in picoseconds. Keep the
    // adaptive stage abscissae relative to the switch, even on an old world clock.
    pub(super) async fn bridge_floor(&self,end:f64,accuracy:Accuracy) -> Result<Option<Trial>,SolveError> {
        let start = self.accepted.time_seconds;
        let duration = end-start;
        let mut local = self.trial_seed(None);
        let grid_origin = local.accepted.sampler.origin;
        local.accepted.sampler.origin -= start;
        let next_sample = self.accepted.sampler.next_time();
        if next_sample.is_finite() { local.accepted.sampler.aligned_time = Some(next_sample-start); }
        let budget_end = local.accepted.integration_budget.end_seconds;
        local.accepted.integration_budget.end_seconds -= start;
        local.accepted.time_seconds = 0.0;
        local.accepted.measurements.window_start = 0.0;
        let mut limit = duration;
        let mut worst = 0.0_f64;
        for _ in 0..4096 {
            checkpoint().await;
            let left = local.accepted.time_seconds;
            let right = (left+limit).min(duration);
            if right <= left {break;}
            let h = right-left;
            match local.trial_seed(None).game_stage(right,accuracy).await {
                Ok(mut trial) if trial.error <= 1.0 => {
                    if let Some(first) = trial.intermediate.into_iter().find(|state|
                        state.operating_point.branches.iter().enumerate().any(|(i,p)| self.protection_triggered(i,p))) {
                        trial.end = first;
                    }
                    let right = trial.end.time_seconds;
                    let event = trial.end.operating_point.branches.iter().enumerate()
                        .any(|(i,p)| self.protection_triggered(i,p));
                    trial.end.measurements.prepend_window(&local.accepted.measurements)?;
                    trial.end.sampler.commit_samples(&mut local.accepted.sampler);
                    worst = worst.max(trial.error);
                    if right == duration || event {
                        let physical_end = if right == duration {end} else {start+right};
                        if event && physical_end <= start {
                            return Err(super::super::permanent("Cannot order substep protection crossing"));
                        }
                        if physical_end < budget_end {
                            trial.end.integration_budget.end_seconds = budget_end;
                        }
                        trial.end.time_seconds = physical_end;
                        trial.end.measurements.window_start = start;
                        trial.end.sampler.origin = grid_origin;
                        trial.end.sampler.aligned_time = None;
                        for channel in &mut trial.end.sampler.channels {
                            for (time,_) in &mut channel.samples { *time += start; }
                        }
                        return Ok(Some(Trial::single(trial.end,worst)));
                    }
                    local.accepted = trial.end;
                    limit = h*(0.9/trial.error.sqrt()).clamp(0.5,2.0);
                }
                Ok(trial) => limit = h*(0.9/trial.error.sqrt()).clamp(0.1,0.5),
                Err(e) if e.retryable() => limit = 0.5*h,
                Err(e) => return Err(e),
            }
        }
        // Restart the existing paired-step floor solver at the original accepted state.
        Ok(None)
    }

    pub(super) async fn finish_game_stage(
        &self,
        end: f64,
        accuracy: Accuracy,
        points: [dc::DcOperatingPoint; 2],
        phases: [Phases; 2],
        radau: bool,
        rule: Collocation,
    ) -> Result<Trial, SolveError> {
        let start = self.accepted.time_seconds;
        let h = end - start;
        let [a, b] = points;
        let mut budget = self.accepted.integration_budget.clone();
        let observations = &self.layout.game_observations;
        let sampled_ports: std::collections::HashSet<_> = self.accepted.sampler.channels.iter()
            .flat_map(|s| [s.channel.positive, s.channel.negative]).collect();
        let credits = budget.branch_credits(self.branches.len());
        let mut peaks = Vec::with_capacity(self.branches.len());
        #[cfg(feature = "window-observations")]
        let mut squared_readings = Vec::with_capacity(self.branches.len());
        let mut error = 0.0_f64;
        // Compare collocation quadrature with the embedded endpoint trapezoid.
        let mut limiter = (None, "none");
        let mut storage_retry = None;
        let mut physical = None;
        let mut oscillatory = false;
        if radau {
            for mode in &self.layout.chokes.modes {
                if !self.underdamped_choke(mode) { continue; }
                oscillatory = true;
                let i = mode.inductor;
                let old = self.accepted.operating_point.branches[i].voltage;
                let last = b.branches[i].voltage;
                let Some((swing,theta)) = self.choke_swing(mode, rule, h, [old, a.branches[i].voltage, last]) else { continue };
                credits[i].choke_swing_volts[self.choke_terminal(mode)] = swing;
                super::choke_mode::observe(self, mode, rule, h, theta, swing, &a, &b);
                if let Some((defect,allowance)) = self.choke_propagation_error(rule, h, theta, swing) {
                    let score = defect / allowance;
                    if score > error {
                        error = score;
                        limiter = (Some(self.branches[i].id),"oscillatory voltage (V)");
                        physical = Some((defect,allowance,old,last));
                    }
                }
            }
        }
        for (i, branch) in self.branches.iter().enumerate() {
            checkpoint().await;
            let old = &self.accepted.operating_point.branches[i];
            let mut compare = |quantity, low: f64, high: f64, floor: f64, relative: f64| {
                let ratio = (low - high).abs() / (floor + relative * high.abs());
                let score = if ratio.is_finite() { ratio } else { f64::INFINITY };
                if score > error {
                    error = score;
                    limiter = (Some(branch.id), quantity);
                    physical = Some((low - high, floor + relative*high.abs(), old.voltage, old.current));
                }
                score
            };
            let first = &a.branches[i];
            let last = &b.branches[i];
            let peak = |v, u, w| {
                let (min, max) = dense_bounds_with(rule, v, u, w);
                min.abs().max(max.abs())
            };
            peaks.push((
                peak(old.voltage, first.voltage, last.voltage),
                peak(old.current, first.current, last.current),
            ));
            // Subscription changes take effect immediately, even on a reused layout.
            let internal = observations.internal_connections[i]
                && !matches!(branch.element, Element::ThermalResistor(m)
                    if m.trip_kelvin.is_some() || m.coefficient_per_kelvin != 0.0)
                && (sampled_ports.is_empty() || !branch.ports().any(|p| sampled_ports.contains(&p)));
            let moment_relative = if internal { 0.05 } else { 0.03 };
            let peak_relative = if internal { 0.10 } else { 0.05 };
            let credit = &mut credits[i];
            let absolute_share = if observations.magnetic_bridge { f64::from(!credit.initialized) } else { h / 0.05 };
            credit.initialized = true;
            #[cfg(feature = "window-observations")]
            { credit.seconds += h; }
            #[cfg(feature = "window-observations")]
            let mut square_seconds = [0.0; 2];
            for (_channel, ([mean, rms, crest], v, u, w, floor)) in [
                (["mean voltage (V)", "RMS voltage (V)", "peak voltage (V)"], old.voltage, first.voltage, last.voltage, 0.01),
                (["mean current (A)", "RMS current (A)", "peak current (A)"], old.current, first.current, last.current, 1e-6),
            ].into_iter().enumerate() {
                #[cfg(feature = "window-observations")]
                {
                    let (estimates, square) = credit.moments[_channel].advance(h, credit.seconds, [v, u, w], floor, moment_relative, rule);
                    square_seconds[_channel] = square;
                    for (quantity, (defect, remaining)) in [mean, rms].into_iter().zip(estimates) {
                        if remaining < 0.0 || !remaining.is_finite() {
                            compare(quantity, f64::INFINITY, 0.0, 1.0, 0.0);
                        } else {
                            compare(quantity, defect, 0.0, remaining.max(f64::MIN_POSITIVE), 0.0);
                        }
                    }
                }
                #[cfg(not(feature = "window-observations"))]
                {
                    compare(mean, 0.5 * (v + w), rule.mean(v,u,w), floor, moment_relative);
                    compare(rms, ((v*v + v*w + w*w) / 3.0).sqrt(),
                        (rule.mean(v*v,u*u,w*w)).sqrt(), floor, moment_relative);
                }
                compare(crest, v.abs().max(w.abs()), peak(v, u, w), floor, peak_relative);
            }
            #[cfg(feature = "window-observations")]
            squared_readings.push(square_seconds);
            // Spend only previously earned allowance. Candidate-local credits follow the
            // accepted trajectory through rejection, cooperative retries and event bisection.
            let mut integral = |slot: usize, quantity, low: f64, high: f64, magnitude: f64, absolute_floor: f64| {
                // Refined trials spend this allowance when independent full and
                // half-step trajectories have both completed.
                let defect = if cfg!(feature = "refined-window-observations") { 0.0 } else { (low - high).abs() };
                // The absolute allowance belongs to this observation window. An
                // abrupt switch can spend it early. Carry only the unused balance
                // through subsequent accepted intervals.
                let allowance = credit.work[slot] + 0.03 * magnitude
                    + absolute_share * absolute_floor;
                let score = compare(quantity, defect, 0.0, allowance.max(f64::MIN_POSITIVE), 0.0);
                credit.work[slot] = (allowance - defect).max(0.0);
                score
            };
            let quadrature = |v: f64, u: f64, w: f64| (
                h * 0.5 * (v + w), h * rule.mean(v,u,w), h * rule.mean(v.abs(),u.abs(),w.abs())
            );
            let storage = match branch.element {
                Element::Capacitor { farads } => Some((farads, old.voltage, first.voltage, last.voltage)),
                Element::Inductor { henries } => Some((henries, old.current, first.current, last.current)),
                _ => None,
            };
            if let Some((scale, start, stage, end)) = storage {
                let linear = storage_work(scale, start, None, end, rule)?;
                let dense = storage_work(scale, start, Some(stage), end, rule)?;
                let absorbed = integral(0, "absorbed work (J)", linear.0, dense.0, dense.0, accuracy.energy);
                let returned = integral(1, "returned work (J)", linear.1, dense.1, dense.1, accuracy.energy);
                let score = absorbed.max(returned);
                if score > 1.0 && storage_retry.is_none_or(|(old, _)| score > old)
                    && let Some((fraction, _)) = storage_extremum(start, stage, end, rule) {
                    storage_retry = Some((score, fraction));
                }
            } else {
                for (slot, sign, quantity) in [(0, 1.0, "absorbed work (J)"), (1, -1.0, "returned work (J)")] {
                    let [v,u,w] = [old,first,last].map(|p| (sign * p.observed_watts).max(0.0));
                    let (low, high, magnitude) = quadrature(v,u,w);
                    integral(slot, quantity, low, high, magnitude, accuracy.energy);
                }
            }
            let (low, high, magnitude) = quadrature(old.dissipated_watts, first.dissipated_watts, last.dissipated_watts);
            integral(2, "dissipation (J)", low, high, magnitude, accuracy.energy);
            let torque = |p: &dc::BranchOperatingPoint, phase: &Phases| match branch.element {
                Element::AcShaft {
                    k, phase: offset, ..
                } => k * (phase[&branch.clock_id()] + offset).sin() * p.current,
                Element::FieldAcShaft {
                    k, phase: offset, ..
                } => k * (phase[&branch.clock_id()] + offset).sin() * p.local_values[4] * p.current,
                Element::FieldShaft { k, .. } => k * p.local_values[4] * p.current,
                Element::ShaftBoundary {
                    newton_metres_per_ampere: k,
                    ..
                } => k * p.current,
                _ => 0.0,
            };
            let torque_scale = match branch.element {
                Element::AcShaft{k,..} | Element::ShaftBoundary{newton_metres_per_ampere:k,..}=>k.abs(),
                Element::FieldShaft{k,..} | Element::FieldAcShaft{k,..}=>k.abs()*(last.local_values[4].abs()+last.current.abs()+1e-6),
                _=>1.0,
            };
            let torques = [
                torque(old, &self.accepted.source_phases),
                torque(first, &phases[0]),
                torque(last, &phases[1]),
            ];
            let (low, high, magnitude) = quadrature(torques[0], torques[1], torques[2]);
            integral(3, "torque impulse (N m s)", low, high, magnitude, 0.05 * 1e-6 * torque_scale);
            if let Some(farads) = branch.element.capacitance() {
                // The diode current equation subtracts conduction before its charge stamp.
                let displacement = |p: &dc::BranchOperatingPoint| -> Result<f64, Diagnostic> {
                    if matches!(branch.element, Element::Capacitor { .. }) {
                        Ok(p.current)
                    } else {
                        Ok(branch.element.evaluate(&p.local_values, 0.0)?.residual[2])
                    }
                };
                compare("charge (C)",
                    farads * old.voltage + 0.5 * h * (displacement(old)? + displacement(last)?),
                    farads * last.voltage, accuracy.charge, 0.01,
                );
            }
            if let Element::Inductor { henries } = branch.element {
                // Compare independent integrals of d(flux)/dt = voltage. The Radau
                // polynomial already represents quadratic flux exactly for a voltage
                // ramp, even when its interior current differs from a straight chord.
                compare("flux (Wb)",
                    henries * old.current + h * (old.voltage + last.voltage) * 0.5,
                    henries * last.current,
                    accuracy.flux,
                    0.01,
                );
            }
            if let Element::Windings(m) = branch.element {
                let flux = |p: &dc::BranchOperatingPoint| m.fluxes(p.current, p.local_values[4]);
                let (x, y) = flux(old);
                let (a, b) = flux(last);
                let primary = |p: &dc::BranchOperatingPoint| p.voltage - m.primary_ohms * p.current;
                let secondary = |p: &dc::BranchOperatingPoint| {
                    p.local_values[3] - p.local_values[5] - m.secondary_ohms * p.local_values[4]
                };
                compare("primary flux (Wb)", x + h * 0.5 * (primary(old) + primary(last)), a, accuracy.flux, 0.01);
                compare("secondary flux (Wb)", y + h * 0.5 * (secondary(old) + secondary(last)), b, accuracy.flux, 0.01);
            }
            if let Some((m, row)) = branch.element.thermal_node() {
                let rise = last.local_values[row] - old.local_values[row];
                compare("thermal resistance", 0.0, m.coefficient_per_kelvin * rise, 0.01, 0.0);
                if let Some(trip)=m.trip_kelvin {
                    let limit=trip-m.ambient_kelvin;
                    let closest=[old,first,last].iter().map(|p|(limit-p.local_values[row]).abs()).fold(f64::INFINITY,f64::min);
                    let curvature=(first.local_values[row]-old.local_values[row])-rise*rule.node();
                    compare("temperature (K)", 0.0,curvature,accuracy.energy/m.heat_capacity_joules_per_kelvin + 0.01*closest,0.0);
                }
            }
            if let Some((control, output)) = branch.element.control_capacitances()
                && (control > 0.0 || output > 0.0)
            {
                // Row 2 carries +Qgd (or +Qbc), row 4 carries -(Qgs + Qgd).
                // For each stamped row dQ/dt = -residual.
                let before = branch.element.evaluate(&old.local_values, 0.0)?;
                let after = branch.element.evaluate(&last.local_values, 0.0)?;
                let mean = |r: usize| 0.5 * (before.residual[r] + after.residual[r]);
                for (terminal, farads, current) in [(1, control, mean(2) + mean(4)), (0, output, -mean(2))] {
                    let charge = |p: &dc::BranchOperatingPoint| farads * (p.local_values[3] - p.local_values[terminal]);
                    if farads > 0.0 {
                        compare("charge (C)", charge(old) + h * current, charge(last), accuracy.charge, 0.01);
                    }
                }
            }
            if let Element::Regulator(m)=branch.element {
                let row=branch.element.detector_row().unwrap();
                let predicted=old.local_values[row]+(last.local_values[row]-old.local_values[row])*rule.node();
                compare("gain", m.gain(predicted).0,m.gain(first.local_values[row]).0,accuracy.relative,0.01);
            }
            if let Element::Arc(gap) = branch.element
                && !gap.closed
            {
                let [v0, v1, v2] = [old.voltage, first.voltage, last.voltage];
                let [t0, t1, t2] = [
                    old.local_values[3],
                    first.local_values[3],
                    last.local_values[3],
                ];
                let (vmin, vmax) = dense_bounds_with(rule, v0, v1, v2);
                let (tmin, tmax) = dense_bounds_with(rule, t0, t1, t2);
                let min_abs = if vmin <= 0.0 && vmax >= 0.0 {
                    0.0
                } else {
                    vmin.abs().min(vmax.abs())
                };
                let low = gap.ignition_criterion(min_abs, tmin);
                let high = gap.ignition_criterion(vmin.abs().max(vmax.abs()), tmax);
                if high > 0.9 && low < 1.1 {
                    compare("arc criterion", 0.0, high - low, 0.02, 0.0);
                }
            }
            // A quadratic extremum between collocation points may arm and release a contact.
            let protected = match branch.element {
                Element::Relay {
                    active,
                    pickup_volts,
                    dropout_volts,
                    ..
                } => Some((
                    [old.voltage, first.voltage, last.voltage],
                    if active { dropout_volts } else { pickup_volts },
                    active,
                )),
                _ => branch.element.thermal_node().and_then(|(m, r)| {
                    m.trip_kelvin.map(|trip| {
                        (
                            [
                                old.local_values[r],
                                first.local_values[r],
                                last.local_values[r],
                            ],
                            trip - m.ambient_kelvin,
                            false,
                        )
                    })
                }),
            };
            if let Some(([v, u, w], threshold, dropout)) = protected {
                let (low, high) = dense_bounds_with(rule, v, u, w);
                let crossed = if dropout {
                    low <= threshold && high >= -threshold
                } else if matches!(branch.element, Element::Relay { .. }) {
                    high.max(-low) >= threshold
                } else {
                    high >= threshold
                };
                if (self.protection_triggered(i, first) || crossed)
                    && !self.protection_triggered(i, last)
                {
                    return Err(SolveError::Subdivide(rejected(
                        "Resolve interior protection boundary",
                    )));
                }
            }
        }
        let mut sampler = self.accepted.sampler.candidate();
        let wave_error = sampler
            .collocation_interval(start, end, [&self.accepted.operating_point, &a, &b],rule)
            .await?;
        // Both parts of the continuous junction law meet with the same current and
        // conductance. Only the comparison replay needs the old interpolation rule.
        let interpolate = interpolate_smooth_crossings();
        let trace = super::super::progress::tracing_trial_limits();
        let mut earliest: Option<f64> = None;
        let mut crossings = Vec::new();
        if interpolate || trace {
            use crate::solver::replay_profile::{Section, Timer};
            let _scan = Timer::start(Section::Crossing);
            for (i, branch) in self.branches.iter().enumerate() {
                let Element::Rectifier(model) = branch.element else { continue };
                let old = self.accepted.operating_point.branches[i].voltage;
                let stage = a.branches[i].voltage;
                let last = b.branches[i].voltage;
                for (kind, boundary) in [("polarity", 0.0), ("breakdown", -(model.knee_volts + 0.04))] {
                    for (left, right, v0, v1) in [(0.0, rule.node(), old, stage), (rule.node(), 1.0, stage, last)] {
                        let fraction = (boundary - v0) / (v1 - v0);
                        if (0.0..1.0).contains(&fraction) {
                            let offset = h * (left + (right - left) * fraction);
                            let time = start + offset;
                            if trace {
                                crossings.push((branch.id, kind, v1 > v0, h * left, h * right, offset, time));
                            }
                            if time > start && time < end {
                                earliest = Some(earliest.map_or(time, |previous| previous.min(time)));
                            }
                        }
                    }
                }
            }
        }
        let [pa, pb] = phases;
        let (_, mut point) = self
            .settle_radau(&self.accepted, end, h, a, b, pa, pb, None, true, radau, rule)
            .await?;
        let old = self.accepted.energy;
        let mut new = point.energy;
        if !radau {
            // Charge the BDF trajectory's entire work imbalance to its error
            // budget. The Radau quadratic storage damping identity is specific
            // to its collocation equations.
            new.numerical_damping_joules = 0.0;
        }
        let work = new.source_supplied_joules + new.source_absorbed_joules + new.dissipated_joules;
        let defect = new.balance_residual_joules().abs();
        point.energy = old;
        point.energy.stored_joules = new.stored_joules;
        budget.work_roundoff.add_transfers(&mut point.energy, &new);
        if !point.energy.is_finite() {
            return Err(rejected("Non-finite accepted energy total").into());
        }
        for (m, (volts, amperes)) in point.measurements.branches.iter_mut().zip(peaks) {
            m.peak_voltage = m.peak_voltage.max(volts);
            m.peak_current = m.peak_current.max(amperes);
        }
        #[cfg(feature = "window-observations")]
        for ((m, seed), [volts, amps]) in point.measurements.branches.iter_mut()
            .zip(&self.accepted.measurements.branches).zip(squared_readings) {
            m.voltage_squared_seconds = seed.voltage_squared_seconds + volts;
            m.current_squared_seconds = seed.current_squared_seconds + amps;
            if !m.voltage_squared_seconds.is_finite() || !m.current_squared_seconds.is_finite() {
                return Err(rejected("Non-finite collocation RMS integral").into());
            }
        }
        // The caller may still compare or truncate this candidate at the window end.
        // The session clears its budget when it accepts the final prefix.
        point.integration_budget = budget;
        point.sampler = sampler;
        let energy_error = defect / (accuracy.energy + 0.01 * work);
        if wave_error > error { error = wave_error; limiter = (None, "waveform"); physical = None; }
        if energy_error > error { error = energy_error; limiter = (None, "energy (J)"); physical = None; }
        super::super::progress::physical_error(if rule == Collocation::Lobatto { "Lobatto collocation" } else if radau { "Radau collocation" } else { "BDF observations" }, start, h, limiter.0, limiter.1, error, physical);
        let mut trial = Trial::single(point,error);
        if interpolate && let Some(time) = earliest {
            trial.retry_boundary = Some(RetryBoundary::SmoothRectifier(time));
        } else if let Some((score, fraction)) = storage_retry && score == error && score.is_finite() {
            let time = start + h * fraction;
            if time - start >= accuracy.minimum_step && time < end {
                trial.retry_boundary = Some(RetryBoundary::StorageExtremum(time));
            }
        }
        if error > 1.0 && trial.retry_boundary.is_none() && oscillatory {
            // Shrink a resolved collocation trajectory on its physical error.
            // BE would add first-order damping to another mode in the same network.
            trial.retry_boundary = Some(RetryBoundary::CollocationError);
        }
        if error > 1.0 {
            for (id, kind, rising, low, high, offset, time) in crossings {
                eprintln!("smooth_boundary branch={:?} kind={kind} rising={rising} anchor_s={start:.17e} bracket_offset_s=[{low:.17e},{high:.17e}] candidate_offset_s={offset:.17e} candidate_s={time:.17e} limiter={limiter:?} normalized_error={error:.9e}", id.0);
            }
        }
        Ok(trial)
    }
}
