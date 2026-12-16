//! Player-visible error estimates and continuous output of a game collocation step.
use super::*;
use crate::solver::{SolveError, cooperative::checkpoint};
use crate::topology::ObservationKind;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum SolvePath {
    #[default]
    Detailed,
    Ports,
    Carrier,
    Magnetic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum OperatingMode {
    Idle,
    Dc,
    Ac,
    Periodic,
    #[default]
    Dynamic,
    FaultLocation,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SolveBudget {
    pub(super) mode: OperatingMode,
    pub(crate) accepted_steps: u32,
    pub(super) boundary_until: f64,
    // Only the first trial after reconciliation can see the fast relaxation
    // caused by retiring legacy junction charge or replacing a clamp.
    pub(crate) reconciled_at: Option<f64>,
    pub(super) update_at: Option<f64>,
    // Right-hand operating point already reconciled for a motor drive input.
    pub(crate) motor_input_at: Option<f64>,
    pub(crate) motor_start_at: Option<f64>,
    pub(super) path: SolvePath,
}

impl TransientCircuit {
    // A deterministic workload estimate selects predictors only. The actual
    // deadline, residual checks and protection localization remain independent.
    pub(crate) fn plan_window(&mut self, update: bool, end: f64, suggested: f64) {
        // A 1 GΩ probe can carry a picosecond transient when the topology
        // changes at nonzero flux. Resolve the peak before coarsening.
        self.solve_budget.update_at = update.then_some(self.accepted.time_seconds);
        self.solve_budget.boundary_until = if update
            && self.layout.game_observations.magnetic_bridge
            && !self
                .branches
                .iter()
                .any(|b| matches!(b.element, Element::Relay { .. }))
            && self
                .branches
                .iter()
                .zip(&self.accepted.operating_point.branches)
                .any(|(b, p)| matches!(b.element, Element::Windings(_)) && p.current.abs() > 1e-8)
        {
            self.accepted.time_seconds + 1e-8
        } else {
            0.
        };
        let target_ms = if update { 20 } else { 5 };
        let history = self.solve_budget.accepted_steps;
        let estimated = ((end - self.accepted.time_seconds) / suggested).ceil() as u32;
        let steps = history.max(estimated);
        let cached = self.plans.get().is_some();
        let work = u64::from(steps) * self.layout.size as u64;
        let plan = &self.layout.game_observations;
        let risk = self.branches.iter().enumerate().any(|(i, b)| {
            let p = &self.accepted.operating_point.branches[i];
            matches!(
                b.element,
                Element::Relay { .. } | Element::Arc(_) | Element::Impulse { .. }
            ) || self
                .protection_margin(i, p)
                .is_some_and(|margin| margin >= -0.1)
        });
        let path = if risk || work < target_ms * if cached { 1024 } else { 512 } {
            SolvePath::Detailed
        } else if !plan.mixer_drives.is_empty() {
            SolvePath::Carrier
        } else if plan.magnetic_bridge {
            SolvePath::Magnetic
        } else if plan.has_rectifier {
            SolvePath::Ports
        } else {
            SolvePath::Detailed
        };
        self.solve_budget.path = path;
        if crate::solver::experiment::options().diagnostics {
            eprintln!(
                "solve_path={path:?} target_ms={target_ms} history_steps={history} predicted_steps={steps} cached={cached} protection_risk={risk}"
            );
        }
    }
}

struct GameAccuracy;

impl GameAccuracy {
    const WINDOW_RELATIVE: f64 = 0.005;
    const VOLTS: f64 = 0.01;
    const AMPS: f64 = 1e-6;
    const WATTS: f64 = 1e-5;
}

#[derive(Clone, Copy)]
pub(crate) enum RetryBoundary {
    CollocationError,
    ProtectionPrefix(f64),
    SmoothRectifier(f64),
    StorageExtremum(f64),
}

// An established Lobatto AM trajectory can propose 22.5 degrees per step.
// Allow a small relative margin for subtracting rounded absolute clocks.
// The actual step still has to pass all branch and energy estimates.
pub(super) const CARRIER_SAMPLES: f64 = 16.0;
const CARRIER_FRACTION: f64 = (1.0 + 1e-6) / CARRIER_SAMPLES;

// Domain-wide qualification for the AM quadrature estimate. Protection
// margins, sampled nodes, peaks and the energy ledger retain their checks.
fn smooth_carrier_branch(
    element: &Element,
    h: f64,
    old: &dc::BranchOperatingPoint,
    first: &dc::BranchOperatingPoint,
    last: &dc::BranchOperatingPoint,
) -> bool {
    let rule = Collocation::Lobatto;
    match *element {
        Element::Mixer { hertz, .. } | Element::SineVoltageSource { hertz, .. }
            if h * hertz.abs() <= CARRIER_FRACTION => {}
        Element::ThermalResistor(m) if m.coefficient_per_kelvin == 0.0 => {}
        Element::DcVoltageSource { .. }
        | Element::Capacitor { .. }
        | Element::Inductor { .. }
        | Element::Resistor { .. }
        | Element::AntennaPair { .. }
        | Element::Rectifier(_) => {}
        Element::Insulation(m) => {
            let (lo, hi) = dense_bounds_with(rule, old.voltage, first.voltage, last.voltage);
            if lo.abs().max(hi.abs()) >= m.withstand_volts {
                return false;
            }
        }
        Element::ControlledGain { full_scale, .. } => {
            let ctrl =
                |p: &dc::BranchOperatingPoint| (p.local_values[7] - p.local_values[9]) / full_scale;
            let (lo, hi) = dense_bounds_with(rule, ctrl(old), ctrl(first), ctrl(last));
            if lo <= -1.0 || hi >= 1.0 {
                return false;
            }
        }
        Element::Diode {
            thermal_volts,
            saturation_amperes,
            ..
        } => {
            let (lo, hi) = dense_bounds_with(rule, old.voltage, first.voltage, last.voltage);
            // Large reverse swings are harmless while even peak
            // conduction stays below the current observation floor.
            if hi - lo > 2.0 * thermal_volts
                && hi > 0.0
                && saturation_amperes
                    * crate::model::catalog::junction_exponent(hi / thermal_volts).0
                    > 1e-6
            {
                return false;
            }
        }
        _ => return false,
    }
    true
}

fn interpolate_smooth_crossings() -> bool {
    static INTERPOLATE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INTERPOLATE
        .get_or_init(|| std::env::var("EM_REPLAY_SMOOTH_CROSSINGS").as_deref() == Ok("interpolate"))
}

/// Adaptive choice for one domain and input window. Only a completed trial changes it.
#[derive(Clone, Copy, Default)]
pub(crate) enum GameStepPolicy {
    #[default]
    Radau,
    FirstRejection {
        anchor: f64,
        end: f64,
    },
    BackwardEuler {
        retry_end: f64,
    },
}

impl GameStepPolicy {
    pub(crate) fn backward_euler(&self) -> bool {
        matches!(self, Self::BackwardEuler { .. })
    }

    pub(crate) fn retry_end(
        &mut self,
        anchor: f64,
        end: f64,
        result: Result<&Trial, &SolveError>,
    ) -> Option<f64> {
        super::super::progress::rejection(
            if self.backward_euler() {
                "backward Euler"
            } else {
                "adaptive collocation"
            },
            anchor,
            end,
            result,
        );
        if let Self::BackwardEuler { retry_end } = *self {
            // Resume collocation once the BE controller can grow its step (0.9 / sqrt(error) > 1),
            // or when the original retry interval or a DC input jump has settled.
            if result.is_ok_and(|trial| {
                trial.error <= 1.0
                    && (end >= retry_end
                        || trial.end.source_phases.is_empty()
                        || trial.error < 0.81)
            }) {
                *self = Self::Radau;
            }
            return None;
        }
        let previous = match *self {
            Self::FirstRejection { anchor: start, end } if start == anchor => Some(end),
            _ => None,
        };
        if let Ok(trial) = result
            && trial.error > 1.0
            && let Some(boundary) = trial.retry_boundary
        {
            // First try the ordinary adaptive controller. On a repeated rejection
            // the stored-energy extremum separates returned and absorbed work.
            if matches!(boundary, RetryBoundary::StorageExtremum(_)) && previous.is_none() {
                *self = Self::FirstRejection { anchor, end };
                return None;
            }
            *self = Self::Radau;
            let split = match boundary {
                RetryBoundary::CollocationError => return None,
                RetryBoundary::ProtectionPrefix(time)
                | RetryBoundary::SmoothRectifier(time)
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
        *self = Self::BackwardEuler {
            retry_end: previous.unwrap_or(end),
        };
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
        let check_mode = coarse
            .end
            .integration_budget
            .magnetic
            .as_ref()
            .is_some_and(|m| m.propagating());
        if !(cfg!(feature = "refined-window-observations") || check_mode) || coarse.error > 1.0 {
            return Ok(coarse);
        }

        // Quadrature measures the interpolant. Independent endpoints also
        // constrain its phase and numerical damping after a discontinuity.
        let middle = start + (end - start) * 0.5;
        if middle <= start || middle >= end {
            return Err(SolveError::Subdivide(rejected(
                "No representable midpoint for independent trajectory verification",
            )));
        }
        let first = self.collocation_trial(middle, accuracy).await?;
        if first
            .end
            .operating_point
            .branches
            .iter()
            .enumerate()
            .any(|(i, point)| self.protection_triggered(i, point))
        {
            // Rerun the first half with its own independent trajectory check.
            // Its quadrature estimate alone cannot certify an event prefix.
            coarse.error = coarse.error.max(2.0);
            coarse.retry_boundary = Some(RetryBoundary::ProtectionPrefix(middle));
            return Ok(coarse);
        }
        let mut second = self
            .trial_seed(Some(&first.end))
            .collocation_trial(end, accuracy)
            .await?;
        second.error = second.error.max(first.error);
        for (point, fine) in coarse
            .end
            .operating_point
            .branches
            .iter()
            .zip(&second.end.operating_point.branches)
        {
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
                    super::super::progress::physical_error(
                        "collocation endpoints",
                        start,
                        end - start,
                        Some(point.id),
                        quantity,
                        error,
                        Some((value - reference, tolerance, point.voltage, point.current)),
                    );
                }
            }
        }
        second
            .end
            .measurements
            .prepend_window(&first.end.measurements)?;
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
                    super::super::progress::physical_error(
                        "collocation half steps",
                        start,
                        end - start,
                        Some(branch.id),
                        quantity,
                        ratio,
                        Some((a - b, allowance, a, b)),
                    );
                }
            };
            compare(
                "peak voltage (V)",
                full.peak_voltage,
                fine.peak_voltage,
                0.01 + 0.05 * fine.peak_voltage,
            );
            compare(
                "peak current (A)",
                full.peak_current,
                fine.peak_current,
                1e-6 + 0.05 * fine.peak_current,
            );
            if check_mode {
                let h = end - start;
                for (a, b, floor) in [
                    (
                        full.voltage_seconds,
                        fine.voltage_seconds,
                        GameAccuracy::VOLTS,
                    ),
                    (
                        full.current_seconds,
                        fine.current_seconds,
                        GameAccuracy::AMPS,
                    ),
                    (
                        (full.voltage_squared_seconds * h).sqrt(),
                        (fine.voltage_squared_seconds * h).sqrt(),
                        GameAccuracy::VOLTS,
                    ),
                    (
                        (full.current_squared_seconds * h).sqrt(),
                        (fine.current_squared_seconds * h).sqrt(),
                        GameAccuracy::AMPS,
                    ),
                ] {
                    compare(
                        "magnetic window moments",
                        a,
                        b,
                        h * floor + GameAccuracy::WINDOW_RELATIVE * b.abs(),
                    );
                }
                for (a, b) in [
                    (full.absorbed_joules, fine.absorbed_joules),
                    (full.returned_joules, fine.returned_joules),
                ] {
                    compare(
                        "magnetic work (J)",
                        a,
                        b,
                        accuracy.energy + GameAccuracy::WINDOW_RELATIVE * b,
                    );
                }
            }
            if let Some((thermal, row)) = branch.element.thermal_node() {
                let a = coarse.end.operating_point.branches[i].local_values[row];
                let b = second.end.operating_point.branches[i].local_values[row];
                compare(
                    "temperature (K)",
                    a,
                    b,
                    0.01 + 1e-5 * (thermal.ambient_kelvin + b).abs(),
                );
            }
        }
        #[cfg(feature = "refined-window-observations")]
        for (i, ((credit, coarse), fine)) in second
            .end
            .integration_budget
            .branch_credits(self.branches.len())
            .iter_mut()
            .zip(&coarse.end.measurements.branches)
            .zip(&second.end.measurements.branches)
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
            ]
            .into_iter()
            .enumerate()
            {
                let difference = (a - b).abs();
                let allowance = credit.work[slot];
                let ratio = difference / allowance.max(f64::MIN_POSITIVE);
                let error = if ratio.is_finite() {
                    ratio
                } else {
                    f64::INFINITY
                };
                if error > second.error {
                    second.error = error;
                    let quantity = [
                        "absorbed work (J)",
                        "returned work (J)",
                        "dissipation (J)",
                        "torque impulse (N m s)",
                    ][slot];
                    super::super::progress::physical_error(
                        "collocation half steps",
                        start,
                        end - start,
                        Some(self.branches[i].id),
                        quantity,
                        error,
                        Some((a - b, allowance, a, b)),
                    );
                }
                credit.work[slot] = (allowance - difference).max(0.0);
            }
            for (channel, (mean, square, floor)) in [
                (
                    fine.voltage_seconds - coarse.voltage_seconds,
                    fine.voltage_squared_seconds - coarse.voltage_squared_seconds,
                    0.01,
                ),
                (
                    fine.current_seconds - coarse.current_seconds,
                    fine.current_squared_seconds - coarse.current_squared_seconds,
                    1e-6,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let credit = credit.window.get_or_insert_with(Default::default);
                let error = credit.moments[channel].trajectory_error(
                    credit.seconds,
                    mean,
                    square,
                    floor,
                    0.03,
                );
                if error > second.error {
                    second.error = error;
                    let quantity = ["window voltage moments", "window current moments"][channel];
                    super::super::progress::physical_error(
                        "collocation half steps",
                        start,
                        end - start,
                        Some(self.branches[i].id),
                        quantity,
                        error,
                        None,
                    );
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
        if !radau::reference_replay()
            && super::linear_storage::tr_bdf2::enabled()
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
            let phases = [
                self.phases_after(&self.accepted, h * 0.5).await?,
                self.phases_after(&self.accepted, h).await?,
            ];
            let times = [start + h * 0.5, end];
            if start < times[0] && times[0] < end {
                if let Some(step) = choke_mode::FittedStep::new(self, h, accuracy) {
                    let points = self
                        .radau_stages(
                            &self.accepted,
                            h,
                            times,
                            &phases,
                            radau::StageAssembly::Choke(&step),
                        )
                        .await?;
                    let attempt = self
                        .finish_collocation(
                            end,
                            accuracy,
                            points,
                            phases.clone(),
                            true,
                            Collocation::Lobatto,
                            None,
                            None,
                            Some(&step),
                        )
                        .await;
                    match attempt {
                        Ok(trial) if trial.error > 1. => {}
                        Err(e) if e.retryable() => {}
                        other => return other,
                    }
                }
                let result = self.lobatto_stages(&self.accepted, h, times, &phases).await;
                match result {
                    Ok(points) => {
                        return self
                            .finish_game_stage(
                                end,
                                accuracy,
                                points,
                                phases,
                                true,
                                Collocation::Lobatto,
                            )
                            .await;
                    }
                    Err(error) if error.retryable() => super::choke_mode::lobatto_fallback(self),
                    Err(error) => return Err(error),
                }
            }
        }
        let stage_time = start + h / 3.0;
        if stage_time <= start || stage_time >= end {
            return Err(SolveError::Subdivide(rejected(
                "Unrepresentable game stage",
            )));
        }
        let phases = [
            self.phases_after(&self.accepted, h / 3.0).await?,
            self.phases_after(&self.accepted, h).await?,
        ];
        #[cfg(feature = "bdf-window-observations")]
        if !radau::reference_replay() {
            return self.bdf_trial([stage_time, end], phases, accuracy).await;
        }
        if let Some(step) = magnetic::Step::predict(self, h, accuracy) {
            let points = self
                .radau_stages(
                    &self.accepted,
                    h,
                    [stage_time, end],
                    &phases,
                    radau::StageAssembly::Magnetic(&step),
                )
                .await?;
            if !step.clear(self, &points) {
                return Err(SolveError::Subdivide(rejected(
                    "Resolve magnetic bridge transition",
                )));
            }
            return self
                .finish_collocation(
                    end,
                    accuracy,
                    points,
                    phases,
                    true,
                    Collocation::Radau,
                    None,
                    Some(&step),
                    None,
                )
                .await;
        }
        if accuracy.gameplay()
            && let Some(ripple) = self.bridge_ripple(&self.accepted, h, false)
            && let Some(binding) = self.plans.get().and_then(|p| p.bridge.as_ref())
        {
            if ripple.theta > bridge::SHORT_ANGLE
                && (!ripple.clear || !binding.below_trip_energy(self, &self.accepted, h))
            {
                return Err(SolveError::Subdivide(rejected(
                    "Resolve possible bridge transition before propagating ripple",
                )));
            }
            let candidate = self
                .radau_stages(
                    &self.accepted,
                    h,
                    [stage_time, end],
                    &phases,
                    radau::StageAssembly::Ripple(&ripple),
                )
                .await;
            match candidate {
                Ok(points)
                    if binding.still_conducting(
                        &ripple,
                        &self.accepted.operating_point,
                        &points,
                    ) =>
                {
                    return self
                        .finish_collocation(
                            end,
                            accuracy,
                            points,
                            phases,
                            true,
                            Collocation::Radau,
                            Some(&ripple),
                            None,
                            None,
                        )
                        .await;
                }
                Err(e) if !e.retryable() => return Err(e),
                _ if ripple.theta > bridge::SHORT_ANGLE => {
                    return Err(SolveError::Subdivide(rejected(
                        "Resolve bridge commutation before propagating ripple",
                    )));
                }
                _ => super::super::progress::radau_fallback(),
            }
        }
        let points = self
            .full_radau_stages(&self.accepted, h, [stage_time, end], &phases)
            .await?;
        self.finish_game_stage(end, accuracy, points, phases, true, Collocation::Radau)
            .await
    }

    // A gigaohm meter return can discharge a winding in picoseconds. Keep the
    // adaptive stage abscissae relative to the switch, even on an old world clock.
    pub(super) async fn local_collocation_floor(
        &self,
        end: f64,
        accuracy: Accuracy,
    ) -> Result<Option<Trial>, SolveError> {
        let start = self.accepted.time_seconds;
        let duration = end - start;
        let mut local = self.trial_seed(None);
        let grid_origin = local.accepted.sampler.origin;
        local.accepted.sampler.origin -= start;
        let next_sample = self.accepted.sampler.next_time();
        if next_sample.is_finite() {
            local.accepted.sampler.aligned_time = Some(next_sample - start);
        }
        let budget_end = local.accepted.integration_budget.end_seconds;
        local.accepted.integration_budget.end_seconds -= start;
        local.accepted.time_seconds = 0.0;
        local.accepted.measurements.window_start = 0.0;
        let mut limit = duration;
        let mut worst = 0.0_f64;
        let repeat_steps = self.layout.game_observations.sine_rectifier;
        for _ in 0..4096 {
            checkpoint().await;
            let left = local.accepted.time_seconds;
            // Quantize only the proposal, never the remaining time or the
            // protection endpoint. Repeated steps share passive port factors.
            if repeat_steps && limit < duration - left {
                limit = 2.0_f64.powi(limit.log2().floor() as i32);
            }
            let right = (left + limit).min(duration);
            if right <= left {
                break;
            }
            let h = right - left;
            match local.trial_seed(None).game_stage(right, accuracy).await {
                Ok(mut trial) if trial.error <= 1.0 => {
                    if let Some(first) = trial.intermediate.into_iter().find(|state| {
                        state
                            .operating_point
                            .branches
                            .iter()
                            .enumerate()
                            .any(|(i, p)| self.protection_triggered(i, p))
                    }) {
                        trial.end = first;
                    }
                    let right = trial.end.time_seconds;
                    let event = trial
                        .end
                        .operating_point
                        .branches
                        .iter()
                        .enumerate()
                        .any(|(i, p)| self.protection_triggered(i, p));
                    trial
                        .end
                        .measurements
                        .prepend_window(&local.accepted.measurements)?;
                    trial
                        .end
                        .sampler
                        .commit_samples(&mut local.accepted.sampler);
                    worst = worst.max(trial.error);
                    if right == duration || event {
                        let physical_end = if right == duration {
                            end
                        } else {
                            start + right
                        };
                        if event && physical_end <= start {
                            return Err(super::super::permanent(
                                "Cannot order substep protection crossing",
                            ));
                        }
                        if physical_end < budget_end {
                            trial.end.integration_budget.end_seconds = budget_end;
                        }
                        trial.end.time_seconds = physical_end;
                        trial.end.measurements.window_start = start;
                        trial.end.sampler.origin = grid_origin;
                        trial.end.sampler.aligned_time = None;
                        for channel in &mut trial.end.sampler.channels {
                            for (time, _) in &mut channel.samples {
                                *time += start;
                            }
                        }
                        return Ok(Some(Trial::single(trial.end, worst)));
                    }
                    local.accepted = trial.end;
                    limit = h * (0.9 / trial.error.sqrt()).clamp(0.5, 2.0);
                }
                Ok(trial) => limit = h * (0.9 / trial.error.sqrt()).clamp(0.1, 0.5),
                Err(e) if e.retryable() => limit = 0.5 * h,
                Err(e) => return Err(e),
            }
        }
        // Restart the existing paired-step floor solver at the original accepted state.
        Ok(None)
    }

    // Across a direct gain-to-mixer connection the two conversion
    // ratios multiply. Interpolate this ratio and the load current
    // independently to predict curvature without the interior stage.
    #[cfg(not(feature = "window-observations"))]
    fn current_curvature(
        &self,
        i: usize,
        h: f64,
        points: [&dc::DcOperatingPoint; 2],
        end_phases: &Phases,
        probes: Option<&crate::state::ProbeMap>,
    ) -> Option<f64> {
        use crate::model::catalog::sin_cos;
        let [a, b] = points;
        let branch = &self.branches[i];
        let (j, g0, g1) = match branch.element {
            Element::Mixer { .. } => (i, 1.0, 1.0),
            Element::ControlledGain {
                full_scale,
                bias,
                span,
            } => {
                let &j = self.layout.game_observations.mixer_drives.get(&i)?;
                // Control pins are high impedance. Keep the original
                // estimate on instrumented supply and output terminals.
                if probes.is_some_and(|map| map.power_sampled(i)) {
                    return None;
                }
                // A clipping transition invalidates the linear gain predictor.
                let control = |p: &dc::BranchOperatingPoint| {
                    (p.local_values[7] - p.local_values[9]) / full_scale
                };
                let v = control(&self.accepted.operating_point.branches[i]);
                let w = control(&b.branches[i]);
                if v.abs() > 1.0 || w.abs() > 1.0 || control(&a.branches[i]).abs() > 1.0 {
                    return None;
                }
                (j, bias + span * v, bias + span * w)
            }
            Element::Diode {
                saturation_amperes,
                thermal_volts,
                ..
            } if !self.layout.game_observations.mixer_drives.is_empty()
                && !radau::reference_replay()
                && probes.is_none_or(|map| !map.sampled(i)) =>
            {
                // With linear voltage, the exponential current at the
                // midpoint is the geometric mean of its endpoint values.
                // The displacement current is interpolated separately.
                let v0 = self.accepted.operating_point.branches[i].voltage / thermal_volts;
                let v1 = b.branches[i].voltage / thermal_volts;
                if (v1 - v0).abs() > 3.0 {
                    return None;
                }
                let d = crate::model::catalog::junction_exponent(0.5 * v1).1
                    - crate::model::catalog::junction_exponent(0.5 * v0).1;
                return Some(2.0 * saturation_amperes * d * d);
            }
            _ => return None,
        };
        let mixer = &self.branches[j];
        let Element::Mixer { hertz, ratio, .. } = mixer.element else {
            return None;
        };
        if h * hertz.abs() > CARRIER_FRACTION
            || radau::reference_replay()
            || probes.is_some_and(|map| map.sampled(j))
        {
            return None;
        }
        let clock = mixer.clock_id();
        let start = *self.accepted.source_phases.get(&clock)?;
        let end = *end_phases.get(&clock)?;
        let change = ratio * (g1 * sin_cos(end).1 - g0 * sin_cos(start).1);
        Some(
            -change
                * (b.branches[j].local_values[4]
                    - self.accepted.operating_point.branches[j].local_values[4]),
        )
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
        self.finish_collocation(end, accuracy, points, phases, radau, rule, None, None, None)
            .await
    }

    async fn finish_collocation(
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
        let mut budget = self.accepted.integration_budget.clone();
        budget.magnetic = magnetic::History::advance(self, end, rule, accuracy, magnetic);
        let observations = &self.layout.game_observations;
        let bridge = self
            .plans
            .get()
            .filter(|_| self.accepted.sampler.channels.is_empty() && accuracy.gameplay())
            .and_then(|plans| plans.bridge.as_ref());
        let open_bridge = bridge.is_some_and(|binding| !binding.loaded());
        let probes = crate::state::ProbeMap::resolve(
            budget.probes.as_ref(),
            &self.branches,
            &self.accepted.sampler,
        );
        #[cfg(not(feature = "window-observations"))]
        let mut current_squares = smallvec::SmallVec::<[(usize, f64); 4]>::new();
        // For storage E = s*x^2/2 let m and d be the midpoint and endpoint
        // increments. Substituting the Lobatto IIIA stage equations into
        // Simpson work minus the change in E gives the signed defect below.
        // Evaluate differences, not the large absolute storage energies.
        let lobatto = radau && rule == Collocation::Lobatto;
        #[cfg(not(feature = "window-observations"))]
        let mut ripple_readings = Vec::new();
        #[cfg(not(feature = "window-observations"))]
        let moments = ripple
            .filter(|r| r.theta > 0.02 && r.theta <= bridge::SHORT_ANGLE)
            .map(|r| bridge::Moments::new(r.theta));
        let prediction = if lobatto
            && accuracy.gameplay()
            && !observations.mixer_drives.is_empty()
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
        };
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
        let trapezoid_correction = |i: usize| {
            ripple
                .and_then(|r| r.storage.iter().find(|item| item.branch == i))
                .map_or(0.0, |item| item.trapezoid)
                + magnetic.map_or(0.0, |s| s.trap[i][0])
        };
        let mut storage_defect_joules = 0.0;
        let mut storage_defect = |m: f64, d: f64, initial_rate: f64, storage: f64| {
            storage_defect_joules += (d - 2.0 * m) * (h * initial_rate + storage) / 6.0;
        };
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
        let mut directional = smallvec::SmallVec::<[(usize, [f64; 2]); 8]>::new();
        let credits = budget.branch_credits(self.branches.len());
        let mut peaks = self.layout.stage_assembly.take_peaks();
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
                super::choke_mode::observe(self, mode, rule, h, theta, swing, adaptive, &a, &b);
                if crate::solver::experiment::options().predictors {
                    let credit = credits[i].choke_mut(terminal);
                    credit.fit_allowed = fitted.is_some()
                        || (swing > 0.05
                            && driven.as_ref().is_some_and(|d| {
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
                    fitted.and_then(|_| driven.as_ref().map(|d| d.voltage_error)),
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
        for (i, branch) in self.branches.iter().enumerate() {
            checkpoint().await;
            let old = &self.accepted.operating_point.branches[i];
            let mut compare = |quantity, low: f64, high: f64, floor: f64, relative: f64| {
                let ratio = (low - high).abs() / (floor + relative * high.abs());
                let score = if ratio.is_finite() {
                    ratio
                } else {
                    f64::INFINITY
                };
                if score > error {
                    error = score;
                    limiter = (Some(branch.id), quantity);
                    physical = Some((
                        low - high,
                        floor + relative * high.abs(),
                        old.voltage,
                        old.current,
                    ));
                }
                score
            };
            let first = &a.branches[i];
            let last = &b.branches[i];
            let record = reconstruction.as_ref().and_then(|r| r[i].as_ref());
            let peak = |v, u, w| {
                let (min, max) = dense_bounds_with(rule, v, u, w);
                min.abs().max(max.abs())
            };
            peaks.push((
                peak(old.voltage, first.voltage, last.voltage),
                peak(old.current, first.current, last.current),
            ));
            // Subscription changes take effect immediately, even on a reused layout.
            let sampled = probes.as_ref().is_some_and(|map| map.sampled(i));
            let kind = observations.kinds[i];
            let internal = (kind == ObservationKind::Internal
                || observations.winding_connections[i])
                && !matches!(branch.element, Element::ThermalResistor(m)
                    if m.trip_kelvin.is_some() || m.coefficient_per_kelvin != 0.0)
                && !sampled;
            // Keep the base relative multiplier on instrumented ports.
            let electrical = if electrical > 1.0 && sampled {
                1.0
            } else {
                electrical
            };
            // Near zero crossings use half the recent peak as a scale for
            // moments and storage. Peak and waveform checks stay independent.
            let (recent_volts, recent_amps) = envelope.map_or((0., 0.), |p| {
                let (volts, amps) = p.envelope[i];
                (0.5 * volts, 0.5 * amps)
            });
            let moment_relative = electrical * if internal { 0.05 } else { 0.03 };
            let peak_relative =
                (if tracking { 1.0 } else { electrical }) * if internal { 0.10 } else { 0.05 };
            let credit = &mut credits[i];
            let absolute_share = if observations.magnetic_bridge {
                f64::from(!credit.initialized)
            } else {
                h / 0.05
            };
            credit.initialized = true;
            // AC instruments can lose all signed prefix allowance at a zero
            // crossing. Keep their independent instantaneous and sample checks.
            let load = game_windows && !sampled && kind == ObservationKind::Load;
            let hidden_wire = game_windows && internal && kind == ObservationKind::Internal;
            let windowed = cfg!(feature = "window-observations") || load;
            let mut window = windowed.then(|| {
                let window = credit.window.get_or_insert_with(Default::default);
                window.seconds += h;
                window
            });
            #[cfg(feature = "window-observations")]
            let mut square_seconds = [0.0; 2];
            for (_channel, ([mean, rms, crest], v, u, w, floor)) in [
                (
                    ["mean voltage (V)", "RMS voltage (V)", "peak voltage (V)"],
                    old.voltage,
                    first.voltage,
                    last.voltage,
                    GameAccuracy::VOLTS * electrical,
                ),
                (
                    ["mean current (A)", "RMS current (A)", "peak current (A)"],
                    old.current,
                    first.current,
                    last.current,
                    GameAccuracy::AMPS * electrical,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                if hidden_wire && !cfg!(feature = "window-observations") {
                    // The accepted trajectory still supplies the reading and peak.
                    continue;
                }
                if let Some(credit) = window.as_deref_mut() {
                    let (estimates, square) = credit.moments[_channel].advance(
                        h,
                        credit.seconds,
                        [v, u, w],
                        floor,
                        if load {
                            GameAccuracy::WINDOW_RELATIVE
                        } else {
                            moment_relative
                        },
                        rule,
                    );
                    #[cfg(feature = "window-observations")]
                    {
                        square_seconds[_channel] = square;
                    }
                    #[cfg(not(feature = "window-observations"))]
                    ripple_readings.push((i, _channel, h * rule.mean(v, u, w), square));
                    for (quantity, (defect, remaining)) in [mean, rms].into_iter().zip(estimates) {
                        if remaining < 0.0 || !remaining.is_finite() {
                            compare(quantity, f64::INFINITY, 0.0, 1.0, 0.0);
                        } else {
                            compare(quantity, defect, 0.0, remaining.max(f64::MIN_POSITIVE), 0.0);
                        }
                    }
                    compare(
                        crest,
                        v.abs().max(w.abs()),
                        peak(v, u, w),
                        floor,
                        peak_relative,
                    );
                    continue;
                }
                #[cfg(not(feature = "window-observations"))]
                if let Some(rec) = record.filter(|rec| rec.high[_channel].peak > 0.0) {
                    let low = rec.low[_channel];
                    let high = rec.high[_channel];
                    compare(mean, low.mean, high.mean, floor, moment_relative);
                    compare(
                        rms,
                        low.square.sqrt(),
                        high.square.sqrt(),
                        floor,
                        moment_relative,
                    );
                    compare(crest, low.peak, high.peak, floor, peak_relative);
                    ripple_readings.push((i, _channel, h * high.mean, h * high.square));
                    if _channel == 0 {
                        peaks[i].0 = high.peak;
                    } else {
                        peaks[i].1 = high.peak;
                    }
                    continue;
                }
                let endpoint_peak = v.abs().max(w.abs());
                #[cfg(feature = "window-observations")]
                let low_peak = endpoint_peak;
                #[cfg(not(feature = "window-observations"))]
                let low_peak = {
                    let mut low_peak = endpoint_peak;
                    let mut low_mean = 0.5 * (v + w);
                    let mut low_square = (v * v + v * w + w * w) / 3.0;
                    let mut high_mean = rule.mean(v, u, w);
                    let mut high_square = rule.mean(v * v, u * u, w * w);
                    if let Some(k) = curves
                        .as_ref()
                        .map(|b| b[i][_channel])
                        .filter(|&k| k != 0.0)
                    {
                        if let Some(moments) = &moments {
                            (low_mean, low_square) = moments.integrate(v, w, k);
                            (high_mean, high_square) =
                                moments.integrate(v, w, rule.curvature(v, u, w));
                            ripple_readings.push((i, _channel, h * high_mean, h * high_square));
                        }
                        low_peak = peak(v, v + (w - v) / 3.0 - k * 2.0 / 9.0, w);
                    } else if _channel == 1
                        && radau
                        && accuracy.gameplay()
                        && let Some(k) =
                            self.current_curvature(i, h, [&a, &b], &phases[1], probes.as_deref())
                    {
                        // For y = v + (w-v)t + k t(t-1), integrate y^2 in an
                        // orthogonal basis. Radau weights alone miss cubic
                        // and quartic terms even on an exact quadratic.
                        let square = |mean: f64, k: f64| {
                            mean * mean + (w - v).powi(2) / 12.0 + k * k / 180.0
                        };
                        let node = rule.node();
                        let predicted = v + (w - v) * node + k * node * (node - 1.0);
                        if !observations.mixer_drives.is_empty() {
                            low_peak = peak(v, predicted, w);
                        }
                        low_mean -= k / 6.0;
                        low_square = square(low_mean, k);
                        if !observations.mixer_drives.is_empty() {
                            high_square = square(high_mean, rule.curvature(v, u, w));
                            current_squares.push((i, h * high_square));
                        }
                    }
                    let amplitude = if _channel == 0 {
                        recent_volts
                    } else {
                        recent_amps
                    };
                    let floor = floor + amplitude * moment_relative;
                    compare(mean, low_mean, high_mean, floor, moment_relative);
                    compare(
                        rms,
                        low_square.sqrt(),
                        high_square.sqrt(),
                        floor,
                        moment_relative,
                    );
                    low_peak
                };
                compare(crest, low_peak, peak(v, u, w), floor, peak_relative);
            }
            #[cfg(feature = "window-observations")]
            squared_readings.push(square_seconds);
            // Spend only previously earned allowance. Candidate-local credits follow the
            // accepted trajectory through rejection, cooperative retries and event bisection.
            let mut integral = |slot: usize,
                                quantity,
                                low: f64,
                                high: f64,
                                magnitude: f64,
                                absolute_floor: f64| {
                // Refined trials spend this allowance when independent full and
                // half-step trajectories have both completed.
                let defect = if cfg!(feature = "refined-window-observations") {
                    0.0
                } else {
                    (low - high).abs()
                };
                // The absolute allowance belongs to this observation window. An
                // abrupt switch can spend it early. Carry only the unused balance
                // through subsequent accepted intervals.
                let allowance = credit.work[slot]
                    + if load && slot < 2 {
                        GameAccuracy::WINDOW_RELATIVE * magnitude + h * GameAccuracy::WATTS
                    } else {
                        0.03 * magnitude + absolute_share * absolute_floor
                    };
                let score = compare(quantity, defect, 0.0, allowance.max(f64::MIN_POSITIVE), 0.0);
                credit.work[slot] = (allowance - defect).max(0.0);
                score
            };
            let quadrature = |v: f64, u: f64, w: f64| {
                (
                    h * 0.5 * (v + w),
                    h * rule.mean(v, u, w),
                    h * rule.mean(v.abs(), u.abs(), w.abs()),
                )
            };
            let storage = match branch.element {
                Element::Capacitor { farads } => {
                    Some((farads, old.voltage, first.voltage, last.voltage))
                }
                Element::Inductor { henries } => {
                    Some((henries, old.current, first.current, last.current))
                }
                _ => None,
            };
            if let Some([low, high]) = record.and_then(|r| r.work) {
                integral(
                    0,
                    "absorbed work (J)",
                    low.0,
                    high.0,
                    high.0,
                    accuracy.energy,
                );
                integral(
                    1,
                    "returned work (J)",
                    low.1,
                    high.1,
                    high.1,
                    accuracy.energy,
                );
            } else if let Some((scale, start, stage, end)) = storage {
                let predicted = curves
                    .as_ref()
                    .map(|b| b[i][usize::from(matches!(branch.element, Element::Inductor { .. }))])
                    .filter(|&k| k != 0.0)
                    .map(|k| start + (end - start) / 3.0 - k * 2.0 / 9.0);
                let linear = storage_work(scale, start, predicted, end, rule)?;
                let dense = storage_work(scale, start, Some(stage), end, rule)?;
                let absorbed = integral(
                    0,
                    "absorbed work (J)",
                    linear.0,
                    dense.0,
                    dense.0,
                    accuracy.energy,
                );
                let returned = integral(
                    1,
                    "returned work (J)",
                    linear.1,
                    dense.1,
                    dense.1,
                    accuracy.energy,
                );
                let score = absorbed.max(returned);
                if score > 1.0
                    && storage_retry.is_none_or(|(old, _)| score > old)
                    && let Some((fraction, _)) = storage_extremum(start, stage, end, rule)
                {
                    storage_retry = Some((score, fraction));
                }
            } else if game_windows
                && matches!(
                    branch.element,
                    Element::Windings(_)
                        | Element::AcShaft { .. }
                        | Element::SineVoltageSource { .. }
                        | Element::DcVoltageSource { .. }
                )
            {
                let [v, u, w] = [old, first, last].map(|p| p.observed_watts);
                let low = rule.directional_work(h, [v, v + rule.node() * (w - v), w]);
                let high = rule.directional_work(h, [v, u, w]);
                directional.push((i, high));
                for (slot, name) in ["absorbed work (J)", "returned work (J)"]
                    .into_iter()
                    .enumerate()
                {
                    integral(
                        slot,
                        name,
                        low[slot],
                        high[slot],
                        high[slot],
                        accuracy.energy,
                    );
                }
            } else if !hidden_wire {
                for (slot, sign, quantity) in [
                    (0, 1.0, "absorbed work (J)"),
                    (1, -1.0, "returned work (J)"),
                ] {
                    let [v, u, w] = [old, first, last].map(|p| (sign * p.observed_watts).max(0.0));
                    let (mut low, high, magnitude) = quadrature(v, u, w);
                    if matches!(branch.element, Element::AcShaft { .. })
                        && let Some(curves) = &curves
                    {
                        let predicted = old.current + (last.current - old.current) / 3.0
                            - 2.0 * curves[i][1] / 9.0;
                        let volts = old.voltage + (last.voltage - old.voltage) / 3.0;
                        low = h * rule.mean(v, (sign * volts * predicted).max(0.0), w);
                    }
                    integral(slot, quantity, low, high, magnitude, accuracy.energy);
                }
            }
            let (low, high, magnitude) = quadrature(
                old.dissipated_watts,
                first.dissipated_watts,
                last.dissipated_watts,
            );
            if magnetic.is_some()
                && matches!(branch.element, Element::Resistor { .. })
                && let Some([l, u]) = record.and_then(|r| r.work)
            {
                integral(2, "dissipation (J)", l.0, u.0, u.0, accuracy.energy);
            } else {
                integral(2, "dissipation (J)", low, high, magnitude, accuracy.energy);
            }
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
                Element::AcShaft { k, .. }
                | Element::ShaftBoundary {
                    newton_metres_per_ampere: k,
                    ..
                } => k.abs(),
                Element::FieldShaft { k, .. } | Element::FieldAcShaft { k, .. } => {
                    k.abs() * (last.local_values[4].abs() + last.current.abs() + 1e-6)
                }
                _ => 1.0,
            };
            let torques = [
                torque(old, &self.accepted.source_phases),
                torque(first, &phases[0]),
                torque(last, &phases[1]),
            ];
            let (mut low, mut high, mut magnitude) = quadrature(torques[0], torques[1], torques[2]);
            if let Element::AcShaft { omega, .. } = branch.element
                && omega != 0.0
                && let Some([l, u]) = record.and_then(|r| r.work)
            {
                low = (l.0 - l.1) / omega;
                high = (u.0 - u.1) / omega;
                magnitude = (u.0 + u.1) / omega.abs();
            } else if let Element::AcShaft { k, phase, .. } = branch.element
                && let Some(curves) = &curves
            {
                let predicted =
                    old.current + (last.current - old.current) / 3.0 - 2.0 * curves[i][1] / 9.0;
                let t = k * (phases[0][&branch.clock_id()] + phase).sin() * predicted;
                low = h * rule.mean(torques[0], t, torques[2]);
            }
            integral(
                3,
                "torque impulse (N m s)",
                low,
                high,
                magnitude,
                0.05 * 1e-6 * torque_scale,
            );
            if let Some(farads) = branch.element.capacitance() {
                // The diode current equation subtracts conduction before its charge stamp.
                let displacement = |p: &dc::BranchOperatingPoint| -> Result<f64, Diagnostic> {
                    if matches!(branch.element, Element::Capacitor { .. }) {
                        Ok(p.current)
                    } else if let Some(stamp) = branch.element.passive_stamp(p.voltage, p.current) {
                        Ok(stamp?.constraint)
                    } else {
                        Ok(branch.element.evaluate(&p.local_values, 0.0)?.residual[2])
                    }
                };
                let initial_amps = displacement(old)?;
                if lobatto {
                    let m = first.voltage - old.voltage;
                    let d = last.voltage - old.voltage;
                    storage_defect(m, d, initial_amps, farads * (d - 4.0 * m));
                }
                let charge = farads * old.voltage
                    + 0.5 * h * (initial_amps + displacement(last)?)
                    + trapezoid_correction(i);
                compare(
                    "charge (C)",
                    driven
                        .as_ref()
                        .filter(|m| m.capacitor == i)
                        .map_or(charge, |m| m.charge),
                    farads * last.voltage,
                    (accuracy.charge + 0.01 * farads * recent_volts) * electrical,
                    0.01 * electrical,
                );
            }
            if let Element::Inductor { henries } = branch.element {
                if lobatto {
                    let m = first.current - old.current;
                    let d = last.current - old.current;
                    storage_defect(m, d, old.voltage, henries * (d - 4.0 * m));
                }
                // Compare independent integrals of d(flux)/dt = voltage. The Radau
                // polynomial already represents quadratic flux exactly for a voltage
                // ramp, even when its interior current differs from a straight chord.
                let flux = henries * old.current
                    + h * (old.voltage + last.voltage) * 0.5
                    + trapezoid_correction(i);
                compare(
                    "flux (Wb)",
                    driven
                        .as_ref()
                        .filter(|m| m.inductor == i)
                        .map_or(flux, |m| m.flux),
                    henries * last.current,
                    // Bound the local current floor by the corresponding change
                    // in stored energy, including the quadratic term at zero.
                    {
                        let peak_a = old.current.abs().max(last.current.abs());
                        let base = (accuracy.flux + 0.01 * henries * recent_amps) * electrical;
                        if let Some(binding) = bridge {
                            base.max(bridge::flux_floor(
                                henries,
                                peak_a,
                                accuracy,
                                binding.loaded(),
                            ))
                        } else {
                            base
                        }
                    },
                    0.01 * electrical,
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
                if lobatto {
                    // The quadratic form couples the two currents. Apply the
                    // entire inductance matrix before taking the dot product.
                    let mp = first.current - old.current;
                    let dp = last.current - old.current;
                    let ms = first.local_values[4] - old.local_values[4];
                    let ds = last.local_values[4] - old.local_values[4];
                    let (p, s) = m.fluxes(dp - 4.0 * mp, ds - 4.0 * ms);
                    storage_defect(mp, dp, primary(old), p);
                    storage_defect(ms, ds, secondary(old), s);
                }
                let p = x + h * 0.5 * (primary(old) + primary(last)) + trapezoid_correction(i);
                let s = y
                    + h * 0.5 * (secondary(old) + secondary(last))
                    + magnetic.map_or(0.0, |s| s.trap[i][1]);
                let floor = accuracy.flux * electrical;
                let relative = 0.01 * electrical;
                let mut use_flux = true;
                if radau && observations.magnetic_bridge && accuracy.gameplay() && !sampled {
                    // A common flux defect can be harmless near zero excitation,
                    // but differential flux drives the much smaller leakage inductance.
                    let (dp, ds) = (p - a, s - b);
                    let (ip, is) = m.currents(dp, ds);
                    let energy = dp.abs() * last.current.abs()
                        + ds.abs() * last.local_values[4].abs()
                        + m.energy(ip, is);
                    const CURRENT_LIMIT_AMPS: f64 = 3e-9;
                    let peak = ip.abs().max(is.abs());
                    let flux_error = (dp.abs() / (floor + relative * a.abs()))
                        .max(ds.abs() / (floor + relative * b.abs()));
                    if ip.is_finite()
                        && is.is_finite()
                        && energy.is_finite()
                        && peak <= CURRENT_LIMIT_AMPS
                        && energy <= accuracy.energy
                        && (peak / CURRENT_LIMIT_AMPS).max(energy / accuracy.energy) < flux_error
                    {
                        compare("winding current (A)", peak, 0.0, CURRENT_LIMIT_AMPS, 0.0);
                        compare("winding energy (J)", energy, 0.0, accuracy.energy, 0.0);
                        use_flux = false;
                    }
                }
                if use_flux {
                    compare("primary flux (Wb)", p, a, floor, relative);
                    compare("secondary flux (Wb)", s, b, floor, relative);
                }
            }
            if let Some((m, row)) = branch.element.thermal_node() {
                let rise = last.local_values[row] - old.local_values[row];
                compare(
                    "thermal resistance",
                    0.0,
                    m.coefficient_per_kelvin * rise,
                    0.01,
                    0.0,
                );
                if let Some(trip) = m.trip_kelvin {
                    let limit = trip - m.ambient_kelvin;
                    let closest = [old, first, last]
                        .iter()
                        .map(|p| (limit - p.local_values[row]).abs())
                        .fold(f64::INFINITY, f64::min);
                    let curvature =
                        (first.local_values[row] - old.local_values[row]) - rise * rule.node();
                    compare(
                        "temperature (K)",
                        0.0,
                        curvature,
                        accuracy.energy / m.heat_capacity_joules_per_kelvin + 0.01 * closest,
                        0.0,
                    );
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
                for (terminal, farads, current) in
                    [(1, control, mean(2) + mean(4)), (0, output, -mean(2))]
                {
                    let charge = |p: &dc::BranchOperatingPoint| {
                        farads * (p.local_values[3] - p.local_values[terminal])
                    };
                    if farads > 0.0 {
                        compare(
                            "charge (C)",
                            charge(old) + h * current,
                            charge(last),
                            accuracy.charge * electrical,
                            0.01 * electrical,
                        );
                    }
                }
            }
            if let Element::Regulator(m) = branch.element {
                let row = branch.element.detector_row().unwrap();
                let predicted = old.local_values[row]
                    + (last.local_values[row] - old.local_values[row]) * rule.node();
                compare(
                    "gain",
                    m.gain(predicted).0,
                    m.gain(first.local_values[row]).0,
                    accuracy.relative,
                    0.01,
                );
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
            .collocation_interval(
                start,
                end,
                [&self.accepted.operating_point, &a, &b],
                rule,
                &self.layout,
            )
            .await?;
        // The piecewise law is continuous in current. Comparison replays
        // can additionally interpolate its principal conduction boundaries.
        let interpolate = interpolate_smooth_crossings();
        let trace = super::super::progress::tracing_trial_limits();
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
        let old = self.accepted.energy;
        let mut new = point.energy;
        for (i, [absorbed, returned]) in directional {
            let m = &mut point.measurements.branches[i];
            let prefix = &self.accepted.measurements.branches[i];
            if !matches!(self.branches[i].element, Element::Windings(_)) {
                // Both directions change by the same exchange. Preserve net
                // work and the residual of the coupled storage equations.
                let adjustment = returned - (m.returned_joules - prefix.returned_joules);
                new.record_external_work(adjustment, adjustment);
            }
            m.absorbed_joules = prefix.absorbed_joules + absorbed;
            m.returned_joules = prefix.returned_joules + returned;
            m.total_absorbed_joules = prefix.total_absorbed_joules + absorbed;
            m.total_returned_joules = prefix.total_returned_joules + returned;
            if !m.fields().iter().all(|v| v.is_finite()) {
                return Err(rejected("Non-finite directional work").into());
            }
        }
        if !radau {
            // Charge the BDF trajectory's entire work imbalance to its error
            // budget. The Radau quadratic storage damping identity is specific
            // to its collocation equations.
            new.numerical_damping_joules = 0.0;
        }
        // Replace Radau's two samples of shaft power with the reconstructed
        // signed work. The identical change belongs in the storage defect:
        // the derivative correction above was evaluated at the two nodes.
        let mut source_adjustment = 0.0;
        if let Some(records) = reconstruction {
            for (i, record) in records.into_iter().enumerate() {
                let Some([_, (absorbed, returned)]) = record.and_then(|r| r.work) else {
                    continue;
                };
                let m = &mut point.measurements.branches[i];
                let seed = &self.accepted.measurements.branches[i];
                if let Element::AcShaft { omega, .. } = self.branches[i].element {
                    let da = absorbed - (m.absorbed_joules - seed.absorbed_joules);
                    let dr = returned - (m.returned_joules - seed.returned_joules);
                    source_adjustment += dr - da;
                    new.record_external_work(da, dr);
                    if omega != 0.0 {
                        m.torque_seconds = seed.torque_seconds + (absorbed - returned) / omega;
                    }
                }
                if magnetic.is_some()
                    && matches!(self.branches[i].element, Element::Resistor { .. })
                {
                    let change = absorbed - (m.dissipated_joules - seed.dissipated_joules);
                    new.dissipated_joules += change;
                    source_adjustment -= change;
                    m.dissipated_joules = seed.dissipated_joules + absorbed;
                    m.total_dissipated_joules = seed.total_dissipated_joules + absorbed;
                }
                m.absorbed_joules = seed.absorbed_joules + absorbed;
                m.returned_joules = seed.returned_joules + returned;
                m.total_absorbed_joules = seed.total_absorbed_joules + absorbed;
                m.total_returned_joules = seed.total_returned_joules + returned;
                if !m.fields().iter().all(|v| v.is_finite()) || !m.torque_seconds.is_finite() {
                    return Err(rejected("Non-finite bridge work").into());
                }
            }
        }
        if ripple.is_some() || magnetic.is_some() {
            storage_defect_joules = new.numerical_damping_joules - ripple_work + source_adjustment;
            new.numerical_damping_joules = 0.0;
        }
        let work = new.source_supplied_joules + new.source_absorbed_joules + new.dissipated_joules;
        let defect = new.balance_residual_joules().abs();
        // Between commutations the fitted stages and the ordinary Radau
        // stages belong to the same physical window. Accumulate both kinds
        // of storage defect before separating net losses from gains.
        let loaded_radau = radau && !lobatto && bridge.is_some_and(|b| b.loaded());
        if loaded_radau && ripple.is_none() {
            storage_defect_joules = new.numerical_damping_joules;
        }
        if lobatto || loaded_radau || magnetic.is_some() {
            // Keep the independent step check above. Only net losses in this
            // candidate window count as damping. A gain remains visible in
            // the ledger and cannot undo damping from an earlier window.
            let previous = budget.collocation_defect_joules;
            let total = previous + storage_defect_joules;
            if !total.is_finite() {
                return Err(rejected("Non-finite collocation storage work").into());
            }
            new.numerical_damping_joules = total.max(0.0) - previous.max(0.0);
            budget.collocation_defect_joules = total;
        }
        point.energy = old;
        point.energy.stored_joules = new.stored_joules;
        budget.work_roundoff.add_transfers(&mut point.energy, &new);
        if !point.energy.is_finite() {
            return Err(rejected("Non-finite accepted energy total").into());
        }
        #[cfg(not(feature = "window-observations"))]
        if let Some(m) = driven {
            ripple_readings.push((m.inductor, 1, m.amp_seconds, m.square_amps_seconds));
        }
        #[cfg(not(feature = "window-observations"))]
        for (i, square) in current_squares {
            let total = self.accepted.measurements.branches[i].current_squared_seconds + square;
            if !total.is_finite() {
                return Err(rejected("Non-finite current integral").into());
            }
            point.measurements.branches[i].current_squared_seconds = total;
        }
        #[cfg(not(feature = "window-observations"))]
        for (i, ch, mean, square) in ripple_readings {
            if !mean.is_finite() || !square.is_finite() {
                return Err(rejected("Non-finite ripple moments").into());
            }
            let m = &mut point.measurements.branches[i];
            let seed = &self.accepted.measurements.branches[i];
            if ch == 0 {
                m.voltage_seconds = seed.voltage_seconds + mean;
                m.voltage_squared_seconds = seed.voltage_squared_seconds + square;
            } else {
                m.current_seconds = seed.current_seconds + mean;
                m.current_squared_seconds = seed.current_squared_seconds + square;
            }
        }
        for (m, &(volts, amperes)) in point.measurements.branches.iter_mut().zip(&peaks) {
            m.peak_voltage = m.peak_voltage.max(volts);
            m.peak_current = m.peak_current.max(amperes);
        }
        #[cfg(feature = "window-observations")]
        for ((m, seed), [volts, amps]) in point
            .measurements
            .branches
            .iter_mut()
            .zip(&self.accepted.measurements.branches)
            .zip(squared_readings)
        {
            m.voltage_squared_seconds = seed.voltage_squared_seconds + volts;
            m.current_squared_seconds = seed.current_squared_seconds + amps;
            if !m.voltage_squared_seconds.is_finite() || !m.current_squared_seconds.is_finite() {
                return Err(rejected("Non-finite collocation RMS integral").into());
            }
        }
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
        budget.probes = probes;
        point.integration_budget = budget;
        point.sampler = sampler;
        let energy_error = defect / (accuracy.energy + 0.01 * work);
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
        super::super::progress::physical_error(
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
        super::super::replay_profile::collocation_limit(limiter.1, error);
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
